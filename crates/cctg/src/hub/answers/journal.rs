//! One atomic file per answer. A bounded JSON header and raw UTF-8 avoid
//! ever escaping, buffering or parsing a second copy of the answer text.
use super::*;
use aws_lc_rs::digest::Context;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;

const VERSION: u8 = 1;
const PREFIX: usize = 32 + 4;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    version: u8,
    bot: BotKey,
    seq: u64,
    pub key: Key,
    pub pending: Option<Pending>,
}

pub(super) struct Journal {
    dir: PathBuf,
    bot: BotKey,
    _lock: File,
    uncertain: bool,
}

fn checksum(header: &[u8], body: &[u8]) -> [u8; 32] {
    let mut sha = Context::new(&SHA256);
    sha.update(&(header.len() as u32).to_le_bytes());
    sha.update(header);
    sha.update(body);
    let mut result = [0; 32];
    result.copy_from_slice(sha.finish().as_ref());
    result
}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Error::Storage
    }
}

impl Journal {
    pub fn open(state: &Path, bot: BotKey) -> Result<Self, Error> {
        let dir = state.join("answers");
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&dir) {
            Ok(()) => sync(state)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        private(&dir, true)?;
        let path = dir.join("lock");
        let lock = match create(&path) {
            Ok(lock) => lock,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                private(&path, false)?;
                OpenOptions::new().read(true).write(true).open(path)?
            }
            Err(e) => return Err(e.into()),
        };
        lock.try_lock().map_err(|_| Error::Storage)?;
        Ok(Self {
            dir,
            bot,
            _lock: lock,
            uncertain: false,
        })
    }

    pub fn sequences(&self) -> Result<Vec<u64>, Error> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            private(&entry.path(), false)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::Storage)?;
            match name.as_str() {
                "lock" => continue,
                // The lock excludes another writer. No operation leaves the
                // writer before rename + directory sync, so this never sent.
                "writing" => {
                    fs::remove_file(entry.path())?;
                    sync(&self.dir)?;
                    continue;
                }
                _ => {}
            }
            let seq: u64 = name
                .strip_suffix(".answer")
                .and_then(|s| s.parse().ok())
                .ok_or(Error::Storage)?;
            if seq == 0 || name != format!("{seq}.answer") || ids.len() > MAX_RECORDS + DEDUP_MAX {
                return Err(Error::Storage);
            }
            ids.push(seq);
        }
        ids.sort_unstable();
        Ok(ids)
    }

    fn path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq}.answer"))
    }

    pub fn read(&self, seq: u64) -> Result<(Record, String, [u8; 32]), Error> {
        let path = self.path(seq);
        private(&path, false)?;
        let mut file = File::open(path)?;
        let total = usize::try_from(file.metadata()?.len()).map_err(|_| Error::Storage)?;
        let mut expected = [0; 32];
        let mut size = [0; 4];
        file.read_exact(&mut expected)?;
        file.read_exact(&mut size)?;
        let len = u32::from_le_bytes(size) as usize;
        if len > HEADER - PREFIX || total < PREFIX + len || total - PREFIX - len > MAX_HOOK_BODY {
            return Err(Error::Storage);
        }
        let mut header = vec![0; len];
        file.read_exact(&mut header)?;
        let mut text = vec![0; total - PREFIX - len];
        file.read_exact(&mut text)?;
        if file.read(&mut [0])? != 0 || checksum(&header, &text) != expected {
            return Err(Error::Storage);
        }
        let record: Record = serde_json::from_slice(&header).map_err(|_| Error::Storage)?;
        if record.version != VERSION
            || record.seq != seq
            || record.bot != self.bot
            || (record.pending.is_none() && total > 256)
        {
            return Err(Error::Storage);
        }
        Ok((
            record,
            String::from_utf8(text).map_err(|_| Error::Storage)?,
            expected,
        ))
    }

    pub fn write(
        &mut self,
        seq: u64,
        key: Key,
        pending: Option<&Pending>,
        text: &str,
    ) -> Result<[u8; 32], Error> {
        if self.uncertain {
            return Err(Error::Storage);
        }
        let record = Record {
            version: VERSION,
            bot: self.bot,
            seq,
            key,
            pending: pending.cloned(),
        };
        let header = serde_json::to_vec(&record).map_err(|_| Error::Storage)?;
        if header.len() + PREFIX > if pending.is_some() { HEADER } else { 256 } {
            return Err(Error::Full);
        }
        let sum = checksum(&header, text.as_bytes());
        let temp = self.dir.join("writing");
        let mut file = create(&temp)?;
        let result = (|| -> io::Result<()> {
            file.write_all(&sum)?;
            file.write_all(&(header.len() as u32).to_le_bytes())?;
            file.write_all(&header)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, self.path(seq))
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
            return Err(Error::Storage);
        }
        // If the rename cannot be confirmed, no later write may overwrite
        // that revision. Reopen under the lock to discover what survived.
        self.uncertain = true;
        sync(&self.dir)?;
        self.uncertain = false;
        Ok(sum)
    }

    pub fn remove(&mut self, seq: u64) -> Result<(), Error> {
        self.uncertain = true;
        fs::remove_file(self.path(seq))?;
        sync(&self.dir)?;
        self.uncertain = false;
        Ok(())
    }
}

fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn sync(_dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(_dir)?.sync_all()?;
    Ok(())
}

fn private(path: &Path, directory: bool) -> Result<(), Error> {
    let meta = fs::symlink_metadata(path)?;
    if !(if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }) {
        return Err(Error::Storage);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or preconditions.
        if meta.mode() & 0o077 != 0
            || meta.uid() != unsafe { libc::geteuid() }
            || (!directory && meta.nlink() != 1)
        {
            return Err(Error::Storage);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Error::Storage);
        }
        if directory {
            protect(path)?;
        }
    }
    Ok(())
}

// Apply a protected, inheritable owner-only DACL before creating any files.
// This also prevents a broadly readable state parent widening access.
#[cfg(windows)]
fn protect(dir: &Path) -> Result<(), Error> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
    };
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: both UTF-16 strings are NUL terminated, descriptor is a valid
    // out pointer, and the allocated descriptor is freed once after use.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            windows_sys::w!("D:P(A;OICI;FA;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(Error::Storage);
        }
        let ok = SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        );
        LocalFree(descriptor);
        if ok == 0 {
            return Err(Error::Storage);
        }
    }
    Ok(())
}

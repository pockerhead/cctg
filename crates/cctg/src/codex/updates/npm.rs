//! Only the global npm layout of @openai/codex. No shell, lifecycle
//! scripts, project .npmrc or in-place writes into running executables.
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aws_lc_rs::digest::{Context, SHA512};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::task::spawn_blocking;

use super::{Result, State, lock, stable, version};
use crate::{deploy, download};

const REGISTRY: &str = "https://registry.npmjs.org";
const PACKAGE: &str = "@openai/codex";
const MAX_ARCHIVE: u64 = 320 << 20;
const MAX_UNPACKED: u64 = 1024 << 20;
const MAX_METADATA: usize = 128 << 10;

fn platform() -> Option<(&'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some(("win32-x64", "x86_64-pc-windows-msvc")),
        ("windows", "aarch64") => Some(("win32-arm64", "aarch64-pc-windows-msvc")),
        ("linux", "x86_64") => Some(("linux-x64", "x86_64-unknown-linux-musl")),
        ("linux", "aarch64") => Some(("linux-arm64", "aarch64-unknown-linux-musl")),
        ("macos", "x86_64") => Some(("darwin-x64", "x86_64-apple-darwin")),
        ("macos", "aarch64") => Some(("darwin-arm64", "aarch64-apple-darwin")),
        _ => None,
    }
}

fn manifest(path: &Path) -> Option<Value> {
    (fs::metadata(path).ok()?.len() <= MAX_METADATA as u64).then_some(())?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn package_version(root: &Path, suffix: &str) -> Option<String> {
    let package = manifest(&root.join("package.json"))?;
    let v = package["version"].as_str()?;
    stable(v)?;
    (package["name"] == PACKAGE
        && package["bin"]["codex"] == "bin/codex.js"
        && package["optionalDependencies"][format!("{PACKAGE}-{suffix}")]
            == format!("npm:{PACKAGE}@{v}-{suffix}")
        && root.join("bin/codex.js").is_file())
    .then(|| v.to_owned())
}

fn alias(root: &Path, suffix: &str) -> PathBuf {
    root.join(format!("node_modules/{PACKAGE}-{suffix}"))
}

fn native(root: &Path, suffix: &str, target: &str, v: &str) -> Option<PathBuf> {
    let folder = alias(root, suffix);
    let package = manifest(&folder.join("package.json"))?;
    let vendor = folder.join("vendor").join(target);
    let layout = manifest(&vendor.join("codex-package.json"))?;
    let entry = format!("bin/codex{}", std::env::consts::EXE_SUFFIX);
    let path = vendor.join(&entry);
    (package["name"] == PACKAGE
        && package["version"] == format!("{v}-{suffix}")
        && layout["layoutVersion"] == 1
        && layout["variant"] == "codex"
        && layout["version"] == v
        && layout["target"] == target
        && layout["entrypoint"] == entry
        && path.is_file())
    .then_some(path)
}

#[derive(Clone)]
pub(super) struct Installation {
    root: PathBuf,
    suffix: &'static str,
    target: &'static str,
    pub running: String,
}

impl Installation {
    pub fn detect(program: &Path) -> Option<Self> {
        let (suffix, target) = platform()?;
        let path = program.canonicalize().ok()?;
        let root = path
            .ancestors()
            .find(|p| p.ends_with("node_modules/@openai/codex"))?;
        let prefix = root.ancestors().nth(3)?;
        // A project dependency, Desktop, brew, a standalone executable or
        // another npm prefix must never be affected by this button.
        #[cfg(windows)]
        if !prefix.join("codex.cmd").is_file() {
            return None;
        }
        #[cfg(unix)]
        if !prefix.ends_with("lib")
            || prefix.parent()?.join("bin/codex").canonicalize().ok()? != root.join("bin/codex.js")
        {
            return None;
        }
        let running = package_version(root, suffix)?;
        let binary = native(root, suffix, target, &running)?;
        if path != binary && path != root.join("bin/codex.js") {
            return None;
        }
        Some(Self {
            root: root.into(),
            suffix,
            target,
            running,
        })
    }

    fn parent(&self) -> Result<&Path> {
        self.root.parent().ok_or(State::Failed)
    }

    async fn on_disk(&self, root: &Path) -> Result<String> {
        let v = package_version(root, self.suffix).ok_or(State::Changed)?;
        let path = native(root, self.suffix, self.target, &v).ok_or(State::Changed)?;
        if version(&path).await? != format!("codex-cli {v}") {
            return Err(State::Changed);
        }
        Ok(v)
    }
}

struct Registry {
    base: String,
    client: reqwest::Client,
}

impl Registry {
    fn new() -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none());
        let mut base = REGISTRY.to_owned();
        if cfg!(debug_assertions)
            && let Ok(port) = std::env::var("CCTG_CODEX_TEST_PORT")
            && let Ok(port) = port.parse::<u16>()
        {
            base = format!("http://127.0.0.1:{port}");
            builder = builder.no_proxy();
        }
        Ok(Self {
            base,
            client: builder.build().map_err(|_| State::Failed)?,
        })
    }

    async fn metadata(&self, tag: &str) -> Result<Value> {
        let url = format!("{}/@openai%2fcodex/{tag}", self.base);
        let body = download::get(&self.client, &url, MAX_METADATA)
            .await
            .map_err(|_| State::Failed)?;
        serde_json::from_slice(&body).map_err(|_| State::Failed)
    }

    async fn fetch(&self, archive: &Archive, path: &Path) -> Result<()> {
        let url = format!("{}{}", self.base, archive.path);
        let mut response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|_| State::Failed)?;
        if response.status() != 200 || response.content_length().is_some_and(|n| n > MAX_ARCHIVE) {
            return Err(State::Failed);
        }
        let mut file = BufWriter::with_capacity(
            256 << 10,
            tokio::fs::File::create_new(path)
                .await
                .map_err(|_| State::Failed)?,
        );
        let mut digest = Context::new(&SHA512);
        let mut size = 0;
        while let Some(chunk) = response.chunk().await.map_err(|_| State::Failed)? {
            size += chunk.len() as u64;
            if size > MAX_ARCHIVE {
                return Err(State::Failed);
            }
            digest.update(&chunk);
            file.write_all(&chunk).await.map_err(|_| State::Failed)?;
        }
        file.flush().await.map_err(|_| State::Failed)?;
        if digest.finish().as_ref() != archive.sha512 {
            return Err(State::Checksum);
        }
        Ok(())
    }
}

struct Archive {
    path: String,
    sha512: [u8; 64],
}

impl Archive {
    fn parse(meta: &Value, tag: &str) -> Result<Self> {
        let path = format!("/{PACKAGE}/-/codex-{tag}.tgz");
        if meta["name"] != PACKAGE
            || meta["version"] != tag
            || meta["dist"]["tarball"] != format!("{REGISTRY}{path}")
        {
            return Err(State::Failed);
        }
        let digest = meta["dist"]["integrity"]
            .as_str()
            .and_then(|s| s.strip_prefix("sha512-"))
            .ok_or(State::Checksum)?;
        let sha512 = STANDARD
            .decode(digest)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or(State::Checksum)?;
        Ok(Self { path, sha512 })
    }
}

/// The destination is a fresh, private tree. Accept only ordinary files
/// under package/, never symlinks, hard links, alternate streams or devices.
fn extract(path: &Path, dest: &Path) -> io::Result<()> {
    let reader = GzDecoder::new(BufReader::new(File::open(path)?));
    let mut archive = tar::Archive::new(reader);
    let mut left = MAX_UNPACKED;
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    for (index, item) in archive.entries()?.enumerate() {
        let mut item = item?;
        if index >= 4096 || !item.header().entry_type().is_file() {
            return Err(invalid());
        }
        left = left.checked_sub(item.size()).ok_or_else(invalid)?;
        let bytes = item.path_bytes();
        let relative = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|s| s.strip_prefix("package/"))
            .ok_or_else(invalid)?;
        if relative.split('/').any(|part| {
            part.is_empty()
                || part.ends_with(['.', ' '])
                || part.contains(['\\', ':'])
                || part.chars().any(char::is_control)
        }) {
            return Err(invalid());
        }
        let output = dest.join(relative);
        fs::create_dir_all(output.parent().ok_or_else(invalid)?)?;
        let mut file = File::create_new(output)?;
        if io::copy(&mut item, &mut file)? != item.size() {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if item.header().mode()? & 0o111 != 0 {
                0o755
            } else {
                0o644
            };
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

pub(super) struct Plan {
    installation: Installation,
    registry: Registry,
    pub version: String,
    wrapper: Archive,
    binary: Archive,
}

pub(super) async fn check(installation: Option<&Installation>) -> Result<Plan> {
    let installation = installation.ok_or(State::Unmanaged)?;
    let v = installation.on_disk(&installation.root).await?;
    if v != installation.running {
        return Err(State::Installed(v));
    }
    let registry = Registry::new()?;
    let meta = registry.metadata("latest").await?;
    let latest = meta["version"].as_str().ok_or(State::Failed)?;
    if stable(latest).ok_or(State::Failed)? <= stable(&v).ok_or(State::Failed)? {
        return Err(State::Current);
    }
    let tag = format!("{latest}-{}", installation.suffix);
    if meta["optionalDependencies"][format!("{PACKAGE}-{}", installation.suffix)]
        != format!("npm:{PACKAGE}@{tag}")
    {
        return Err(State::Failed);
    }
    let wrapper = Archive::parse(&meta, latest)?;
    let binary = Archive::parse(&registry.metadata(&tag).await?, &tag)?;
    tempfile::tempfile_in(installation.parent()?).map_err(|_| State::Unmanaged)?;
    Ok(Plan {
        installation: installation.clone(),
        registry,
        version: latest.into(),
        wrapper,
        binary,
    })
}

impl Plan {
    async fn unchanged(&self) -> Result<()> {
        let install = &self.installation;
        let disk = install.on_disk(&install.root).await?;
        if disk == self.version {
            return Err(State::Installed(disk));
        }
        if disk != install.running {
            return Err(State::Changed);
        }
        Ok(())
    }

    pub async fn install(&self) -> Result<()> {
        let install = &self.installation;
        let dir = install.parent()?;
        let guard = lock(&dir.join(".cctg-codex.lock"))?;
        self.unchanged().await?;
        let tmp = tempfile::Builder::new()
            .prefix(".cctg-")
            .tempdir_in(dir)
            .map_err(|_| State::Failed)?;
        let wrapper = tmp.path().join("cli.tgz");
        let binary = tmp.path().join("platform.tgz");
        self.registry.fetch(&self.wrapper, &wrapper).await?;
        self.registry.fetch(&self.binary, &binary).await?;
        let candidate = tmp.path().join("codex");
        let stage = candidate.clone();
        let suffix = install.suffix;
        let tmp = spawn_blocking(move || {
            extract(&wrapper, &stage).map_err(|_| State::Failed)?;
            extract(&binary, &alias(&stage, suffix)).map_err(|_| State::Failed)?;
            Ok::<_, State>(tmp)
        })
        .await
        .map_err(|_| State::Failed)??;
        if install.on_disk(&candidate).await? != self.version {
            return Err(State::Failed);
        }
        self.unchanged().await?;
        let root = install.root.clone();
        let backup = dir.join(format!(
            ".cctg-codex-{}-{:016x}",
            install.running,
            crate::wire::random_u64()
        ));
        spawn_blocking(move || {
            let (_guard, _tmp) = (guard, tmp);
            swap(&root, &candidate, &backup)
        })
        .await
        .map_err(|_| State::Failed)?
    }
}

fn swap(root: &Path, candidate: &Path, backup: &Path) -> Result<()> {
    deploy::rename(root, backup).map_err(|_| State::Failed)?;
    if deploy::rename(candidate, root).is_err() {
        deploy::rename(backup, root).map_err(|_| State::RollbackFailed)?;
        return Err(State::Failed);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod unix;

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use serde_json::json;

    #[test]
    fn registry_identity_and_integrity_are_pinned_to_the_platform() {
        let mut data = json!({
            "name": PACKAGE, "version": "0.179.0-darwin-arm64",
            "dist": {
                "tarball": "https://registry.npmjs.org/@openai/codex/-/codex-0.179.0-darwin-arm64.tgz",
                "integrity": format!("sha512-{}", STANDARD.encode([1;64])),
            }
        });
        let tag = "0.179.0-darwin-arm64";
        assert_eq!(Archive::parse(&data, tag).unwrap().sha512, [1; 64]);
        assert!(Archive::parse(&data, "0.179.0-win32-x64").is_err());
        data["dist"]["integrity"] = json!("sha512-eA==");
        assert!(matches!(Archive::parse(&data, tag), Err(State::Checksum)));
        data["dist"]["integrity"] = json!(format!("sha512-{}", STANDARD.encode([1; 64])));
        data["dist"]["tarball"] = json!("https://example.invalid/cli.tgz");
        assert!(Archive::parse(&data, tag).is_err());
    }

    #[test]
    fn npm_swap_restores_the_original_on_a_failed_second_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("codex");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("version"), "old").unwrap();
        let before = crate::client::build_of(&root.join("version")).unwrap();
        let backup = tmp.path().join("old");
        let stage = tmp.path().join("stage");
        assert_eq!(swap(&root, &stage, &backup), Err(State::Failed));
        assert_eq!(
            crate::client::build_of(&root.join("version")).unwrap(),
            before
        );
        assert!(!backup.exists());
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("version"), "new").unwrap();
        swap(&root, &stage, &backup).unwrap();
        assert_eq!(fs::read(root.join("version")).unwrap(), b"new");
        assert_eq!(
            crate::client::build_of(&backup.join("version")).unwrap(),
            before
        );
    }

    pub(super) fn tgz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_size(bytes.len() as u64);
            // Set the raw name to exercise paths even a normal tar writer rejects.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            tar.append(&header, *bytes).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn extraction_stays_inside_a_fresh_package_and_refuses_duplicate_files() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("compressed");
        let dest = tmp.path().join("codex");
        for bad in [
            "outside",
            "package/../outside",
            "package//outside",
            "package/x:y",
            "package/x\\y",
        ] {
            fs::write(&archive, tgz(&[(bad, b"bad")])).unwrap();
            assert!(extract(&archive, &dest).is_err(), "{bad}");
        }
        assert!(!tmp.path().join("outside").exists());
        fs::write(
            &archive,
            tgz(&[
                ("package/bin/codex", b"first"),
                ("package/bin/codex", b"second"),
            ]),
        )
        .unwrap();
        assert!(extract(&archive, &dest).is_err());
        assert_eq!(fs::read(dest.join("bin/codex")).unwrap(), b"first");
    }
}

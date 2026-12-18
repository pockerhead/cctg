//! A hub release updates the cctg executable directly. The native CLI
//! has its own check and confirmation. Neither path touches the live RPC
//! connection, terminal, or outstanding decisions.
mod npm;

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::timeout;

use super::transport;
use crate::wire::{CodexEvent, CodexUpdate, CodexVersions, InstallState as State};
use crate::{client, deploy, download};

const OFFER_LIFE: Duration = Duration::from_secs(15 * 60);

type Result<T> = std::result::Result<T, State>;

pub(crate) fn stable(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for n in &mut numbers {
        let s = parts.next()?;
        *n = s.parse().ok()?;
        if n.to_string() != s {
            return None;
        }
    }
    parts.next().is_none().then_some(numbers)
}

fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|_| State::Failed)?;
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => State::Busy,
        std::fs::TryLockError::Error(_) => State::Failed,
    })?;
    Ok(file)
}

/// A bulk press reaches every thread. Sessions sharing the executable
/// wait for its current installer, then verify the resulting file.
async fn adapter_lock(path: &Path) -> Result<File> {
    timeout(download::TIMEOUT + Duration::from_secs(15), async {
        loop {
            match lock(path) {
                Err(State::Busy) => tokio::time::sleep(Duration::from_millis(250)).await,
                result => return result,
            }
        }
    })
    .await
    .unwrap_or(Err(State::Busy))
}

async fn version(program: &Path) -> Result<String> {
    let mut cmd = transport::command(program);
    #[cfg(windows)]
    cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let output = timeout(
        Duration::from_secs(10),
        cmd.arg("--version")
            .current_dir(program.parent().ok_or(State::Failed)?)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| State::Failed)?
    .map_err(|_| State::Failed)?;
    if !output.status.success() {
        return Err(State::Failed);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Capture the executable paths before a swap. On Unix current_exe can
/// subsequently point into the backup, or no longer resolve at all.
#[derive(Clone)]
pub(super) struct Installation {
    adapter: Option<(PathBuf, String)>,
    cli: Option<npm::Installation>,
}

impl Installation {
    pub fn detect(program: Option<&Path>) -> Self {
        let adapter = client::release()
            .and_then(|tag| stable(tag.strip_prefix('v')?))
            .and_then(|_| std::env::current_exe().ok())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|s| s == format!("cctg{}", std::env::consts::EXE_SUFFIX).as_str())
            })
            .and_then(|exe| Some((exe.clone(), client::build_of(&exe).ok()?)));
        Self {
            adapter,
            cli: program.and_then(npm::Installation::detect),
        }
    }

    pub(super) fn versions(&self) -> CodexVersions {
        CodexVersions {
            adapter: self
                .adapter
                .as_ref()
                .filter(|_| download::target().is_some())
                .and_then(|_| client::release().map(str::to_owned)),
            cli: self.cli.as_ref().map(|c| c.running.clone()),
        }
    }
}

struct Adapter {
    base: String,
    exe: PathBuf,
    before: String,
    tag: String,
    build: String,
    sum: String,
}

impl Adapter {
    async fn check(installation: &Installation, tag: String, build: String) -> Result<Self> {
        let (exe, before) = installation.adapter.as_ref().ok_or(State::Unmanaged)?;
        if build.len() != 40 || !build.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(State::Unmanaged);
        }
        let current = client::release()
            .and_then(|s| s.strip_prefix('v'))
            .and_then(stable)
            .ok_or(State::Unmanaged)?;
        let target = tag
            .strip_prefix('v')
            .and_then(stable)
            .ok_or(State::Unmanaged)?;
        if build == client::SOURCE || target <= current {
            return Err(State::Current);
        }
        let base = download::base_from_env();
        let sum = download::check_release(&base, &tag)
            .await
            .map_err(|_| State::Failed)?;
        Ok(Self {
            base,
            exe: exe.clone(),
            before: before.clone(),
            tag,
            build,
            sum,
        })
    }

    fn dir(&self) -> Result<&Path> {
        self.exe.parent().ok_or(State::Failed)
    }

    async fn verify_current(&self) -> Result<()> {
        let exe = self.exe.clone();
        let hash = spawn_blocking(move || client::build_of(&exe))
            .await
            .map_err(|_| State::Failed)?
            .map_err(|_| State::Changed)?;
        if self.before == self.sum {
            return Err(State::Checksum);
        }
        if hash == self.sum {
            self.verify_version(&self.exe).await?;
            return Err(State::Installed(self.tag.clone()));
        }
        if hash != self.before {
            return Err(State::Changed);
        }
        Ok(())
    }

    async fn verify_version(&self, path: &Path) -> Result<()> {
        let printed = version(path).await?;
        if !printed.starts_with("cctg ") || !printed.ends_with(&format!(" ({})", self.build)) {
            return Err(State::Failed);
        }
        Ok(())
    }

    async fn install(&self) -> Result<()> {
        let dir = self.dir()?;
        let name = self
            .exe
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(State::Failed)?;
        let mut files = deploy::Files::new(dir, name);
        let guard = adapter_lock(&files.lock).await?;
        self.verify_current().await?;
        let tmp = tempfile::tempdir_in(dir).map_err(|_| State::Failed)?;
        let candidate = tmp.path().join(name);
        download::fetch(&self.base, &self.tag, &candidate, &Default::default())
            .await
            .map_err(|err| match err {
                download::Failure::Checksum => State::Checksum,
                _ => State::Failed,
            })?;
        // A manifest replaced between check and download is not the offer.
        let path = candidate.clone();
        let sum = spawn_blocking(move || client::build_of(&path))
            .await
            .map_err(|_| State::Failed)?
            .map_err(|_| State::Failed)?;
        if sum != self.sum {
            return Err(State::Checksum);
        }
        self.verify_version(&candidate).await?;
        self.verify_current().await?;
        files.part = candidate;
        spawn_blocking(move || {
            let (_guard, _tmp) = (guard, tmp);
            deploy::sweep(&files);
            deploy::swap_in(&files).map_err(|_| {
                if files.current.is_file() {
                    State::Failed
                } else {
                    State::RollbackFailed
                }
            })
        })
        .await
        .map_err(|_| State::Failed)?
    }
}

struct CliOffer {
    id: u64,
    expires: Instant,
    plan: npm::Plan,
}

struct ResultFrame {
    request_id: u64,
    state: State,
    offer: Option<CliOffer>,
}

async fn update(
    installation: Installation,
    mut offer: Option<CliOffer>,
    request_id: u64,
    action: CodexUpdate,
) -> ResultFrame {
    let check_timeout = Duration::from_secs(25);
    let state = match action {
        CodexUpdate::Adapter { release, build } => {
            let check = Adapter::check(&installation, release, build);
            match timeout(check_timeout, check)
                .await
                .unwrap_or(Err(State::Failed))
            {
                Ok(plan) => plan
                    .install()
                    .await
                    .err()
                    .unwrap_or(State::Installed(plan.tag)),
                Err(state) => state,
            }
        }
        CodexUpdate::CheckCli => {
            offer = None;
            let check = npm::check(installation.cli.as_ref());
            match timeout(check_timeout, check)
                .await
                .unwrap_or(Err(State::Failed))
            {
                Ok(plan) => {
                    let version = plan.version.clone();
                    offer = Some(CliOffer {
                        id: request_id,
                        expires: Instant::now() + OFFER_LIFE,
                        plan,
                    });
                    State::Available(version)
                }
                Err(state) => state,
            }
        }
        CodexUpdate::Cli { offer: id } => {
            match offer
                .take()
                .filter(|o| o.id == id && Instant::now() < o.expires)
            {
                Some(CliOffer { plan, .. }) => plan
                    .install()
                    .await
                    .err()
                    .unwrap_or(State::Installed(plan.version)),
                None => State::Changed,
            }
        }
    };
    ResultFrame {
        request_id,
        state,
        offer,
    }
}

/// Keep downloads off the path of terminal frames and permission decisions.
pub(super) struct Updater {
    installation: Installation,
    offer: Option<CliOffer>,
    tasks: JoinSet<ResultFrame>,
}

impl Updater {
    pub fn new(installation: Installation) -> Self {
        Self {
            installation,
            offer: None,
            tasks: JoinSet::new(),
        }
    }

    pub fn request(&mut self, id: u64, action: CodexUpdate) {
        if self.tasks.is_empty() {
            self.tasks.spawn(update(
                self.installation.clone(),
                self.offer.take(),
                id,
                action,
            ));
        }
    }

    pub async fn next(&mut self) -> Option<CodexEvent> {
        let ResultFrame {
            request_id,
            state,
            offer,
        } = self.tasks.join_next().await?.ok()?;
        self.offer = offer;
        Some(CodexEvent::UpdateResult { request_id, state })
    }

    pub fn disconnected(&mut self) {
        self.offer = None;
        self.tasks = JoinSet::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_numeric_stable_versions_can_move_forward() {
        assert!(stable("0.100.0") > stable("0.99.9"));
        for bad in [
            "../1.2.3",
            "1.2",
            "0.179.0-beta.1",
            "1.2.3.4",
            "01.2.3",
            "+1.2.3",
            "1.2.3 ",
        ] {
            assert!(stable(bad).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_wrong_release_manifest_cannot_mark_the_old_build_installed() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cctg");
        std::fs::write(&exe, b"still-old").unwrap();
        let before = client::build_of(&exe).unwrap();
        let plan = Adapter {
            base: "http://127.0.0.1:1".into(),
            exe,
            before: before.clone(),
            sum: before,
            tag: "v0.2.15".into(),
            build: "b".repeat(40),
        };
        assert_eq!(plan.verify_current().await, Err(State::Checksum));
    }

    #[tokio::test]
    async fn repeated_or_stale_installs_cannot_change_a_different_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cctg");
        std::fs::write(&exe, b"old").unwrap();
        let before = client::build_of(&exe).unwrap();
        std::fs::write(&exe, b"installed").unwrap();
        let sum = client::build_of(&exe).unwrap();
        let plan = Adapter {
            base: "http://127.0.0.1:1".into(),
            exe: exe.clone(),
            before,
            sum,
            tag: "v0.2.15".into(),
            build: "b".repeat(40),
        };
        // Matching bytes without a working --version cannot prove success.
        assert_eq!(plan.install().await, Err(State::Failed));
        std::fs::write(&exe, b"newer").unwrap();
        assert_eq!(plan.install().await, Err(State::Changed));
        assert_eq!(std::fs::read(&exe).unwrap(), b"newer");
        let guard = lock(&deploy::Files::new(dir.path(), "cctg").lock).unwrap();
        let other = plan.install();
        tokio::pin!(other);
        assert!(
            timeout(Duration::from_millis(40), &mut other)
                .await
                .is_err()
        );
        drop(guard);
        assert_eq!(other.await, Err(State::Changed));
    }

    #[tokio::test(start_paused = true)]
    async fn a_permanently_busy_install_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let _guard = lock(&path).unwrap();
        assert_eq!(adapter_lock(&path).await.unwrap_err(), State::Busy);
    }

    #[tokio::test]
    async fn no_install_without_a_matching_check_in_the_same_connection() {
        let mut updater = Updater::new(Installation {
            adapter: None,
            cli: None,
        });
        updater.request(1, CodexUpdate::CheckCli);
        updater.request(2, CodexUpdate::Cli { offer: 1 });
        assert!(matches!(
            updater.next().await,
            Some(CodexEvent::UpdateResult {
                request_id: 1,
                state: State::Unmanaged
            })
        ));
        assert!(updater.next().await.is_none());
        updater.disconnected();
        updater.request(3, CodexUpdate::Cli { offer: 1 });
        assert!(matches!(
            updater.next().await,
            Some(CodexEvent::UpdateResult {
                request_id: 3,
                state: State::Changed
            })
        ));
    }
}

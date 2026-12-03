//! Self-update: finding the latest GitHub release, downloading and verifying it, swapping the
//! installed binary, and restarting the proxy without dropping in-flight requests.
//!
//! Used by `retoken update` and by the proxy's background auto-update
//! (`RETOKEN_AUTO_UPDATE`, see [`spawn_auto_update`]).
//!
//! A restart only lets the old proxy go once the new one has loaded its configuration and
//! built its router ([`READY_FILE_ENV`]); if it never gets there, the old proxy keeps serving
//! and an automatic update is rolled back and its version skipped.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use retoken_core::config::AutoUpdate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

/// Name of the installed binary inside release archives.
pub const BIN_NAME: &str = if cfg!(windows) {
    "retoken.exe"
} else {
    "retoken"
};

/// Set on a proxy started by a restart: how many seconds it keeps retrying to bind the port
/// while the old proxy finishes its in-flight requests.
pub const BIND_RETRY_ENV: &str = "RETOKEN_BIND_RETRY_SECS";

/// Set on a proxy started by a restart: the file it creates once it has loaded its
/// configuration and built its router, telling the old proxy it may let go of the port.
pub const READY_FILE_ENV: &str = "RETOKEN_READY_FILE";

/// True for binaries built by the release workflow, which sets `RETOKEN_RELEASE_BUILD`.
/// Source builds (forks, `cargo install`, local patches) never replace themselves with an
/// upstream release: for them `install` behaves like `notify`.
pub const RELEASE_BUILD: bool = option_env!("RETOKEN_RELEASE_BUILD").is_some();

/// First background check, a little after startup so logon is not slowed down.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(120);
/// How often the background task wakes to see whether a check is due. Checks are scheduled
/// by wall-clock time, so a laptop that slept through the day still checks soon after waking.
const WAKE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Wall-clock time between successful checks.
const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Wall-clock time before retrying a check that failed (network down, GitHub rate limit).
const RETRY_INTERVAL_SECS: u64 = 60 * 60;
/// Longest a restart waits for the new proxy to become ready.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest an old proxy waits for in-flight requests after a restart before exiting anyway.
pub const DRAIN_LIMIT: Duration = Duration::from_secs(10 * 60);

/// A release version (`major.minor.patch`; pre-release and build suffixes are ignored here,
/// and pre-release tags are never offered as updates, see [`parse_release`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// Parses `1.2.3`, `v1.2.3` or `1.2` (patch 0).
    pub fn parse(text: &str) -> Option<Self> {
        let core = text
            .trim()
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = match parts.next() {
            Some(p) => p.parse().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    /// The version of this binary.
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("CARGO_PKG_VERSION is a valid version")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The release archive built for this platform, as named by the release workflow. None where
/// no release binary would run (other architectures, musl Linux).
pub fn release_asset_name() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", not(target_env = "gnu"))) {
        return None;
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("retoken-x86_64-pc-windows-msvc.zip"),
        ("linux", "x86_64") => Some("retoken-x86_64-unknown-linux-gnu.tar.gz"),
        ("macos", "x86_64") => Some("retoken-x86_64-apple-darwin.tar.gz"),
        ("macos", "aarch64") => Some("retoken-aarch64-apple-darwin.tar.gz"),
        _ => None,
    }
}

/// The GitHub "latest release" API of the repository this binary was built from.
/// `RETOKEN_UPDATE_API` overrides it (a mirror, or a local server in tests).
fn latest_release_api() -> String {
    std::env::var("RETOKEN_UPDATE_API").unwrap_or_else(|_| {
        let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
        let path = repo.trim_start_matches("https://github.com/");
        format!("https://api.github.com/repos/{path}/releases/latest")
    })
}

/// A published release and where to download this platform's archive.
#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    pub tag: String,
    asset: String,
    archive_url: String,
    checksums_url: String,
}

/// HTTP client for update checks and downloads (follows GitHub's download redirects).
pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("retoken-updater/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()
        .context("could not build the update HTTP client")
}

/// Looks up the latest published release.
pub async fn latest_release(client: &reqwest::Client) -> Result<Release> {
    let asset = release_asset_name().ok_or_else(|| {
        anyhow!(
            "no prebuilt release for this platform ({}-{}); build from source instead",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let body: Value = client
        .get(latest_release_api())
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("could not reach GitHub to check for updates")?
        .error_for_status()
        .context("GitHub refused the update check")?
        .json()
        .await
        .context("GitHub sent an unreadable release description")?;
    parse_release(&body, asset)
}

/// Reads a release description. Drafts, pre-releases and tags with a pre-release suffix
/// (`v1.3.0-rc.1`) are refused: installing one as "1.3.0" would hide the real 1.3.0.
fn parse_release(body: &Value, asset: &str) -> Result<Release> {
    let tag = body["tag_name"]
        .as_str()
        .ok_or_else(|| anyhow!("release description has no tag_name"))?;
    if body["prerelease"].as_bool() == Some(true)
        || body["draft"].as_bool() == Some(true)
        || tag.contains(['-', '+'])
    {
        bail!("latest release {tag} is a pre-release; not offered as an update");
    }
    let version =
        Version::parse(tag).ok_or_else(|| anyhow!("release tag '{tag}' is not a version"))?;
    let url_of = |name: &str| {
        body["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["name"].as_str() == Some(name))
            .and_then(|a| a["browser_download_url"].as_str())
            .map(str::to_string)
    };
    Ok(Release {
        version,
        tag: tag.to_string(),
        asset: asset.to_string(),
        archive_url: url_of(asset).ok_or_else(|| anyhow!("release {tag} has no {asset}"))?,
        checksums_url: url_of("checksums.txt")
            .ok_or_else(|| anyhow!("release {tag} has no checksums.txt"))?,
    })
}

/// The SHA-256 that `checksums.txt` (`<hex>  <file>` lines) lists for `asset`.
fn expected_sha256(checksums: &str, asset: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let line = line.trim_start_matches('\u{feff}').trim();
        let (hash, name) = line.split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*');
        (name == asset && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

/// Downloads the release archive, checks it against the release's `checksums.txt`, and
/// unpacks it into `work_dir`. Returns the unpacked binary.
pub async fn download_release(
    client: &reqwest::Client,
    release: &Release,
    work_dir: &Path,
) -> Result<PathBuf> {
    let _ = std::fs::remove_dir_all(work_dir);
    std::fs::create_dir_all(work_dir)
        .with_context(|| format!("could not create {}", work_dir.display()))?;
    let checksums = client
        .get(&release.checksums_url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let expected = expected_sha256(&checksums, &release.asset)
        .ok_or_else(|| anyhow!("checksums.txt lists no hash for {}", release.asset))?;
    let archive = client
        .get(&release.archive_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let actual = hex::encode(Sha256::digest(&archive));
    if actual != expected {
        bail!(
            "checksum mismatch for {}: expected {expected}, got {actual}; not installing",
            release.asset
        );
    }
    std::fs::write(work_dir.join(&release.asset), &archive)?;
    let (dir, asset) = (work_dir.to_path_buf(), release.asset.clone());
    tokio::task::spawn_blocking(move || unpack(&dir, &asset)).await??;
    let binary = work_dir.join(BIN_NAME);
    if !binary.is_file() {
        bail!("{} does not contain {BIN_NAME}", release.asset);
    }
    Ok(binary)
}

/// Unpacks `dir/archive` into `dir`. Runs inside `dir` and passes only the file name, so no
/// path characters outside the system code page reach the unpacker's command line. Uses the
/// system `tar` (bsdtar on Windows 10 1803+, which reads zip); Windows without it falls back
/// to PowerShell's `Expand-Archive`.
fn unpack(dir: &Path, archive: &str) -> Result<()> {
    let status = if cfg!(windows) {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let tar = PathBuf::from(system).join("System32").join("tar.exe");
        if tar.is_file() {
            quiet(Command::new(&tar).args(["-xf", archive]).current_dir(dir)).status()
        } else {
            let script =
                format!("Expand-Archive -LiteralPath '{archive}' -DestinationPath . -Force");
            quiet(
                Command::new("powershell")
                    .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                    .current_dir(dir),
            )
            .status()
        }
    } else {
        Command::new("tar")
            .args(["-xf", archive])
            .current_dir(dir)
            .stdin(Stdio::null())
            .status()
    }
    .context("could not run an unpacker for the release archive")?;
    if !status.success() {
        bail!("could not unpack {archive}");
    }
    Ok(())
}

/// No console window and no stdin for a helper command (the proxy itself may have no console).
fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// The version a ReToken binary reports (`retoken --version`), which also proves it runs here.
pub fn binary_version(path: &Path) -> Result<Version> {
    let out = quiet(Command::new(path).arg("--version"))
        .output()
        .with_context(|| format!("could not run {}", path.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut words = text.split_whitespace();
    match (out.status.success(), words.next(), words.next()) {
        (true, Some("retoken"), Some(v)) => {
            Version::parse(v).ok_or_else(|| anyhow!("{} reports version '{v}'", path.display()))
        }
        _ => bail!("{} is not a working retoken binary", path.display()),
    }
}

/// Puts `new` in place of `installed` and returns where the previous binary was kept
/// (`retoken.old.exe` next to it). Works while the old binary is running: Windows allows
/// renaming a running executable, and processes started from it keep running.
pub fn install_binary(new: &Path, installed: &Path) -> Result<PathBuf> {
    let dir = installed
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", installed.display()))?;
    let staged = dir.join(format!(".{BIN_NAME}.{}.new", std::process::id()));
    std::fs::copy(new, &staged).with_context(|| {
        format!(
            "could not copy {} to {} (permissions?)",
            new.display(),
            staged.display()
        )
    })?;
    let backup = backup_path(installed);
    if let Err(e) = std::fs::rename(installed, &backup) {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("could not move {} aside", installed.display()));
    }
    if let Err(e) = std::fs::rename(&staged, installed) {
        let _ = std::fs::rename(&backup, installed);
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("could not install {}", installed.display()));
    }
    Ok(backup)
}

/// `retoken.old[.exe]`, always the newest backup. An older backup still running (a running
/// executable can be renamed but not deleted on Windows) is moved to a numbered name first;
/// numbered backups no longer in use are deleted.
fn backup_path(installed: &Path) -> PathBuf {
    let dir = installed.parent().unwrap_or(Path::new("."));
    let stem = installed
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "retoken".into());
    let ext = installed
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let numbered = |n: u32| dir.join(format!("{stem}.old{n}{ext}"));
    for n in 1..100 {
        let _ = std::fs::remove_file(numbered(n));
    }
    let backup = dir.join(format!("{stem}.old{ext}"));
    if backup.exists() && std::fs::remove_file(&backup).is_err() {
        if let Some(free) = (1..100).map(numbered).find(|p| !p.exists()) {
            let _ = std::fs::rename(&backup, free);
        }
    }
    backup
}

/// Downloads `release`, checks that the binary runs and reports the release's version, and
/// installs it over `installed`. Returns where the previous binary was kept.
pub async fn apply_release(
    client: &reqwest::Client,
    release: &Release,
    installed: &Path,
) -> Result<PathBuf> {
    let work_dir = installed
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", installed.display()))?
        .join(format!(".retoken-update-{}", std::process::id()));
    let result = async {
        let binary = download_release(client, release, &work_dir).await?;
        let (want, tag, target) = (
            release.version,
            release.tag.clone(),
            installed.to_path_buf(),
        );
        tokio::task::spawn_blocking(move || {
            let reported = binary_version(&binary)?;
            if reported != want {
                bail!("release {tag} contains a binary reporting {reported}; not installing");
            }
            install_binary(&binary, &target)
        })
        .await?
    }
    .await;
    let _ = std::fs::remove_dir_all(&work_dir);
    result
}

/// True for a binary inside a Cargo `target` directory: a development build, which
/// auto-update must not replace with a release.
pub fn is_dev_build(exe: &Path) -> bool {
    exe.ancestors()
        .skip(1)
        .take(3)
        .any(|dir| dir.file_name().is_some_and(|name| name == "target"))
}

/// Starts `exe` with `args` as a background process that outlives this one, with no console
/// window. `inherit_output` passes this process's stdout and stderr on (a restarted proxy
/// keeps logging where the old one did); otherwise they are discarded.
pub fn spawn_detached(
    exe: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    cwd: Option<&Path>,
    inherit_output: bool,
) -> Result<Child> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null());
    if inherit_output {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        keep_std_handles_from_children();
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // Leave the caller's job object when allowed, so closing a terminal does not take
        // the proxy with it; not every job allows that, so retry without.
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        if let Ok(child) = cmd.spawn() {
            return Ok(child);
        }
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .with_context(|| format!("could not start {}", exe.display()))
}

/// Marks this process's stdin, stdout and stderr handles as not inheritable.
///
/// Windows hands every inheritable handle to a child process, not only the three it is given:
/// a detached proxy started by a program whose output is a pipe (Claude Code running the
/// `SessionStart` hook, or `retoken update` in an agent's shell) would otherwise hold that
/// pipe open for as long as it runs, and the reader would wait for an end of output that
/// never comes. Children that should share these handles still get them: `Stdio::inherit`
/// passes an inheritable duplicate.
#[cfg(windows)]
fn keep_std_handles_from_children() {
    use std::os::windows::io::AsRawHandle;

    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }

    let handles = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        if !handle.is_null() {
            // SAFETY: the handle is this process's own standard handle (or a value Windows
            // rejects without side effects); only its inherit flag changes.
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Update bookkeeping kept in `<data dir>/update-state.json`.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpdateState {
    /// A release that was installed and failed to start: never installed automatically again.
    pub skip_version: Option<String>,
    /// Set by `retoken update --from` (a local build): automatic installs pause until
    /// `retoken update` installs a release again.
    pub pinned: bool,
    /// Wall-clock time (Unix seconds) the next background check is due.
    pub next_check_unix: u64,
}

fn state_path() -> PathBuf {
    compressors::ccr::paths::dirs_or_default().join("update-state.json")
}

/// The saved update state (default when missing or unreadable).
pub fn load_state() -> UpdateState {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Saves the update state; failures are logged, not fatal.
pub fn save_state(state: &UpdateState) {
    let path = state_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text = serde_json::to_string_pretty(state).unwrap_or_default();
    if let Err(e) = std::fs::write(&path, text) {
        warn!("Could not save {}: {e}", path.display());
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What to undo when a freshly installed binary does not start.
#[derive(Debug, Clone)]
pub struct Rollback {
    pub installed: PathBuf,
    pub backup: PathBuf,
    /// The version that failed, recorded so it is not installed automatically again.
    pub failed_version: Option<Version>,
}

impl Rollback {
    /// Puts the backup back in place of the binary that failed.
    pub fn restore(&self) -> Result<()> {
        // A just-killed process may hold the file for a moment on Windows.
        let mut removed = false;
        for _ in 0..25 {
            if std::fs::remove_file(&self.installed).is_ok() || !self.installed.exists() {
                removed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if !removed {
            let aside = self.installed.with_extension("failed");
            std::fs::rename(&self.installed, aside)
                .with_context(|| format!("could not remove {}", self.installed.display()))?;
        }
        std::fs::rename(&self.backup, &self.installed).with_context(|| {
            format!(
                "could not restore {} from {}",
                self.installed.display(),
                self.backup.display()
            )
        })?;
        if let Some(version) = self.failed_version {
            let mut state = load_state();
            state.skip_version = Some(version.to_string());
            save_state(&state);
        }
        Ok(())
    }
}

static INSTALL_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Records the path this proxy was started from, before an update renames that file.
pub fn remember_install_path() {
    if let Ok(path) = std::env::current_exe() {
        let _ = INSTALL_PATH.set(path);
    }
}

/// The path this proxy was started from.
pub fn install_path() -> Option<PathBuf> {
    INSTALL_PATH
        .get()
        .cloned()
        .or_else(|| std::env::current_exe().ok())
}

/// Called by a starting proxy once its configuration and router are ready: tells the proxy
/// that started it (see [`restart_proxy`]) that it may let go of the port.
pub fn signal_ready() {
    if let Some(path) = std::env::var_os(READY_FILE_ENV) {
        if let Err(e) = std::fs::write(&path, std::process::id().to_string()) {
            warn!("Could not signal readiness: {e}");
        }
    }
}

fn shutdown_notify() -> &'static Notify {
    static SHUTDOWN: OnceLock<Notify> = OnceLock::new();
    SHUTDOWN.get_or_init(Notify::new)
}

/// Resolves when a restart has been requested; the server then stops accepting connections
/// and finishes the ones in flight.
pub async fn shutdown_requested() {
    shutdown_notify().notified().await;
}

/// Starts a new proxy from the installed binary and, once it reports ready, asks this one to
/// drain and exit; the new proxy keeps retrying to bind until the port is free. Same working
/// directory, environment and output, so the new proxy loads the same configuration and logs
/// to the same place.
///
/// If the new proxy exits or is not ready within [`READY_TIMEOUT`], it is stopped, this proxy
/// keeps serving, `rollback` (if any) restores the previous binary, and an error is returned.
pub async fn restart_proxy(rollback: Option<Rollback>) -> Result<()> {
    let exe =
        install_path().ok_or_else(|| anyhow!("cannot tell where this proxy was started from"))?;
    let ready = std::env::temp_dir().join(format!(
        "retoken-ready-{}-{}",
        std::process::id(),
        now_unix()
    ));
    let _ = std::fs::remove_file(&ready);
    let ready_env = ready.to_string_lossy().into_owned();
    let mut child = spawn_detached(
        &exe,
        &["run"],
        &[(BIND_RETRY_ENV, "60"), (READY_FILE_ENV, &ready_env)],
        None,
        true,
    )?;

    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    let failure = loop {
        if ready.exists() {
            let _ = std::fs::remove_file(&ready);
            shutdown_notify().notify_one();
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break format!("the new proxy exited ({status}) before it was ready")
            }
            Ok(None) => {}
            Err(e) => break format!("could not watch the new proxy: {e}"),
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break format!(
                "the new proxy was not ready within {}s",
                READY_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let _ = std::fs::remove_file(&ready);
    if let Some(rollback) = rollback {
        rollback
            .restore()
            .with_context(|| format!("{failure}, and rolling back failed"))?;
        bail!(
            "{failure}; restored the previous binary from {} and kept the current proxy running",
            rollback.backup.display()
        );
    }
    bail!("{failure}; kept the current proxy running")
}

/// The policy actually applied: source builds never install upstream releases by themselves.
pub fn effective_mode(configured: AutoUpdate) -> AutoUpdate {
    if configured == AutoUpdate::Install && !RELEASE_BUILD {
        AutoUpdate::Notify
    } else {
        configured
    }
}

/// Checks for a newer release a little after startup and then daily (by wall-clock time),
/// per `mode`: `notify` logs it, `install` installs it and restarts the proxy. Does nothing
/// for `off` or for a development build.
pub fn spawn_auto_update(configured: AutoUpdate) {
    let mode = effective_mode(configured);
    if mode == AutoUpdate::Off {
        return;
    }
    let Some(installed) = INSTALL_PATH.get().cloned() else {
        return;
    };
    if is_dev_build(&installed) {
        debug!(
            "Auto-update skipped for development build {}",
            installed.display()
        );
        return;
    }
    if release_asset_name().is_none() {
        debug!("Auto-update skipped: no release binary for this platform");
        return;
    }
    if mode != configured {
        info!("Auto-update: this is a source build, so new releases are reported, not installed");
    }
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            let mut state = load_state();
            if now_unix() >= state.next_check_unix {
                let outcome = check_once(mode, &installed).await;
                state = load_state();
                state.next_check_unix = now_unix()
                    + if outcome.is_ok() {
                        CHECK_INTERVAL_SECS
                    } else {
                        RETRY_INTERVAL_SECS
                    };
                save_state(&state);
                match outcome {
                    Ok(true) => return, // restarting into the new version
                    Ok(false) => {}
                    Err(e) => warn!("Auto-update failed: {e:#}"),
                }
            }
            tokio::time::sleep(WAKE_INTERVAL).await;
        }
    });
}

/// One background check. Returns true once a new version is installed and the new proxy has
/// taken over.
async fn check_once(mode: AutoUpdate, installed: &Path) -> Result<bool> {
    let state = load_state();
    if state.pinned {
        debug!("Auto-update paused: a local build was installed with `retoken update --from`");
        return Ok(false);
    }
    let client = http_client()?;
    let release = latest_release(&client).await?;
    let current = Version::current();
    // Compare with the binary on disk too: it may already be newer than this process (a
    // manual update with --no-restart), and replacing it would be a downgrade.
    let path = installed.to_path_buf();
    let on_disk = tokio::task::spawn_blocking(move || binary_version(&path).ok())
        .await
        .ok()
        .flatten();
    let have = on_disk.map_or(current, |v| v.max(current));
    if release.version <= have {
        if have > current {
            info!("retoken {have} is installed; it takes over when the proxy restarts");
        } else {
            debug!("ReToken {current} is up to date");
        }
        return Ok(false);
    }
    if state.skip_version.as_deref() == Some(release.version.to_string().as_str()) {
        debug!(
            "ReToken {} failed to start here before; not installing it automatically",
            release.version
        );
        return Ok(false);
    }
    if mode == AutoUpdate::Notify {
        warn!(
            "ReToken {} is available (running {current}). Run `retoken update` to install it.",
            release.version
        );
        return Ok(false);
    }
    info!("Updating ReToken {current} -> {}", release.version);
    let backup = apply_release(&client, &release, installed).await?;
    info!(
        "Installed ReToken {} (previous binary kept at {}); restarting",
        release.version,
        backup.display()
    );
    restart_proxy(Some(Rollback {
        installed: installed.to_path_buf(),
        backup,
        failed_version: Some(release.version),
    }))
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_parse_and_order() {
        let v = |s| Version::parse(s).unwrap();
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v("1.2"), v("1.2.0"));
        assert!(v("1.10.0") > v("1.9.9"));
        assert!(v("2.0.0") > v("1.99.99"));
        assert!(Version::parse("latest").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    fn release_body(tag: &str, prerelease: bool) -> Value {
        json!({
            "tag_name": tag,
            "prerelease": prerelease,
            "assets": [
                {"name": "checksums.txt", "browser_download_url": "https://x/checksums.txt"},
                {"name": "retoken-x86_64-pc-windows-msvc.zip", "browser_download_url": "https://x/win.zip"}
            ]
        })
    }

    #[test]
    fn release_description_is_parsed() {
        let r = parse_release(
            &release_body("v1.3.0", false),
            "retoken-x86_64-pc-windows-msvc.zip",
        )
        .unwrap();
        assert_eq!(r.version, Version::parse("1.3.0").unwrap());
        assert_eq!(r.archive_url, "https://x/win.zip");
        assert_eq!(r.checksums_url, "https://x/checksums.txt");
        assert!(parse_release(
            &release_body("v1.3.0", false),
            "retoken-x86_64-unknown-linux-gnu.tar.gz"
        )
        .is_err());
    }

    #[test]
    fn pre_releases_are_never_offered() {
        let asset = "retoken-x86_64-pc-windows-msvc.zip";
        assert!(parse_release(&release_body("v1.3.0-rc.1", false), asset).is_err());
        assert!(parse_release(&release_body("v1.3.0", true), asset).is_err());
    }

    #[test]
    fn checksums_are_matched_by_file_name() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        // As the release workflow concatenates them: shasum lines and a pwsh line with a BOM.
        let text = format!(
            "{a}  retoken-x86_64-unknown-linux-gnu.tar.gz\n\u{feff}{b}  retoken-x86_64-pc-windows-msvc.zip\r\n"
        );
        assert_eq!(
            expected_sha256(&text, "retoken-x86_64-pc-windows-msvc.zip"),
            Some("b".repeat(64))
        );
        assert_eq!(
            expected_sha256(&text, "retoken-x86_64-unknown-linux-gnu.tar.gz"),
            Some(a)
        );
        assert_eq!(
            expected_sha256(&text, "retoken-aarch64-apple-darwin.tar.gz"),
            None
        );
    }

    #[test]
    fn dev_builds_are_recognised() {
        assert!(is_dev_build(Path::new(
            "/src/ReToken/target/release/retoken"
        )));
        assert!(is_dev_build(Path::new(
            "/src/ReToken/target/x86_64-pc-windows-msvc/release/retoken.exe"
        )));
        assert!(!is_dev_build(Path::new("/home/me/.cargo/bin/retoken")));
        assert!(!is_dev_build(Path::new("/usr/local/bin/retoken")));
    }

    #[test]
    fn source_builds_only_notify() {
        if !RELEASE_BUILD {
            assert_eq!(effective_mode(AutoUpdate::Install), AutoUpdate::Notify);
        }
        assert_eq!(effective_mode(AutoUpdate::Off), AutoUpdate::Off);
        assert_eq!(effective_mode(AutoUpdate::Notify), AutoUpdate::Notify);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("retoken-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_swaps_and_keeps_a_backup() {
        let dir = temp_dir("install-test");
        let installed = dir.join(BIN_NAME);
        let new = dir.join("downloaded");
        std::fs::write(&installed, "old").unwrap();
        std::fs::write(&new, "new").unwrap();

        let backup = install_binary(&new, &installed).unwrap();
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old");
        assert!(backup
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".old"));

        // A second update replaces the first backup: the backup is always the previous one.
        std::fs::write(&new, "newer").unwrap();
        let backup2 = install_binary(&new, &installed).unwrap();
        assert_eq!(backup2, backup);
        assert_eq!(std::fs::read_to_string(&backup2).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "newer");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".new"))
            .collect();
        assert!(leftovers.is_empty(), "staged files left: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_the_previous_binary() {
        let dir = temp_dir("rollback-test");
        let installed = dir.join(BIN_NAME);
        let new = dir.join("downloaded");
        std::fs::write(&installed, "good").unwrap();
        std::fs::write(&new, "broken").unwrap();
        let backup = install_binary(&new, &installed).unwrap();
        Rollback {
            installed: installed.clone(),
            backup: backup.clone(),
            failed_version: None,
        }
        .restore()
        .unwrap();
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "good");
        assert!(!backup.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_state_round_trips_and_tolerates_missing_fields() {
        let state: UpdateState = serde_json::from_str(r#"{"pinned": true}"#).unwrap();
        assert!(state.pinned);
        assert_eq!(state.skip_version, None);
        let text = serde_json::to_string(&state).unwrap();
        assert_eq!(serde_json::from_str::<UpdateState>(&text).unwrap(), state);
    }
}

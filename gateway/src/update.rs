//! Self-update: finding the latest GitHub release, downloading and verifying it, swapping the
//! installed binary, and restarting the proxy without dropping in-flight requests.
//!
//! Used by `retoken update` and by the proxy's background auto-update
//! (`RETOKEN_AUTO_UPDATE`, see [`spawn_auto_update`]).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use retoken_core::config::AutoUpdate;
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

/// First background check, a little after startup so logon is not slowed down.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(120);
/// Background checks after the first.
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Longest an old proxy waits for in-flight requests after a restart before exiting anyway.
pub const DRAIN_LIMIT: Duration = Duration::from_secs(10 * 60);

/// A release version (`major.minor.patch`; pre-release and build suffixes are ignored).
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

/// The release archive built for this platform, as named by the release workflow.
pub fn release_asset_name() -> Option<&'static str> {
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
            "no prebuilt release for {}-{}; build from source instead",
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

fn parse_release(body: &Value, asset: &str) -> Result<Release> {
    let tag = body["tag_name"]
        .as_str()
        .ok_or_else(|| anyhow!("release description has no tag_name"))?;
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
    let archive_path = work_dir.join(&release.asset);
    std::fs::write(&archive_path, &archive)?;
    unpack(&archive_path, work_dir)?;
    let binary = work_dir.join(BIN_NAME);
    if !binary.is_file() {
        bail!("{} does not contain {BIN_NAME}", release.asset);
    }
    Ok(binary)
}

/// Unpacks a `.zip` or `.tar.gz` with the system `tar` (bsdtar on Windows 10+, which reads
/// zip; GNU tar from Git or MSYS on PATH cannot, so Windows uses the system copy).
fn unpack(archive: &Path, into: &Path) -> Result<()> {
    let tar = if cfg!(windows) {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        PathBuf::from(system).join("System32").join("tar.exe")
    } else {
        PathBuf::from("tar")
    };
    let status = Command::new(&tar)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("could not run {} to unpack the release", tar.display()))?;
    if !status.success() {
        bail!("{} failed to unpack {}", tar.display(), archive.display());
    }
    Ok(())
}

/// The version a ReToken binary reports (`retoken --version`), which also proves it runs here.
pub fn binary_version(path: &Path) -> Result<Version> {
    let out = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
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
    let staged = dir.join(format!(".{BIN_NAME}.new"));
    std::fs::copy(new, &staged)
        .with_context(|| format!("could not write {} (permissions?)", staged.display()))?;
    let backup = free_backup_path(installed);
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

/// `retoken.old[.exe]`, or a numbered name while an earlier backup is still running (a
/// running executable cannot be deleted on Windows).
fn free_backup_path(installed: &Path) -> PathBuf {
    let dir = installed.parent().unwrap_or(Path::new("."));
    let stem = installed
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "retoken".into());
    let ext = installed
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for n in 0..100 {
        let suffix = if n == 0 { String::new() } else { n.to_string() };
        let candidate = dir.join(format!("{stem}.old{suffix}{ext}"));
        if !candidate.exists() || std::fs::remove_file(&candidate).is_ok() {
            return candidate;
        }
    }
    dir.join(format!("{stem}.old-{}{ext}", std::process::id()))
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
        .join(".retoken-update");
    let result = async {
        let binary = download_release(client, release, &work_dir).await?;
        let reported = binary_version(&binary)?;
        if reported != release.version {
            bail!(
                "release {} contains a binary reporting {reported}; not installing",
                release.tag
            );
        }
        install_binary(&binary, installed)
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
/// window and no inherited standard streams.
pub fn spawn_detached(
    exe: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    cwd: Option<&Path>,
) -> Result<u32> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
            return Ok(child.id());
        }
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("could not start {}", exe.display()))?;
    Ok(child.id())
}

static INSTALL_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Records the path this proxy was started from, before an update renames that file.
pub fn remember_install_path() {
    if let Ok(path) = std::env::current_exe() {
        let _ = INSTALL_PATH.set(path);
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

/// Starts a new proxy from the installed binary (it keeps retrying to bind until this one
/// lets go of the port) and asks this one to drain and exit. Same working directory and
/// environment, so the new proxy loads the same configuration.
pub fn restart_proxy() -> Result<()> {
    let exe = INSTALL_PATH
        .get()
        .cloned()
        .or_else(|| std::env::current_exe().ok())
        .ok_or_else(|| anyhow!("cannot tell where this proxy was started from"))?;
    spawn_detached(&exe, &["run"], &[(BIND_RETRY_ENV, "60")], None)?;
    shutdown_notify().notify_one();
    Ok(())
}

/// Checks for a newer release now and then every day, per `mode`: `notify` logs it, `install`
/// installs it and restarts the proxy. Does nothing for `off` or for a development build.
pub fn spawn_auto_update(mode: AutoUpdate) {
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
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        let mut tick = tokio::time::interval(CHECK_INTERVAL);
        loop {
            tick.tick().await;
            match check_once(mode, &installed).await {
                Ok(true) => return, // restarting into the new version
                Ok(false) => {}
                Err(e) => warn!("Auto-update check failed: {e:#}"),
            }
        }
    });
}

/// One background check. Returns true once a new version is installed and a restart started.
async fn check_once(mode: AutoUpdate, installed: &Path) -> Result<bool> {
    let client = http_client()?;
    let release = latest_release(&client).await?;
    let current = Version::current();
    if release.version <= current {
        debug!("ReToken {current} is up to date");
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
        "Installed ReToken {} (previous binary kept at {}); restarting once in-flight requests finish",
        release.version,
        backup.display()
    );
    restart_proxy()?;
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
        assert_eq!(v("1.3.0-rc.1"), v("1.3.0"));
        assert!(v("1.10.0") > v("1.9.9"));
        assert!(v("2.0.0") > v("1.99.99"));
        assert!(Version::parse("latest").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn release_description_is_parsed() {
        let body = json!({
            "tag_name": "v1.3.0",
            "assets": [
                {"name": "checksums.txt", "browser_download_url": "https://x/checksums.txt"},
                {"name": "retoken-x86_64-pc-windows-msvc.zip", "browser_download_url": "https://x/win.zip"}
            ]
        });
        let r = parse_release(&body, "retoken-x86_64-pc-windows-msvc.zip").unwrap();
        assert_eq!(r.version, Version::parse("1.3.0").unwrap());
        assert_eq!(r.archive_url, "https://x/win.zip");
        assert_eq!(r.checksums_url, "https://x/checksums.txt");
        assert!(parse_release(&body, "retoken-x86_64-unknown-linux-gnu.tar.gz").is_err());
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
    fn install_swaps_and_keeps_a_backup() {
        let dir = std::env::temp_dir().join(format!("retoken-install-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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

        // A second update replaces the first backup.
        std::fs::write(&new, "newer").unwrap();
        let backup2 = install_binary(&new, &installed).unwrap();
        assert_eq!(backup2, backup);
        assert_eq!(std::fs::read_to_string(&backup2).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "newer");
        assert!(!dir.join(format!(".{BIN_NAME}.new")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

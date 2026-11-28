//! `retoken update`: installs the latest release (or a given binary) over this one and
//! restarts the running proxy onto it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use gateway::handler::admin::RESTART_HEADER;
use gateway::update::{self, Version};
use retoken_core::config::AppConfig;

/// Options of `retoken update`.
#[derive(Debug, Default)]
pub struct UpdateOptions {
    /// Only report whether a newer release exists.
    pub check: bool,
    /// Install this binary instead of downloading a release (a local build, say).
    pub from: Option<PathBuf>,
    /// Leave the running proxy alone.
    pub no_restart: bool,
    /// Reinstall even when already on the latest release.
    pub force: bool,
}

pub async fn run_update(opts: UpdateOptions) -> Result<()> {
    let installed = std::env::current_exe().context("cannot tell where retoken is installed")?;
    let current = Version::current();

    let (new_version, backup) = if let Some(from) = &opts.from {
        let version = update::binary_version(from)?;
        if opts.check {
            println!(
                "{} is retoken {version} (installed: {current}).",
                from.display()
            );
            return Ok(());
        }
        let backup = update::install_binary(from, &installed)?;
        (version, backup)
    } else {
        let client = update::http_client()?;
        let release = update::latest_release(&client).await?;
        if release.version <= current && !opts.force {
            println!(
                "retoken {current} is up to date (latest release: {}).",
                release.tag
            );
            return Ok(());
        }
        if opts.check {
            println!(
                "retoken {} is available (installed: {current}). Run `retoken update` to install it.",
                release.version
            );
            return Ok(());
        }
        println!("Downloading retoken {} ...", release.version);
        let backup = update::apply_release(&client, &release, &installed).await?;
        (release.version, backup)
    };

    println!(
        "Installed retoken {new_version} at {} (was {current}; previous binary kept at {}).",
        installed.display(),
        backup.display()
    );
    if opts.no_restart {
        println!("Not restarting the proxy (--no-restart); it switches on its next start.");
        return Ok(());
    }
    restart_running_proxy(&installed, new_version).await
}

/// Moves the proxy on the configured port onto the new binary. Proxies with the restart
/// endpoint hand over gracefully; older ones are stopped and started again.
async fn restart_running_proxy(installed: &Path, new_version: Version) -> Result<()> {
    let port = AppConfig::load()?.port;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    let running = match client.get(format!("{base}/_retoken/stats")).send().await {
        Ok(resp) => resp.json::<serde_json::Value>().await.ok(),
        Err(e) if e.is_connect() => {
            println!("No proxy is running on port {port}; it will start on the new version.");
            return Ok(());
        }
        Err(e) => return Err(e).context(format!("could not reach the proxy on port {port}")),
    };
    let running_version = running
        .as_ref()
        .and_then(|stats| stats["version"].as_str())
        .and_then(Version::parse);

    if running_version.is_some() {
        let resp = client
            .post(format!("{base}/_retoken/restart"))
            .header(RESTART_HEADER, "1")
            .send()
            .await
            .context("restart request failed")?;
        if !resp.status().is_success() {
            bail!(
                "the proxy refused to restart ({}): {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
    } else {
        // Proxies from before `retoken update` existed have no restart endpoint.
        restart_by_port(port, installed)?;
    }

    wait_for_version(&client, &base, new_version).await?;
    println!("Proxy on port {port} is now running retoken {new_version}.");
    Ok(())
}

/// Polls the proxy until it reports `version`.
async fn wait_for_version(client: &reqwest::Client, base: &str, version: Version) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok(resp) = client.get(format!("{base}/_retoken/stats")).send().await {
            if let Ok(stats) = resp.json::<serde_json::Value>().await {
                if stats["version"].as_str().and_then(Version::parse) == Some(version) {
                    return Ok(());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    bail!("the proxy did not come back on retoken {version} within 60s; check `retoken doctor`")
}

/// Stops the ReToken process listening on `port` and starts the installed binary in its place.
/// Refuses if the port belongs to anything other than ReToken.
fn restart_by_port(port: u16, installed: &Path) -> Result<()> {
    let pid = listener_pid(port)?
        .ok_or_else(|| anyhow!("cannot find the process listening on port {port}"))?;
    let name = process_name(pid)?;
    if !name.to_ascii_lowercase().contains("retoken") {
        bail!("port {port} is held by {name} (pid {pid}), not ReToken; restart it yourself");
    }
    kill(pid)?;
    // Same place the logon launcher starts it from: the home directory, so a project's
    // retoken.json in the current directory is not picked up by accident.
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    update::spawn_detached(
        installed,
        &["run"],
        &[(update::BIND_RETRY_ENV, "30")],
        home.as_deref(),
    )?;
    Ok(())
}

/// The pid listening on 127.0.0.1:`port`, if any.
fn listener_pid(port: u16) -> Result<Option<u32>> {
    if cfg!(windows) {
        let out = run_text("netstat", &["-ano", "-p", "TCP"])?;
        Ok(parse_netstat_listener(&out, port))
    } else {
        let out = run_text(
            "lsof",
            &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"],
        )?;
        Ok(out.lines().find_map(|l| l.trim().parse().ok()))
    }
}

/// Finds the listening socket on `port` in `netstat -ano` output. A listening socket has a
/// zero remote address; matching on that instead of the "LISTENING" column works on every
/// Windows display language.
fn parse_netstat_listener(netstat: &str, port: u16) -> Option<u32> {
    let suffix = format!(":{port}");
    netstat.lines().find_map(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        match cols.as_slice() {
            [proto, local, remote, .., pid]
                if proto.eq_ignore_ascii_case("tcp")
                    && local.ends_with(&suffix)
                    && matches!(*remote, "0.0.0.0:0" | "[::]:0") =>
            {
                pid.parse().ok()
            }
            _ => None,
        }
    })
}

/// The executable name of `pid`.
fn process_name(pid: u32) -> Result<String> {
    if cfg!(windows) {
        let filter = format!("PID eq {pid}");
        let out = run_text("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"])?;
        Ok(out
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string())
    } else {
        Ok(run_text("ps", &["-p", &pid.to_string(), "-o", "comm="])?
            .trim()
            .to_string())
    }
}

fn kill(pid: u32) -> Result<()> {
    let pid = pid.to_string();
    let status = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/PID", &pid, "/F"])
            .stdout(Stdio::null())
            .status()?
    } else {
        Command::new("kill").arg(&pid).status()?
    };
    if !status.success() {
        bail!("could not stop process {pid}");
    }
    Ok(())
}

fn run_text(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run {program}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netstat_listener_is_found_by_zero_remote_address() {
        let out = "\r\nActive Connections\r\n\r\n  Proto  Local Address          Foreign Address        State           PID\r\n  \
TCP    127.0.0.1:8888         0.0.0.0:0              LISTENING       19340\r\n  \
TCP    127.0.0.1:8888         127.0.0.1:52011        ESTABLISHED     19340\r\n  \
TCP    127.0.0.1:52011        127.0.0.1:8888         ESTABLISHED     7000\r\n  \
TCP    127.0.0.1:18888        0.0.0.0:0              ABHÖREN         4242\r\n";
        assert_eq!(parse_netstat_listener(out, 8888), Some(19340));
        assert_eq!(parse_netstat_listener(out, 18888), Some(4242));
        assert_eq!(parse_netstat_listener(out, 8920), None);
    }
}

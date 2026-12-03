//! Starting the proxy daemon when nothing listens on its port, for the commands whose
//! clients fail outright without it: `retoken wrap` and Claude Code's `SessionStart` hook
//! (a session whose base URL is the proxy has no fallback to the direct API).

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

/// How long one probe of the proxy port may take. The proxy is on loopback, so a refused or
/// accepted connection answers in well under this.
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);
/// Pause between probes while waiting for a freshly started proxy to bind.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What [`ensure_running`] found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStart {
    /// Something was already listening on the port.
    AlreadyRunning,
    /// Nothing was; a background `retoken run` was started and is now listening.
    Started,
}

/// True when something accepts connections on `127.0.0.1:<port>`.
pub fn is_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
}

/// Makes sure the proxy listens on `port`: if nothing does, starts `retoken run` (this same
/// executable) as a detached background process and waits up to `ready_within` for it to bind.
/// The started proxy outlives the caller.
pub fn ensure_running(port: u16, ready_within: Duration) -> Result<DaemonStart> {
    ensure_running_with(port, ready_within, spawn_proxy)
}

/// [`ensure_running`] with the step that starts the proxy passed in, so tests need not start
/// a real one.
fn ensure_running_with(
    port: u16,
    ready_within: Duration,
    start: impl FnOnce() -> Result<()>,
) -> Result<DaemonStart> {
    if is_listening(port) {
        return Ok(DaemonStart::AlreadyRunning);
    }
    start()?;
    if wait_until(|| is_listening(port), ready_within) {
        Ok(DaemonStart::Started)
    } else {
        bail!(
            "the background proxy did not start listening on 127.0.0.1:{port} within {:.1}s; \
             start it manually with `retoken run` to see why",
            ready_within.as_secs_f32()
        )
    }
}

fn spawn_proxy() -> Result<()> {
    let exe = std::env::current_exe().context("could not find the retoken executable")?;
    gateway::update::spawn_detached(&exe, &["run"], &[], None, false)?;
    Ok(())
}

/// Polls `ready` every [`POLL_INTERVAL`] until it returns true or `limit` has passed; returns
/// whether it did.
fn wait_until(mut ready: impl FnMut() -> bool, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A loopback port that nothing listens on (bound once to find a free one, then released).
    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn a_listening_port_is_left_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = ensure_running_with(port, Duration::from_secs(1), || {
            panic!("must not start a second proxy")
        });
        assert_eq!(started.unwrap(), DaemonStart::AlreadyRunning);
    }

    #[test]
    fn a_free_port_gets_a_proxy_and_waits_for_it_to_bind() {
        let port = free_port();
        let (bound_tx, bound_rx) = std::sync::mpsc::channel();
        let started = ensure_running_with(port, Duration::from_secs(3), || {
            // Binds a little later, as a real proxy would, and keeps listening until the test ends.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
                bound_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(5));
                drop(listener);
            });
            Ok(())
        });
        bound_rx.recv().unwrap();
        assert_eq!(started.unwrap(), DaemonStart::Started);
    }

    #[test]
    fn a_proxy_that_never_binds_is_an_error() {
        let port = free_port();
        let err = ensure_running_with(port, Duration::from_millis(300), || Ok(())).unwrap_err();
        assert!(err.to_string().contains("retoken run"), "{err}");
    }

    #[test]
    fn a_failed_start_is_reported() {
        let port = free_port();
        let err =
            ensure_running_with(port, Duration::from_secs(1), || bail!("no exe")).unwrap_err();
        assert_eq!(err.to_string(), "no exe");
    }
}

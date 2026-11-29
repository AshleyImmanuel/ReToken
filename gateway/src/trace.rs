//! Opt-in request tracing for debugging and measurement: with `RETOKEN_TRACE_DIR` set, every
//! request body is saved twice, as the client sent it (`<n>-in.json`) and as ReToken forwarded
//! it (`<n>-out.json`). Off by default; traces contain prompts and tool output, so they stay
//! on the local disk and nowhere else.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

fn trace_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("RETOKEN_TRACE_DIR")?);
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    })
    .as_ref()
}

/// Saves the client's request body and the forwarded body when tracing is enabled.
pub fn record(path: &str, original: &[u8], forwarded: &[u8]) {
    let Some(dir) = trace_dir() else {
        return;
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let write = |suffix: &str, bytes: &[u8]| {
        let file = dir.join(format!("{pid}-{n:05}-{suffix}.json"));
        if let Err(e) = std::fs::write(&file, bytes) {
            tracing::warn!("Could not write trace {}: {e}", file.display());
        }
    };
    write("in", original);
    write("out", forwarded);
    tracing::debug!("Traced request {n} ({path})");
}

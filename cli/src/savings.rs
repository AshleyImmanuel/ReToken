//! A local ledger of what `retoken exec` trimmed, so sessions the proxy never sees (the Claude
//! desktop app, Antigravity) still show their savings in `retoken stats`.
//!
//! One JSON line per shortened run, appended to `exec-savings.jsonl` in ReToken's data
//! directory. Recording is best-effort: a failure never affects the command's output.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use compressors::ccr::CcrStore;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "exec-savings.jsonl";

#[derive(Serialize, Deserialize)]
struct Entry {
    ts: u64,
    original_bytes: u64,
    printed_bytes: u64,
}

/// Totals over every recorded run.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub runs: u64,
    pub original_bytes: u64,
    pub printed_bytes: u64,
}

impl Totals {
    pub fn saved_bytes(&self) -> u64 {
        self.original_bytes.saturating_sub(self.printed_bytes)
    }
}

fn ledger_path() -> PathBuf {
    CcrStore::default_dir().join(FILE_NAME)
}

/// Records one shortened run. Errors are ignored.
pub fn record(original_bytes: usize, printed_bytes: usize) {
    let _ = append(&ledger_path(), original_bytes, printed_bytes);
}

fn append(path: &Path, original_bytes: usize, printed_bytes: usize) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let entry = Entry {
        ts: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        original_bytes: original_bytes as u64,
        printed_bytes: printed_bytes as u64,
    };
    let mut line = serde_json::to_string(&entry)?;
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

/// Sums the ledger; a missing ledger or malformed lines count as nothing.
pub fn totals() -> Totals {
    totals_at(&ledger_path())
}

fn totals_at(path: &Path) -> Totals {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
        .fold(Totals::default(), |mut t, e| {
            t.runs += 1;
            t.original_bytes += e.original_bytes;
            t.printed_bytes += e.printed_bytes;
            t
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_sums_runs() {
        let dir = std::env::temp_dir().join(format!("retoken-savings-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_file(&path);
        assert_eq!(totals_at(&path), Totals::default());

        append(&path, 10_000, 1_000).unwrap();
        append(&path, 5_000, 500).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"garbage\n")
            .unwrap();

        let t = totals_at(&path);
        assert_eq!(t.runs, 2);
        assert_eq!(t.saved_bytes(), 13_500);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

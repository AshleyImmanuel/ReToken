#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let root = std::env::temp_dir().join(format!(
            "retoken-exec-contract-{}-{}",
            std::process::id(),
            now.as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn capture(&self, name: &str, bytes: &[u8]) -> Vec<u8> {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        self.exec(&path)
    }

    fn exec(&self, path: &Path) -> Vec<u8> {
        let output = Command::new(env!("CARGO_BIN_EXE_retoken"))
            .args(["exec", "--", "cat"])
            .arg(path)
            .env("RETOKEN_DATA_DIR", self.0.join("data"))
            .env("RETOKEN_AUTO_UPDATE", "off")
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        output.stdout
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn exec_preserves_source_and_binary_output_and_keeps_rare_json_outcomes() {
    let scratch = Scratch::new();
    let source = format!(
        "def f():\n{}",
        (0..300)
            .map(|i| format!("    item_{i} = {i}\n"))
            .collect::<String>()
    );
    assert_eq!(
        scratch.capture("example.py", source.as_bytes()),
        source.as_bytes()
    );
    let mut non_utf8 = b"INFO build step 100\n".repeat(300);
    non_utf8.push(0xff);
    assert_eq!(scratch.capture("mixed.bin", &non_utf8), non_utf8);

    let mut records: Vec<_> = (0..160)
        .map(|id| json!({"id":id,"status":"complete","message":"ordinary"}))
        .collect();
    records[80] = json!({"id":80,"status":"deferred","message":"ordinary"});
    let full = serde_json::to_vec_pretty(&records).unwrap();
    let trimmed = scratch.capture("sample.json", &full);
    let compressed: Vec<Value> =
        serde_json::from_slice(trimmed.split(|&b| b == b'\n').next().unwrap()).unwrap();
    assert!(compressed.contains(&records[80]));
    assert!(trimmed.len() < full.len() / 5);
}

#[test]
fn pasted_log_stays_verbatim_in_source() {
    let scratch = Scratch::new();
    let row = "2026-12-14T12:00:00 INFO build target worker compiled successfully in 19ms\n";
    let warning = "2026-12-14T12:00:00 WARN stale invoice schema";
    let failure = "2026-12-14T12:00:00 ERROR currencyCode is missing";
    let log = format!(
        "{}{warning}\n{failure}\n{}",
        row.repeat(100),
        row.repeat(100)
    );
    let source = format!("EXAMPLE = \"\"\"\n{log}\"\"\"\n");
    assert_eq!(
        scratch.capture("example.py", source.as_bytes()),
        source.as_bytes()
    );
    assert_eq!(
        scratch.capture("example", source.as_bytes()),
        source.as_bytes()
    );

    let trimmed = String::from_utf8(scratch.capture("build.log", log.as_bytes())).unwrap();
    assert!(trimmed.len() < log.len() / 2);
    assert!(trimmed.contains(warning));
    assert!(trimmed.contains(failure));
}

//! Opt-in Antigravity output filter. Never executes or rewrites the underlying command.
use compressors::ccr::CcrStore;
use compressors::tool_output::{is_wrappable_noisy_command, shorten_command_output};
use serde_json::{json, Value};
use std::io::{Read, Write};

const MAX_EVENT_BYTES: u64 = 8 * 1024 * 1024;

fn completed_output(input: &Value) -> Option<(&str, &str)> {
    if input["hookEventName"] != "PostToolUse"
        || input["toolCall"]["name"] != "run_command"
        || input["error"].as_str().is_some_and(|s| !s.is_empty())
        || input["toolCall"]["args"]["IsDaemon"] == true
    {
        return None;
    }
    let command = input["toolCall"]["args"]["CommandLine"].as_str()?;
    if !is_wrappable_noisy_command(command) {
        return None;
    }
    let result = input["result"].as_str()?;
    let (status, remainder) = result.split_once('\n')?;
    status
        .trim_end_matches('\r')
        .strip_prefix("Command exited with code ")?
        .strip_suffix('.')?
        .parse::<i32>()
        .ok()?;
    let mut offset = status.len() + 1;
    for line in remainder.split_inclusive('\n') {
        offset += line.len();
        match line.trim() {
            "" => {}
            "Command output:" => return Some(result.split_at(offset)),
            _ => return None,
        }
    }
    None
}

fn compress_result(prefix: &str, output: &str, store: &CcrStore) -> Option<String> {
    let shortened = shorten_command_output(output, store, "retoken_retrieve")?;
    Some(format!("{prefix}{shortened}"))
}

pub fn run_output_hook() -> anyhow::Result<()> {
    let mut raw = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_EVENT_BYTES + 1)
        .read_to_end(&mut raw)?;
    let replacement = (raw.len() as u64 <= MAX_EVENT_BYTES)
        .then(|| serde_json::from_slice::<Value>(&raw).ok())
        .flatten()
        .and_then(|input| {
            let (prefix, output) = completed_output(&input)?;
            let store = CcrStore::open(None).ok()?;
            let replacement = compress_result(prefix, output, &store)?;
            crate::savings::record(prefix.len() + output.len(), replacement.len());
            store.gc(compressors::ccr::store::MAX_AGE_SECS);
            Some(replacement)
        });
    let response = replacement.map_or_else(|| json!({}), |text| json!({"overwriteResult":text}));
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "Command exited with code 1.\r\n\r\n Command output:\r\n";

    fn event(command: &str, output: &str) -> Value {
        json!({
            "hookEventName": "PostToolUse",
            "toolCall": {"name": "run_command", "args": {"CommandLine": command}},
            "result": format!("{PREFIX}{output}")
        })
    }

    #[test]
    fn filters_completed_build_without_losing_exit_status_or_original() {
        let output = format!(
            "{}WARN invoice schema v2 is stale\nERROR missing currencyCode\n{}",
            "INFO compilation in progress for a target with normal output\n".repeat(100),
            "INFO compilation in progress for a different target\n".repeat(100)
        );
        let value = event("cargo test", &output);
        let (prefix, body) = completed_output(&value).unwrap();
        assert_eq!(prefix, PREFIX);
        let store = CcrStore::open_in_memory().unwrap();
        let shortened = compress_result(prefix, body, &store).unwrap();
        assert!(shortened.starts_with(PREFIX));
        assert!(shortened.contains("WARN invoice schema v2 is stale"));
        assert!(shortened.contains("ERROR missing currencyCode"));
        assert!(shortened.len() * 5 < output.len());
        let handle = shortened
            .split_once("handle \"")
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0;
        assert_eq!(store.retrieve(handle).unwrap().unwrap(), output.as_bytes());
    }

    #[test]
    fn leaves_non_builds_background_work_and_unknown_shapes_untouched() {
        assert!(completed_output(&event("cat app.py", "INFO some text")).is_none());
        assert!(completed_output(&event("cargo test | tail -5", "INFO some text")).is_none());
        let mut value = event("cargo test", "INFO some text");
        value["toolCall"]["args"]["IsDaemon"] = json!(true);
        assert!(completed_output(&value).is_none());
        value["toolCall"]["args"]["IsDaemon"] = json!(false);
        value["result"] = json!("Command is running in the background");
        assert!(completed_output(&value).is_none());
        value["result"] = json!(format!("{PREFIX}ok\n"));
        let (prefix, body) = completed_output(&value).unwrap();
        let store = CcrStore::open_in_memory().unwrap();
        assert!(compress_result(prefix, body, &store).is_none());
    }
}

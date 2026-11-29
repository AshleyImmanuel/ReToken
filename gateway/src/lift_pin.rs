//! Per-conversation pin for moving a subagent's opening context into the system prompt
//! (`compressors::opening`).
//!
//! The move must be identical on every turn of a conversation: thinking-block signatures and
//! the prompt cache both bind the earlier prompt, so a conversation that started unmoved must
//! stay unmoved even if the setting is turned on (or ReToken is updated) halfway through. The
//! decision is therefore made once, on the first turn, and remembered by a key derived from
//! that first message; later turns follow it. Pins are kept in memory and appended to
//! `<data dir>/lift-pins.txt` so they survive a restart.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Pins kept after a restart (the newest ones).
const MAX_PINS: usize = 100_000;

struct Pins {
    keys: HashSet<String>,
    file: Option<PathBuf>,
}

fn pins() -> &'static Mutex<Pins> {
    static PINS: OnceLock<Mutex<Pins>> = OnceLock::new();
    PINS.get_or_init(|| {
        if cfg!(test) {
            return Mutex::new(Pins {
                keys: HashSet::new(),
                file: None,
            });
        }
        let file = compressors::ccr::paths::dirs_or_default().join("lift-pins.txt");
        let lines: Vec<String> = std::fs::read_to_string(&file)
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default();
        let keep = lines.len().saturating_sub(MAX_PINS);
        if keep > 0 {
            let _ = std::fs::write(&file, lines[keep..].join("\n") + "\n");
        }
        Mutex::new(Pins {
            keys: lines.into_iter().skip(keep).collect(),
            file: Some(file),
        })
    })
}

/// Identifies a conversation by its client metadata and first message (markers stripped,
/// string and block forms unified), which stay the same on every turn.
fn conversation_key(body: &Value) -> Option<String> {
    let first = body.get("messages")?.as_array()?.first()?;
    let content = match first.get("content")? {
        Value::String(text) => serde_json::json!([{"type": "text", "text": text}]),
        other => strip_cache_control(other),
    };
    let mut hasher = Sha256::new();
    hasher.update(
        body.get("metadata")
            .map(Value::to_string)
            .unwrap_or_default(),
    );
    hasher.update(b"\n");
    hasher.update(content.to_string());
    Some(hex::encode(hasher.finalize()))
}

fn strip_cache_control(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| k.as_str() != "cache_control")
                .map(|(k, v)| (k.clone(), strip_cache_control(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(strip_cache_control).collect()),
        other => other.clone(),
    }
}

fn is_first_turn(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| {
            !msgs
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        })
}

/// Whether to move this request's opening context. On a first turn: yes if `enabled` and the
/// layout allows it, and the decision is pinned. On later turns: only if the first turn was
/// pinned.
pub fn should_lift(body: &Value, enabled: bool) -> bool {
    if !compressors::opening::can_lift(body) {
        return false;
    }
    let Some(key) = conversation_key(body) else {
        return false;
    };
    let mut pins = match pins().lock() {
        Ok(p) => p,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !is_first_turn(body) {
        return pins.keys.contains(&key);
    }
    if !enabled {
        return false;
    }
    if pins.keys.insert(key.clone()) {
        if let Some(file) = &pins.file {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)
            {
                let _ = writeln!(f, "{key}");
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(task: &str, history: bool) -> Value {
        let mut messages = vec![
            json!({"role": "user", "content": [{"type": "text", "text": task}]}),
            json!({"role": "system", "content": "c".repeat(3000)}),
        ];
        if history {
            messages
                .push(json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}));
            messages.push(json!({"role": "user", "content": "more"}));
        }
        json!({"system": [{"type": "text", "text": "s"}], "metadata": {"user_id": "u-test"}, "messages": messages})
    }

    #[test]
    fn decision_is_made_on_the_first_turn_and_kept() {
        let task = format!("pin-test-task-{}", std::process::id());
        // A conversation that started unlifted stays unlifted.
        assert!(!should_lift(&turn(&format!("{task}-a"), true), true));
        // A first turn is lifted when enabled, and its later turns follow.
        assert!(should_lift(&turn(&format!("{task}-b"), false), true));
        assert!(should_lift(&turn(&format!("{task}-b"), true), false));
        // Disabled on the first turn: never lifted later.
        assert!(!should_lift(&turn(&format!("{task}-c"), false), false));
        assert!(!should_lift(&turn(&format!("{task}-c"), true), true));
    }

    #[test]
    fn markers_do_not_change_the_key() {
        let mut a = turn("same", false);
        let b = a.clone();
        a["messages"][0]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        assert_eq!(conversation_key(&a), conversation_key(&b));
    }
}

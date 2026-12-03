//! `retoken hook`: Claude Code hooks that bring ReToken's savings to sessions whose model
//! traffic does not go through the proxy (the Claude desktop app pins its own API address).
//!
//! Two hooks, both installed in `~/.claude/settings.json`, which every Claude Code session
//! reads (terminal, IDE and desktop app):
//!
//! - `PreToolUse` on `Bash` and `PowerShell` (`retoken hook claude-tool`): a single plain noisy
//!   command (`cargo test`, `npm run build`, `python -m pytest`, see
//!   [`is_wrappable_noisy_command`]) is rewritten to `retoken exec -- <command>`: the same
//!   command with the same exit code, whose long output keeps its errors, failures and
//!   summaries and is saved in full for the `retoken_retrieve` tool. Anything else passes
//!   through untouched.
//! - `SessionStart` (`retoken hook claude-session --terse`): starts the proxy in the background
//!   if nothing listens on its port, because a session whose base URL is the proxy fails
//!   outright while it is down. Unless `install --no-terse`, it also adds the terse-mode
//!   persona to the session context, so replies are shorter. In sessions that also go
//!   through the proxy, the proxy sees it there and does not add its own copy.
//!
//! Any error in a hook leaves the session as it was: the hooks never block a tool call.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use compressors::tool_output::is_wrappable_noisy_command;
use retoken_core::config::{AppConfig, PERSONA_MARKER};
use serde_json::{json, Value};

use crate::daemon;

/// Every hook command this module manages contains this, which is how install and uninstall
/// recognise their own entries (including those of older versions, `hook claude-bash`).
const HOOK_MARKER: &str = "hook claude-";
const TOOL_HOOK_ARGS: &str = "hook claude-tool";
const SESSION_HOOK_ARGS: &str = "hook claude-session --terse";
/// The shell tools whose commands the `PreToolUse` hook rewrites.
const TOOL_MATCHER: &str = "Bash|PowerShell";
/// The hook events this module writes to.
const EVENTS: [&str; 2] = ["PreToolUse", "SessionStart"];
/// How long the `SessionStart` hook waits for a proxy it started to bind; well inside the
/// hook's 10-second timeout.
const SESSION_READY_WITHIN: Duration = Duration::from_secs(3);

/// Reads a `PreToolUse` event on stdin and prints the hook output (or nothing).
pub fn run_claude_tool_hook() -> Result<()> {
    let Some(input) = read_stdin() else {
        return Ok(());
    };
    let exe = std::env::current_exe().ok();
    if let Some(output) = rewrite(&input, exe.as_deref()) {
        println!("{output}");
    }
    Ok(())
}

/// Starts the proxy if it is down, then prints the `SessionStart` hook output: the terse-mode
/// persona as extra session context. `RETOKEN_TERSE_MODE=false` (or `terse_mode: false` in a
/// config file) turns the persona off, as it does for the proxy.
pub fn run_claude_session_hook(terse: bool) -> Result<()> {
    let _ = read_stdin(); // the event itself is not needed; drain it so the pipe closes cleanly
    let config = AppConfig::load().unwrap_or_default();
    if let Err(e) = daemon::ensure_running(config.port, SESSION_READY_WITHIN) {
        // Never block the session: it then reports the connection error itself.
        eprintln!("retoken: {e:#}");
    }
    if terse && config.terse_mode {
        println!("{}", session_output(&marked(&config.persona_prompt)));
    }
    Ok(())
}

/// The persona with [`PERSONA_MARKER`] in front, which tells the proxy not to add it again.
fn marked(persona: &str) -> String {
    if persona.starts_with(PERSONA_MARKER) {
        persona.to_string()
    } else {
        format!("{PERSONA_MARKER} {persona}")
    }
}

fn read_stdin() -> Option<String> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).ok()?;
    Some(input)
}

fn session_output(persona: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": persona
        }
    })
}

/// The hook output for one `PreToolUse` event, if its command should run through `retoken exec`.
fn rewrite(input: &str, exe: Option<&std::path::Path>) -> Option<Value> {
    // Windows PowerShell 5.1 prefixes a byte-order mark to text it pipes to a program.
    let event: Value = serde_json::from_str(input.trim_start_matches('\u{feff}')).ok()?;
    let tool = event.get("tool_name").and_then(Value::as_str)?;
    let tool_input = event.get("tool_input")?;
    if tool_input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let command = tool_input.get("command").and_then(Value::as_str)?;
    if !is_wrappable_noisy_command(command) {
        return None;
    }
    let exe = exe.map(|p| p.to_string_lossy().into_owned());
    let exe = exe.as_deref().unwrap_or("retoken");
    let wrapped = match tool {
        "Bash" => format!("{} exec -- {}", posix_word(exe), command.trim()),
        "PowerShell" => format!("& {} exec -- {}", powershell_word(exe), command.trim()),
        _ => return None,
    };
    let mut updated = tool_input.clone();
    updated["command"] = Value::String(wrapped);
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": updated
        }
    }))
}

/// A path as a POSIX shell word (Claude Code's Bash tool runs a POSIX shell, Git Bash on
/// Windows): forward slashes, single-quoted when needed.
fn posix_word(path: &str) -> String {
    let path = path.replace('\\', "/");
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':'))
    {
        path
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// A path as a PowerShell literal string, to be called with `&`.
fn powershell_word(path: &str) -> String {
    format!("'{}'", path.replace('\'', "''"))
}

fn settings_path() -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .ok_or_else(|| anyhow!("cannot find the home directory"))?;
    Ok(PathBuf::from(home).join(".claude").join("settings.json"))
}

fn is_our_entry(entry: &Value) -> bool {
    entry["hooks"].as_array().into_iter().flatten().any(|h| {
        h["command"]
            .as_str()
            .is_some_and(|c| c.contains(HOOK_MARKER))
    })
}

/// The event lists this module writes to, created as needed.
fn event_list<'a>(settings: &'a mut Value, event: &str) -> &'a mut Vec<Value> {
    if !settings.is_object() {
        *settings = json!({});
    }
    let hooks = settings
        .as_object_mut()
        .expect("object")
        .entry("hooks")
        .or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let list = hooks
        .as_object_mut()
        .expect("object")
        .entry(event)
        .or_insert_with(|| json!([]));
    if !list.is_array() {
        *list = json!([]);
    }
    list.as_array_mut().expect("array")
}

/// Removes this module's entries from `settings`, dropping event lists it leaves empty.
/// Returns false if there were none.
fn remove_hooks(settings: &mut Value) -> bool {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut removed = false;
    for event in EVENTS {
        let Some(list) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
            continue;
        };
        let before = list.len();
        list.retain(|entry| !is_our_entry(entry));
        removed |= before != list.len();
        if list.is_empty() {
            hooks.remove(event);
        }
    }
    removed
}

/// Makes `settings` hold exactly this module's hooks for `terse` (replacing older or
/// differently configured ones). Returns false if they were already in place.
fn set_hooks(settings: &mut Value, exe: &str, terse: bool) -> bool {
    let before = settings.clone();
    remove_hooks(settings);
    let command = |args: &str| format!("{} {args}", posix_word(exe));
    event_list(settings, "PreToolUse").push(json!({
        "matcher": TOOL_MATCHER,
        "hooks": [{"type": "command", "command": command(TOOL_HOOK_ARGS), "timeout": 10}]
    }));
    if terse {
        event_list(settings, "SessionStart").push(json!({
            "hooks": [{"type": "command", "command": command(SESSION_HOOK_ARGS), "timeout": 10}]
        }));
    }
    *settings != before
}

fn load_settings(path: &PathBuf) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON; not changing it", path.display())),
        _ => Ok(json!({})),
    }
}

fn save_settings(path: &PathBuf, settings: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if path.exists() {
        let backup = path.with_extension("json.before-retoken-hook");
        if !backup.exists() {
            std::fs::copy(path, &backup)
                .with_context(|| format!("could not back up {}", path.display()))?;
        }
    }
    std::fs::write(path, serde_json::to_string_pretty(settings)? + "\n")
        .with_context(|| format!("could not write {}", path.display()))
}

pub fn install(terse: bool) -> Result<()> {
    let path = settings_path()?;
    let mut settings = load_settings(&path)?;
    let exe = std::env::current_exe()
        .context("cannot locate the retoken binary")?
        .to_string_lossy()
        .into_owned();
    if set_hooks(&mut settings, &exe, terse) {
        save_settings(&path, &settings)?;
        println!(
            "Added the ReToken hooks to {}. New Claude Code sessions (terminal, IDE and desktop app) run noisy commands such as test runs and builds through `retoken exec`{}. Undo with `retoken hook uninstall`.",
            path.display(),
            if terse { ", and reply in ReToken's terse mode" } else { "" }
        );
    } else {
        println!("The ReToken hooks are already in {}.", path.display());
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let path = settings_path()?;
    let mut settings = load_settings(&path)?;
    if remove_hooks(&mut settings) {
        save_settings(&path, &settings)?;
        println!("Removed the ReToken hooks from {}.", path.display());
    } else {
        println!("No ReToken hooks in {}.", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn event(tool: &str, command: &str) -> String {
        json!({"hook_event_name": "PreToolUse", "tool_name": tool,
               "tool_input": {"command": command, "description": "d", "timeout": 120000}})
        .to_string()
    }

    fn wrapped(tool: &str, command: &str, exe: &str) -> Option<String> {
        rewrite(&event(tool, command), Some(Path::new(exe))).map(|out| {
            out["hookSpecificOutput"]["updatedInput"]["command"]
                .as_str()
                .unwrap()
                .to_string()
        })
    }

    #[test]
    fn noisy_bash_commands_are_wrapped_and_keep_other_fields() {
        let out = rewrite(
            &event("Bash", "cargo test --workspace"),
            Some(Path::new("/bin/retoken")),
        )
        .unwrap();
        let updated = &out["hookSpecificOutput"]["updatedInput"];
        assert_eq!(
            updated["command"],
            "/bin/retoken exec -- cargo test --workspace"
        );
        assert_eq!(updated["description"], "d");
        assert_eq!(updated["timeout"], 120000);
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert!(out["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none());
    }

    #[test]
    fn windows_paths_suit_each_shell() {
        let exe = r"C:\Program Files\it's\retoken.exe";
        assert_eq!(
            wrapped("Bash", "npm run build", exe).unwrap(),
            r"'C:/Program Files/it'\''s/retoken.exe' exec -- npm run build"
        );
        assert_eq!(
            wrapped("PowerShell", " cargo test ", exe).unwrap(),
            r"& 'C:\Program Files\it''s\retoken.exe' exec -- cargo test"
        );
    }

    #[test]
    fn everything_else_passes_through() {
        assert!(wrapped("Bash", "git status", "r").is_none());
        assert!(wrapped("Bash", "cd x && cargo test", "r").is_none());
        assert!(wrapped("PowerShell", "cargo test | Select-Object -Last 5", "r").is_none());
        assert!(wrapped("PowerShell", "$env:X='1'; cargo test", "r").is_none());
        assert!(wrapped("Read", "cargo test", "r").is_none());
        assert!(rewrite("not json", None).is_none());
        let with_bom = format!("\u{feff}{}", event("Bash", "cargo test"));
        assert!(rewrite(&with_bom, None).is_some());
        let background = json!({"tool_name": "Bash",
            "tool_input": {"command": "cargo test", "run_in_background": true}})
        .to_string();
        assert!(rewrite(&background, None).is_none());
    }

    #[test]
    fn session_hook_injects_the_persona() {
        let out = session_output("Be terse.");
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(out["hookSpecificOutput"]["additionalContext"], "Be terse.");
        // A custom persona still carries the marker the proxy looks for; the default already does.
        assert_eq!(marked("Be terse."), format!("{PERSONA_MARKER} Be terse."));
        let default = AppConfig::default().persona_prompt;
        assert_eq!(marked(&default), default);
    }

    #[test]
    fn install_is_idempotent_and_uninstall_keeps_other_hooks() {
        let other = json!({"matcher": "Edit", "hooks": [{"type": "command", "command": "lint"}]});
        let mut settings = json!({"env": {"A": "1"}, "hooks": {"PreToolUse": [other.clone()]}});
        let exe = r"C:\Program Files\retoken.exe";
        assert!(set_hooks(&mut settings, exe, false));
        assert!(!set_hooks(&mut settings, exe, false));
        assert_eq!(settings["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(settings["hooks"]["PreToolUse"][1]["matcher"], TOOL_MATCHER);
        assert!(settings["hooks"].get("SessionStart").is_none());
        assert_eq!(settings["env"]["A"], "1");

        // Turning terse mode on and off updates the entries in place.
        assert!(set_hooks(&mut settings, exe, true));
        assert_eq!(
            settings["hooks"]["SessionStart"].as_array().unwrap().len(),
            1
        );
        assert!(set_hooks(&mut settings, exe, false));
        assert!(settings["hooks"].get("SessionStart").is_none());

        assert!(remove_hooks(&mut settings));
        assert_eq!(settings["hooks"]["PreToolUse"], json!([other]));
        assert!(!remove_hooks(&mut settings));
    }

    #[test]
    fn install_replaces_the_older_bash_only_hook() {
        let mut settings = json!({"hooks": {"PreToolUse": [{"matcher": "Bash",
            "hooks": [{"type": "command", "command": "/x/retoken hook claude-bash", "timeout": 10}]}]}});
        assert!(set_hooks(&mut settings, "/x/retoken", false));
        let list = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0]["hooks"][0]["command"],
            "/x/retoken hook claude-tool"
        );
    }

    #[test]
    fn paths_are_quoted_for_the_shell() {
        assert_eq!(
            posix_word(r"C:\Users\me\.cargo\bin\retoken.exe"),
            "C:/Users/me/.cargo/bin/retoken.exe"
        );
        assert_eq!(
            posix_word("C:/Program Files/retoken.exe"),
            "'C:/Program Files/retoken.exe'"
        );
    }
}

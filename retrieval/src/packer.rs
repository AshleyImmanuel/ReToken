use serde_json::{json, Value};

/// Injects Anthropic prompt caching breakpoints (`cache_control: {"type": "ephemeral"}`).
///
/// 1. A rolling breakpoint on the last content block of the last message. Anthropic caches the
///    whole prefix up to a breakpoint (tools, system, and the full conversation history), and
///    on the next turn finds that prefix again via its lookback, so agent loops pay the cached
///    rate for everything but the newest turn.
/// 2. A breakpoint on the system prompt, which stays valid even when the history changes.
///
/// `tail_volatile`: the fresh tail (messages after the last assistant turn) will be rewritten
/// on the next request, e.g. a full file read that becomes an outline. Caching it would pay
/// the cache-write premium (1.25x, or 2x for 1h TTL) for bytes that are thrown away, so its
/// breakpoints, including the client's, move to the last assistant message instead and the
/// tail is billed as plain input (1x).
///
/// Existing client breakpoints are respected: nothing is added beyond Anthropic's limit of 4,
/// a message that already carries a breakpoint is left alone, and new markers prefer the
/// client's longest TTL but are fitted to their position (see [`fit_marker`]).
///
/// In Anthropic's API, `cache_control` MUST be placed on a content block (inside `system` or inside
/// a `messages` content array), NEVER directly as a root attribute of a message object.
pub fn inject_cache_breakpoint(request_body: &mut Value, tail_volatile: bool) {
    // Read before the tail is stripped: the client's tail marker still says which TTL it wants.
    let prefer_one_hour = markers_in_order(request_body)
        .iter()
        .any(|(_, one_hour)| *one_hour);
    if tail_volatile {
        strip_fresh_tail_breakpoints(request_body);
    }
    let mut budget =
        MAX_ANTHROPIC_CACHE_BREAKPOINTS.saturating_sub(count_cache_breakpoints(request_body));

    if budget > 0 {
        let target = request_body
            .get("messages")
            .and_then(|m| m.as_array())
            .and_then(|msgs| {
                if tail_volatile {
                    msgs.iter()
                        .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
                } else {
                    msgs.len().checked_sub(1)
                }
            });
        if let Some(i) = target {
            if mark_last_block(request_body, Section::Messages, i, prefer_one_hour) {
                budget -= 1;
            }
        }
    }

    if budget > 0 {
        mark_last_block(request_body, Section::System, 0, prefer_one_hour);
    }
}

/// The parts of a request in the order Anthropic processes cache breakpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Tools,
    System,
    Messages,
}

/// Where a block sits in processing order: section, message index (0 outside `messages`),
/// block index.
type BlockPos = (Section, usize, usize);

/// Every `cache_control` marker in processing order, with whether its TTL is 1h (anything
/// else, including no `ttl`, is the 5m default).
fn markers_in_order(request_body: &Value) -> Vec<(BlockPos, bool)> {
    let mut out = Vec::new();
    let mut collect = |section: Section, message: usize, v: Option<&Value>| {
        for (i, block) in v
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .enumerate()
        {
            if let Some(m) = block.get("cache_control") {
                let one_hour = m.get("ttl").and_then(|t| t.as_str()) == Some("1h");
                out.push(((section, message, i), one_hour));
            }
        }
    };
    collect(Section::Tools, 0, request_body.get("tools"));
    collect(Section::System, 0, request_body.get("system"));
    for (i, msg) in request_body
        .get("messages")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
        .enumerate()
    {
        collect(Section::Messages, i, msg.get("content"));
    }
    out
}

/// A marker for a new breakpoint at `pos`. Anthropic rejects a 1h breakpoint after a 5m one,
/// so it is 1h when a 1h marker follows, 5m when a 5m marker precedes, and otherwise 1h only
/// if `prefer_one_hour`. None when a 5m marker precedes and a 1h marker follows: no TTL fits.
/// Only `type` and `ttl` are written: fields such as `scope: "global"` are valid only on the
/// block the client put them on.
fn fit_marker(request_body: &Value, pos: BlockPos, prefer_one_hour: bool) -> Option<Value> {
    let markers = markers_in_order(request_body);
    let short_before = markers.iter().any(|(p, one_hour)| *p < pos && !one_hour);
    let long_after = markers.iter().any(|(p, one_hour)| *p > pos && *one_hour);
    let one_hour = match (short_before, long_after) {
        (true, true) => return None,
        (true, false) => false,
        (false, true) => true,
        (false, false) => prefer_one_hour,
    };
    Some(if one_hour {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    })
}

/// Removes breakpoints from messages after the last assistant turn.
fn strip_fresh_tail_breakpoints(request_body: &mut Value) {
    let Some(msgs) = request_body
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
    else {
        return;
    };
    let last_assistant = msgs
        .iter()
        .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"));
    let tail_start = last_assistant.map_or(0, |i| i + 1);
    for msg in &mut msgs[tail_start..] {
        if let Some(blocks) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
            for block in blocks.iter_mut().filter_map(|b| b.as_object_mut()) {
                block.remove("cache_control");
            }
        }
    }
}

/// The `system` value, or the content of message `message`.
fn section_content(request_body: &Value, section: Section, message: usize) -> Option<&Value> {
    match section {
        Section::System => request_body.get("system"),
        Section::Messages => request_body.get("messages")?.get(message)?.get("content"),
        Section::Tools => None,
    }
}

fn section_content_mut(
    request_body: &mut Value,
    section: Section,
    message: usize,
) -> Option<&mut Value> {
    match section {
        Section::System => request_body.get_mut("system"),
        Section::Messages => request_body
            .get_mut("messages")?
            .get_mut(message)?
            .get_mut("content"),
        Section::Tools => None,
    }
}

/// Index of the block that would take a new breakpoint: the last cacheable block (a non-empty
/// string counts as block 0). None if the content already has a breakpoint or has no such block.
fn breakpoint_slot(content: &Value) -> Option<usize> {
    match content {
        Value::String(text) if !text.is_empty() => Some(0),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b.get("cache_control").is_some()) {
                return None;
            }
            // Thinking blocks and empty text blocks cannot carry cache_control.
            blocks.iter().rposition(|b| {
                let kind = b.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let empty_text = kind == "text"
                    && b.get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .is_empty();
                b.is_object() && !matches!(kind, "thinking" | "redacted_thinking") && !empty_text
            })
        }
        _ => None,
    }
}

/// Puts a breakpoint, with a TTL fitted to its position, on the last cacheable block of the
/// `system` value or of message `message` (a string is converted to a text block). Returns
/// true if one was added; content that already has one, or where no TTL fits, is left alone.
fn mark_last_block(
    request_body: &mut Value,
    section: Section,
    message: usize,
    prefer_one_hour: bool,
) -> bool {
    let Some(slot) = section_content(request_body, section, message).and_then(breakpoint_slot)
    else {
        return false;
    };
    let Some(marker) = fit_marker(request_body, (section, message, slot), prefer_one_hour) else {
        return false;
    };
    let Some(content) = section_content_mut(request_body, section, message) else {
        return false;
    };
    if let Value::String(text) = content {
        *content = json!([{"type": "text", "text": std::mem::take(text)}]);
    }
    match content.get_mut(slot).and_then(|b| b.as_object_mut()) {
        Some(block) => {
            block.insert("cache_control".to_string(), marker);
            true
        }
        None => false,
    }
}

/// Adds a breakpoint after the leading `<system-reminder>` blocks of the first user message
/// (project instructions, attribution notes), which Claude Code sends identically to every
/// subagent before its own task text. Sibling subagents then read those blocks from the cache
/// instead of each writing them again. Only for a first turn with a breakpoint to spare; only
/// `cache_control` changes. Returns true if a marker was added.
pub fn inject_shared_preamble_breakpoint(request_body: &mut Value) -> bool {
    let is_first_turn = request_body
        .get("messages")
        .and_then(|m| m.as_array())
        .is_some_and(|msgs| {
            !msgs
                .iter()
                .any(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        });
    if !is_first_turn || count_cache_breakpoints(request_body) >= MAX_ANTHROPIC_CACHE_BREAKPOINTS {
        return false;
    }
    let Some(blocks) = request_body
        .get("messages")
        .and_then(|m| m.as_array())
        .and_then(|msgs| msgs.first())
        .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
    else {
        return false;
    };
    let run = blocks.iter().take_while(|b| is_system_reminder(b)).count();
    if run == 0
        || run == blocks.len()
        || !blocks[run - 1].is_object()
        || blocks[..run]
            .iter()
            .any(|b| b.get("cache_control").is_some())
    {
        return false;
    }
    let prefer_one_hour = prefers_one_hour_for_message_slot(request_body);
    let Some(marker) = fit_marker(
        request_body,
        (Section::Messages, 0, run - 1),
        prefer_one_hour,
    ) else {
        return false;
    };
    request_body["messages"][0]["content"][run - 1]["cache_control"] = marker;
    true
}

fn is_system_reminder(block: &Value) -> bool {
    block.get("type").and_then(|t| t.as_str()) == Some("text")
        && block
            .get("text")
            .and_then(|t| t.as_str())
            .is_some_and(|t| t.trim_start().starts_with("<system-reminder>"))
}

/// The preferred TTL for a new breakpoint early in `messages`: the longest TTL used on message
/// blocks, else the nearest marker before it (the last in `system`, else `tools`).
/// [`fit_marker`] then makes it valid for its position.
fn prefers_one_hour_for_message_slot(request_body: &Value) -> bool {
    let markers = markers_in_order(request_body);
    let in_messages: Vec<bool> = markers
        .iter()
        .filter(|((section, _, _), _)| *section == Section::Messages)
        .map(|(_, one_hour)| *one_hour)
        .collect();
    if in_messages.is_empty() {
        markers.last().is_some_and(|(_, one_hour)| *one_hour)
    } else {
        in_messages.contains(&true)
    }
}

/// Maximum number of `cache_control` breakpoints Anthropic accepts per request.
const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;

/// Counts `cache_control` markers already present on tools, system blocks, and message content blocks.
fn count_cache_breakpoints(request_body: &Value) -> usize {
    let blocks = |v: Option<&Value>| -> usize {
        v.and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|b| b.get("cache_control").is_some())
                    .count()
            })
            .unwrap_or(0)
    };
    let messages = request_body
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|msgs| msgs.iter().map(|m| blocks(m.get("content"))).sum())
        .unwrap_or(0);
    blocks(request_body.get("tools")) + blocks(request_body.get("system")) + messages
}

/// Injects a terse mode instruction if no terse instruction is already present.
pub fn inject_terse_mode(request_body: &mut Value) {
    let terse_text = "Respond with extreme brevity. Omit all pleasantries, filler words, and conversational framing. Output only the direct technical answer, code, or tool call.";

    // If top-level system exists (Anthropic format), append to it
    if let Some(system) = request_body.get_mut("system") {
        match system {
            Value::String(s) => {
                if !s.contains(terse_text) {
                    s.push_str("\n\n");
                    s.push_str(terse_text);
                }
                return;
            }
            Value::Array(arr) => {
                let already = arr.iter().any(|b| {
                    b.get("text")
                        .and_then(|t| t.as_str())
                        .map(|t| t.contains(terse_text))
                        .unwrap_or(false)
                });
                if !already {
                    arr.push(serde_json::json!({
                        "type": "text",
                        "text": terse_text
                    }));
                }
                return;
            }
            _ => {}
        }
    }

    // Otherwise handle OpenAI format in messages
    if let Some(messages) = request_body
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
    {
        let already = messages.iter().any(|m| {
            m.get("content")
                .and_then(|c| c.as_str())
                .map(|s| s.contains(terse_text))
                .unwrap_or(false)
        });
        if !already {
            let terse_instruction = serde_json::json!({
                "role": "system",
                "content": terse_text
            });
            messages.insert(0, terse_instruction);
        }
    }
}

/// Canonicalizes an OpenAI / Codex request payload for automatic server-side prefix caching without altering semantics.
///
/// OpenAI's prompt caching automatically caches prefixes >= 1,024 tokens.
/// To maximize cache hits across consecutive turns:
/// 1. Canonicalizes the `tools` array by sorting functions deterministically by name.
/// 2. Ensures the `developer` or `system` message is placed at index 0 of `messages`.
///
/// This does not drop or alter a single token of user instructions, code, comments, or tool parameters.
pub fn optimize_openai_prefix(request_body: &mut Value) {
    // 1. Deterministically sort tools by function name
    if let Some(tools) = request_body.get_mut("tools").and_then(|t| t.as_array_mut()) {
        tools.sort_by(|a, b| {
            let name_a = a
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or_default();
            let name_b = b
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or_default();
            name_a.cmp(name_b)
        });
    }

    // 2. Ensure system/developer message is at index 0 of messages
    if let Some(messages) = request_body
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
    {
        let mut system_idx = None;
        for (i, msg) in messages.iter().enumerate() {
            if let Some(role) = msg.get("role").and_then(|r| r.as_str()) {
                if role == "system" || role == "developer" {
                    system_idx = Some(i);
                    break;
                }
            }
        }

        if let Some(idx) = system_idx {
            if idx > 0 {
                let sys_msg = messages.remove(idx);
                messages.insert(0, sys_msg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_inject_cache_breakpoint_anthropic_format() {
        let mut body = json!({
            "system": "You are a helpful assistant",
            "messages": [
                {"role": "user", "content": "hello"}
            ]
        });

        inject_cache_breakpoint(&mut body, false);

        // System should now be an array of blocks with cache_control
        let sys = body["system"].as_array().unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["type"], "text");
        assert_eq!(sys[0]["cache_control"]["type"], "ephemeral");

        // Messages should NOT have cache_control on the message object
        let msgs = body["messages"].as_array().unwrap();
        assert!(msgs[0].get("cache_control").is_none());
        // ...but the rolling breakpoint sits on the last message's content block
        assert_eq!(msgs[0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(msgs[0]["content"][0]["text"], "hello");
    }

    #[test]
    fn test_rolling_breakpoint_caches_history_and_skips_thinking() {
        let mut body = json!({
            "system": [{"type": "text", "text": "sys"}],
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "..."},
                    {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "out"},
                    {"type": "text", "text": ""}
                ]}
            ]
        });
        inject_cache_breakpoint(&mut body, false);
        let last = &body["messages"][2]["content"];
        assert_eq!(
            last[0]["cache_control"]["type"], "ephemeral",
            "skips empty text"
        );
        assert!(last[1].get("cache_control").is_none());
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            body["messages"][0].get("content").unwrap().is_string(),
            "older turns untouched"
        );
    }

    #[test]
    fn test_volatile_tail_is_billed_as_plain_input() {
        // Claude Code style: 1h markers on system and on the newest tool result.
        let hour = json!({"type": "ephemeral", "ttl": "1h"});
        let mut body = json!({
            "system": [{"type": "text", "text": "sys", "cache_control": hour}],
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "full file",
                     "cache_control": hour}
                ]}
            ]
        });
        inject_cache_breakpoint(&mut body, true);
        assert!(body["messages"][2]["content"][0]
            .get("cache_control")
            .is_none());
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"], hour,
            "same TTL"
        );
        assert_eq!(count_cache_breakpoints(&body), 2);
    }

    #[test]
    fn test_new_breakpoint_never_puts_1h_after_5m() {
        // Seen live: 1h on system, a client 5m marker on messages[0], volatile tail. Copying
        // the longest client TTL put 1h on messages[1] after the 5m one: a 400 from Anthropic.
        let hour = json!({"type": "ephemeral", "ttl": "1h"});
        let five = json!({"type": "ephemeral", "ttl": "5m"});
        let mut body = json!({
            "system": [{"type": "text", "text": "sys", "cache_control": hour}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "q", "cache_control": five}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "reading"},
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "full file",
                     "cache_control": hour}
                ]}
            ]
        });
        inject_cache_breakpoint(&mut body, true);
        let added = &body["messages"][1]["content"][1]["cache_control"];
        assert_eq!(*added, json!({"type": "ephemeral"}), "5m after a 5m marker");
        assert_ttl_order_valid(&body);
    }

    #[test]
    fn test_new_breakpoint_skipped_when_no_ttl_fits() {
        // A 5m marker before the slot and a 1h marker after it: neither TTL is valid there.
        let hour = json!({"type": "ephemeral", "ttl": "1h"});
        let mut body = json!({
            "system": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "b"}
            ],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "q", "cache_control": hour}
            ]}]
        });
        let before = body.clone();
        inject_cache_breakpoint(&mut body, false);
        assert_eq!(body, before);
    }

    #[test]
    fn test_system_breakpoint_takes_1h_before_a_later_1h() {
        // The client caches only the tail, with 1h: a 5m system marker before it is a 400.
        let hour = json!({"type": "ephemeral", "ttl": "1h"});
        let mut body = json!({
            "system": "sys",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "q", "cache_control": hour}
            ]}]
        });
        inject_cache_breakpoint(&mut body, false);
        assert_eq!(body["system"][0]["cache_control"], hour);
        assert_ttl_order_valid(&body);
    }

    #[test]
    fn test_shared_preamble_breakpoint_respects_earlier_5m() {
        let mut body = json!({
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "<system-reminder>x</system-reminder>"},
                {"type": "text", "text": "task",
                 "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ]}]
        });
        // 5m on system, 1h after the slot: nothing fits, so nothing is added.
        let before = body.clone();
        assert!(!inject_shared_preamble_breakpoint(&mut body));
        assert_eq!(body, before);
    }

    /// Anthropic's rule: walking tools, system, messages, no 1h marker follows a 5m one.
    fn assert_ttl_order_valid(body: &Value) {
        let markers = markers_in_order(body);
        let first_short = markers.iter().position(|(_, one_hour)| !one_hour);
        if let Some(i) = first_short {
            assert!(
                markers[i..].iter().all(|(_, one_hour)| !one_hour),
                "1h after 5m: {body}"
            );
        }
    }

    #[test]
    fn test_client_marker_scope_is_never_copied() {
        // Claude Code marks system[0] with scope "global"; copying it to later blocks is a 400.
        let mut body = json!({
            "system": [
                {"type": "text", "text": "a",
                 "cache_control": {"type": "ephemeral", "ttl": "1h", "scope": "global"}},
                {"type": "text", "text": "b"}
            ],
            "messages": [{"role": "user", "content": "q"}]
        });
        inject_cache_breakpoint(&mut body, false);
        let added = &body["messages"][0]["content"][0]["cache_control"];
        assert_eq!(*added, json!({"type": "ephemeral", "ttl": "1h"}));
        assert!(
            body["system"][1].get("cache_control").is_none(),
            "system already marked"
        );
    }

    #[test]
    fn test_client_breakpoints_are_respected() {
        // Client (e.g. Claude Code) already caches the tail; only the system slot is added.
        let mut body = json!({
            "system": "sys",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "q", "cache_control": {"type": "ephemeral"}}
            ]}]
        });
        inject_cache_breakpoint(&mut body, false);
        assert_eq!(count_cache_breakpoints(&body), 2);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn test_inject_cache_breakpoint_respects_anthropic_limit() {
        let marked = json!({"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}});
        let mut body = json!({
            "tools": [{"name": "a", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
            "system": [{"type": "text", "text": "sys"}],
            "messages": [
                {"role": "user", "content": [marked.clone(), marked.clone(), marked]}
            ]
        });
        inject_cache_breakpoint(&mut body, false);
        assert!(
            body["system"][0].get("cache_control").is_none(),
            "a 5th breakpoint must not be injected"
        );
    }

    #[test]
    fn test_optimize_openai_prefix_canonicalization() {
        let mut body = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "user", "content": "Analyze code."},
                {"role": "system", "content": "You are a code assistant."}
            ],
            "tools": [
                {
                    "type": "function",
                    "function": {"name": "write_file", "description": "Write a file"}
                },
                {
                    "type": "function",
                    "function": {"name": "diff_file", "description": "Diff a file"}
                },
                {
                    "type": "function",
                    "function": {"name": "read_file", "description": "Read a file"}
                }
            ]
        });

        optimize_openai_prefix(&mut body);

        // System message must be moved to index 0
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");

        // Tools must be sorted alphabetically by function name
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["function"]["name"], "diff_file");
        assert_eq!(tools[1]["function"]["name"], "read_file");
        assert_eq!(tools[2]["function"]["name"], "write_file");
    }
}

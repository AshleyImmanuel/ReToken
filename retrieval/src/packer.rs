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
/// a message that already carries a breakpoint is left alone, and new markers copy the
/// client's TTL (Anthropic rejects a shorter-TTL breakpoint before a longer one).
///
/// In Anthropic's API, `cache_control` MUST be placed on a content block (inside `system` or inside
/// a `messages` content array), NEVER directly as a root attribute of a message object.
pub fn inject_cache_breakpoint(request_body: &mut Value, tail_volatile: bool) {
    let marker = client_marker(request_body).unwrap_or_else(|| json!({"type": "ephemeral"}));
    if tail_volatile {
        strip_fresh_tail_breakpoints(request_body);
    }
    let mut budget =
        MAX_ANTHROPIC_CACHE_BREAKPOINTS.saturating_sub(count_cache_breakpoints(request_body));

    if budget > 0 {
        let messages = request_body
            .get_mut("messages")
            .and_then(|m| m.as_array_mut());
        let target = messages.and_then(|msgs| {
            if tail_volatile {
                msgs.iter_mut()
                    .rev()
                    .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
            } else {
                msgs.last_mut()
            }
        });
        if let Some(content) = target.and_then(|msg| msg.get_mut("content")) {
            if mark_last_block(content, &marker) {
                budget -= 1;
            }
        }
    }

    if budget > 0 {
        if let Some(system) = request_body.get_mut("system") {
            mark_last_block(system, &marker);
        }
    }
}

/// A marker for new breakpoints that matches the client's TTL (preferring the longest it uses).
/// Only `type` and `ttl` are copied: other fields such as `scope: "global"` are valid only on
/// the block the client put them on, and Anthropic rejects them elsewhere.
fn client_marker(request_body: &Value) -> Option<Value> {
    let mut ttls: Vec<Option<String>> = Vec::new();
    let mut collect = |v: Option<&Value>| {
        for block in v.and_then(|v| v.as_array()).into_iter().flatten() {
            if let Some(m) = block.get("cache_control") {
                ttls.push(m.get("ttl").and_then(|t| t.as_str()).map(str::to_string));
            }
        }
    };
    collect(request_body.get("tools"));
    collect(request_body.get("system"));
    for msg in request_body
        .get("messages")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
    {
        collect(msg.get("content"));
    }
    if ttls.is_empty() {
        return None;
    }
    let ttl = ttls
        .iter()
        .flatten()
        .find(|t| t.as_str() == "1h")
        .or_else(|| ttls.iter().flatten().next());
    Some(match ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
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

/// Puts `marker` on the last cacheable block of `content` (a string is converted to a text
/// block). Returns true if a breakpoint was added. Content that already has one is left alone.
fn mark_last_block(content: &mut Value, marker: &Value) -> bool {
    match content {
        Value::String(text) if !text.is_empty() => {
            *content = json!([
                {"type": "text", "text": std::mem::take(text), "cache_control": marker}
            ]);
            true
        }
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b.get("cache_control").is_some()) {
                return false;
            }
            // Thinking blocks and empty text blocks cannot carry cache_control.
            let target = blocks.iter_mut().rev().find(|b| {
                let kind = b.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let empty_text = kind == "text"
                    && b.get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .is_empty();
                !matches!(kind, "thinking" | "redacted_thinking") && !empty_text
            });
            match target.and_then(|b| b.as_object_mut()) {
                Some(block) => {
                    block.insert("cache_control".to_string(), marker.clone());
                    true
                }
                None => false,
            }
        }
        _ => false,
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
    let marker = message_marker(request_body);
    let Some(blocks) = request_body
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
        .and_then(|msgs| msgs.first_mut())
        .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get_mut("content"))
        .and_then(|c| c.as_array_mut())
    else {
        return false;
    };
    let is_reminder = |b: &Value| {
        b.get("type").and_then(|t| t.as_str()) == Some("text")
            && b.get("text")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t.trim_start().starts_with("<system-reminder>"))
    };
    let run = blocks.iter().take_while(|b| is_reminder(b)).count();
    if run == 0
        || run == blocks.len()
        || blocks[..run]
            .iter()
            .any(|b| b.get("cache_control").is_some())
    {
        return false;
    }
    match blocks[run - 1].as_object_mut() {
        Some(block) => {
            block.insert("cache_control".to_string(), marker);
            true
        }
        None => false,
    }
}

/// A marker for a new breakpoint early in `messages`: it must not be shorter-lived than any
/// marker after it, so it takes the longest TTL used on message blocks (else the system's).
fn message_marker(request_body: &Value) -> Value {
    let mut one_hour = false;
    let mut saw_message_marker = false;
    for msg in request_body
        .get("messages")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
    {
        for block in msg
            .get("content")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(m) = block.get("cache_control") {
                saw_message_marker = true;
                one_hour |= m.get("ttl").and_then(|t| t.as_str()) == Some("1h");
            }
        }
    }
    if !saw_message_marker {
        // Then the nearest marker before it is the last one in `system` (or `tools`); TTLs
        // may only shrink along the prompt, so copy that one.
        let last_ttl = ["system", "tools"].iter().find_map(|key| {
            request_body
                .get(*key)
                .and_then(|v| v.as_array())
                .and_then(|blocks| blocks.iter().rev().find_map(|b| b.get("cache_control")))
                .map(|m| m.get("ttl").and_then(|t| t.as_str()).map(str::to_string))
        });
        return match last_ttl.flatten() {
            Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
            None => json!({"type": "ephemeral"}),
        };
    }
    if one_hour {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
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

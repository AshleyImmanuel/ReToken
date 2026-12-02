use serde_json::Value;
use tracing::debug;

/// Inject the `retoken_retrieve` tool into the request's tools array using provider-specific schema.
/// Only adds it if not already present.
pub fn inject_ccr_tool_for_provider(body: &mut Value, is_anthropic: bool) {
    let tools = body.as_object_mut().and_then(|obj| {
        if !obj.contains_key("tools") {
            obj.insert("tools".to_string(), Value::Array(Vec::new()));
        }
        obj.get_mut("tools").and_then(|t| t.as_array_mut())
    });

    let Some(tools) = tools else {
        return;
    };

    if is_anthropic {
        let already_present = tools
            .iter()
            .any(|t| t.get("name").and_then(|n| n.as_str()) == Some("retoken_retrieve"));
        if !already_present {
            tools.push(crate::ccr::ccr_tool_schema());
            debug!("Injected Anthropic retoken_retrieve tool schema");
        }
    } else {
        let already_present = tools.iter().any(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                == Some("retoken_retrieve")
        });
        if !already_present {
            let openai_schema = serde_json::json!({
                "type": "function",
                "function": {
                    "name": "retoken_retrieve",
                    "description": "Fetch original data for a given ccr:... handle.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "handle": {
                                "type": "string",
                                "description": "CCR handle"
                            }
                        },
                        "required": ["handle"]
                    }
                }
            });
            tools.push(openai_schema);
            debug!("Injected OpenAI retoken_retrieve tool schema");
        }
    }
}

/// Returns the name of a client-provided retrieval tool (e.g. the `retoken mcp` server, exposed
/// as `mcp__retoken__retoken_retrieve` by Claude Code or `retoken_retoken_retrieve` by
/// opencode), if the request's tool list contains one.
///
/// Clients with tool search (Claude Code with `ENABLE_TOOL_SEARCH`) defer MCP tools: they are
/// not in `tools`, only named in a deferred-tools listing in the prompt, and the model loads
/// them through `ToolSearch` before calling. Such a name counts too when a `ToolSearch` tool
/// is present to load it.
pub fn find_client_retrieve_tool(body: &Value) -> Option<String> {
    let tools = body.get("tools").and_then(|t| t.as_array());
    let tool_name = |t: &Value| {
        t.get("name")
            .or_else(|| t.get("function").and_then(|f| f.get("name")))
            .and_then(|n| n.as_str())
            .map(str::to_string)
    };
    let suffix = crate::pipeline::PROXY_RETRIEVE_TOOL;
    if let Some(name) = tools
        .into_iter()
        .flatten()
        .filter_map(tool_name)
        .find(|n| n.ends_with(suffix))
    {
        return Some(name);
    }
    let has_tool_search = tools
        .into_iter()
        .flatten()
        .filter_map(tool_name)
        .any(|n| n == "ToolSearch");
    if !has_tool_search {
        return None;
    }
    prompt_texts(body).find_map(|t| deferred_tool_name(t, suffix))
}

/// Text the client wrote into the prompt: the top-level `system` and the text of `user` and
/// `system` messages. Tool results and assistant turns are excluded: a file or reply that
/// merely mentions the tool's name does not make it loadable.
fn prompt_texts(body: &Value) -> impl Iterator<Item = &str> {
    let messages = body
        .get("messages")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
        .filter(|m| {
            matches!(
                m.get("role").and_then(|r| r.as_str()),
                Some("user" | "system")
            )
        })
        .filter_map(|m| m.get("content"));
    body.get("system")
        .into_iter()
        .chain(messages)
        .flat_map(content_texts)
}

/// The plain text of a content value: a string, or the `text` of its `type: "text"` blocks.
fn content_texts(content: &Value) -> Vec<&str> {
    match content {
        Value::String(s) => vec![s.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect(),
        _ => Vec::new(),
    }
}

/// Finds an MCP-style tool name (`mcp__server__..._retoken_retrieve`) listed in `text`.
/// Deferred-tool listings put one name per line (optionally bulleted); a name inside prose,
/// such as a user asking about the tool, is not a listing and does not count.
fn deferred_tool_name(text: &str, suffix: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let name = line.trim();
        let name = name.strip_prefix("- ").unwrap_or(name);
        let is_name = name.starts_with("mcp__")
            && name.ends_with(suffix)
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        is_name.then(|| name.to_string())
    })
}

/// Backwards-compatible CCR tool injection (defaults to Anthropic schema).
pub fn inject_ccr_tool(body: &mut Value) {
    inject_ccr_tool_for_provider(body, true);
}

/// True if one of the conversation's first two messages contains `needle`: where a client's
/// session-start context lands (Claude Code puts SessionStart hook output in the first user
/// message). Reads Anthropic/OpenAI `messages` and Gemini `contents`, string or block content.
pub fn opening_messages_contain(body: &Value, needle: &str) -> bool {
    let text_has = |v: &Value| v.as_str().is_some_and(|s| s.contains(needle));
    let blocks_have = |blocks: Option<&Value>| match blocks {
        Some(Value::String(s)) => s.contains(needle),
        Some(Value::Array(parts)) => parts.iter().any(|p| text_has(&p["text"])),
        _ => false,
    };
    let opening = |key: &str| {
        body.get(key)
            .and_then(Value::as_array)
            .map(|m| m.iter().take(2).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    opening("messages")
        .into_iter()
        .any(|m| blocks_have(m.get("content")))
        || opening("contents")
            .into_iter()
            .any(|m| blocks_have(m.get("parts")))
}

/// Inject the output persona prompt to force terse LLM output, respecting provider protocols.
pub fn inject_output_persona_for_provider(body: &mut Value, persona: &str, is_anthropic: bool) {
    if persona.trim().is_empty() {
        return;
    }

    if is_anthropic {
        // Anthropic: system prompt MUST be placed in top-level "system" field
        if let Some(obj) = body.as_object_mut() {
            if let Some(system) = obj.get_mut("system") {
                match system {
                    Value::String(s) => {
                        if !s.contains(persona) {
                            s.push_str("\n\n");
                            s.push_str(persona);
                        }
                    }
                    Value::Array(arr) => {
                        let already = arr.iter().any(|block| {
                            block
                                .get("text")
                                .and_then(|t| t.as_str())
                                .map(|s| s.contains(persona))
                                .unwrap_or(false)
                        });
                        if !already {
                            arr.push(serde_json::json!({
                                "type": "text",
                                "text": persona
                            }));
                        }
                    }
                    _ => {
                        *system = Value::String(persona.to_string());
                    }
                }
            } else {
                obj.insert("system".to_string(), Value::String(persona.to_string()));
            }
        }
    } else {
        // OpenAI / Generic: system prompt belongs in messages array
        if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
            let mut found_system = false;
            for msg in messages.iter_mut() {
                if msg.get("role").and_then(|r| r.as_str()) == Some("system") {
                    found_system = true;
                    match msg.get_mut("content") {
                        Some(Value::String(s)) => {
                            if !s.contains(persona) {
                                s.push_str("\n\n");
                                s.push_str(persona);
                            }
                        }
                        // Content-part arrays: append a text part unless already present.
                        Some(Value::Array(parts)) => {
                            let already = parts.iter().any(|p| {
                                p.get("text")
                                    .and_then(|t| t.as_str())
                                    .is_some_and(|t| t.contains(persona))
                            });
                            if !already {
                                parts.push(serde_json::json!({"type": "text", "text": persona}));
                            }
                        }
                        _ => {}
                    }
                    break;
                }
            }

            if !found_system {
                let msg = serde_json::json!({
                    "role": "system",
                    "content": persona
                });
                messages.insert(0, msg);
            }
        }
    }
}

/// Backwards-compatible output persona injection.
pub fn inject_output_persona(body: &mut Value, persona: &str) {
    // If top-level system is present or there are no messages, treat as Anthropic
    let is_anthropic = body.get("system").is_some() || body.get("messages").is_none();
    inject_output_persona_for_provider(body, persona, is_anthropic);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_session_context_in_opening_messages_only() {
        let block = json!({"type": "text", "text": "<system-reminder>[ReToken terse mode] x</system-reminder>"});
        let anthropic = json!({"messages": [{"role": "user", "content": [block]}]});
        assert!(opening_messages_contain(&anthropic, "[ReToken terse mode]"));

        let gemini =
            json!({"contents": [{"role": "user", "parts": [{"text": "[ReToken terse mode]"}]}]});
        assert!(opening_messages_contain(&gemini, "[ReToken terse mode]"));

        let later = json!({"messages": [
            {"role": "user", "content": "a"}, {"role": "assistant", "content": "b"},
            {"role": "user", "content": "[ReToken terse mode]"}]});
        assert!(!opening_messages_contain(&later, "[ReToken terse mode]"));
        assert!(!opening_messages_contain(
            &json!({}),
            "[ReToken terse mode]"
        ));
    }

    #[test]
    fn test_anthropic_persona_injection_top_level_string() {
        let mut body = json!({
            "system": "Base instruction",
            "messages": [{"role": "user", "content": "hello"}]
        });
        inject_output_persona_for_provider(&mut body, "Be terse", true);

        // System prompt appended to top-level system
        let sys = body.get("system").and_then(|s| s.as_str()).unwrap();
        assert!(sys.contains("Base instruction"));
        assert!(sys.contains("Be terse"));

        // Messages array MUST NOT have role: system inserted!
        let msgs = body.get("messages").and_then(|m| m.as_array()).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
    }

    #[test]
    fn test_anthropic_persona_injection_missing_system() {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hello"}]
        });
        inject_output_persona_for_provider(&mut body, "Be terse", true);

        let sys = body.get("system").and_then(|s| s.as_str()).unwrap();
        assert_eq!(sys, "Be terse");

        let msgs = body.get("messages").and_then(|m| m.as_array()).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
    }

    #[test]
    fn test_openai_persona_injection() {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hello"}]
        });
        inject_output_persona_for_provider(&mut body, "Be terse", false);

        let msgs = body.get("messages").and_then(|m| m.as_array()).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "Be terse");
        assert_eq!(msgs[1]["role"], "user");
    }

    #[test]
    fn test_find_client_retrieve_tool() {
        let claude = json!({"tools": [
            {"name": "Read", "input_schema": {}},
            {"name": "mcp__retoken__retoken_retrieve", "input_schema": {}}
        ]});
        assert_eq!(
            find_client_retrieve_tool(&claude).as_deref(),
            Some("mcp__retoken__retoken_retrieve")
        );
        let openai = json!({"tools": [
            {"type": "function", "function": {"name": "retoken_retoken_retrieve"}}
        ]});
        assert_eq!(
            find_client_retrieve_tool(&openai).as_deref(),
            Some("retoken_retoken_retrieve")
        );
        assert_eq!(
            find_client_retrieve_tool(&json!({"tools": [{"name": "Bash"}]})),
            None
        );
        assert_eq!(find_client_retrieve_tool(&json!({})), None);
    }

    #[test]
    fn test_find_deferred_retrieve_tool_via_tool_search() {
        let body = json!({
            "tools": [{"name": "ToolSearch"}, {"name": "Read"}],
            "messages": [{"role": "system", "content": [{"type": "text",
                "text": "Deferred tools:\nmcp__caveman__caveman_retrieve\nmcp__retoken__retoken_retrieve\n"}]}]
        });
        assert_eq!(
            find_client_retrieve_tool(&body).as_deref(),
            Some("mcp__retoken__retoken_retrieve")
        );
        // Without ToolSearch the model could not load a merely-named tool.
        let no_search = json!({"tools": [{"name": "Read"}], "messages": body["messages"].clone()});
        assert_eq!(find_client_retrieve_tool(&no_search), None);
    }

    #[test]
    fn test_retrieve_tool_named_only_in_tool_output_is_not_loadable() {
        // Reading a file that mentions the tool must not enable elision.
        let body = json!({
            "tools": [{"name": "ToolSearch"}, {"name": "Read"}],
            "messages": [
                {"role": "user", "content": "explain inject.rs"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "uses mcp__retoken__retoken_retrieve"},
                    {"type": "tool_use", "id": "r1", "name": "Read", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r1",
                    "content": [{"type": "text", "text": "// mcp__retoken__retoken_retrieve"}]}]}
            ]
        });
        assert_eq!(find_client_retrieve_tool(&body), None);
    }

    #[test]
    fn test_retrieve_tool_named_in_prose_is_not_a_listing() {
        // A user asking about the tool is not the client deferring it.
        let body = json!({
            "tools": [{"name": "ToolSearch"}],
            "messages": [{"role": "user", "content":
                "why does mcp__retoken__retoken_retrieve not show up?"}]
        });
        assert_eq!(find_client_retrieve_tool(&body), None);
        let bulleted = json!({
            "tools": [{"name": "ToolSearch"}],
            "messages": [{"role": "user", "content":
                "Deferred tools:\n- mcp__retoken__retoken_retrieve\n"}]
        });
        assert_eq!(
            find_client_retrieve_tool(&bulleted).as_deref(),
            Some("mcp__retoken__retoken_retrieve")
        );
    }

    #[test]
    fn test_openai_ccr_tool_schema_format() {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hello"}]
        });
        inject_ccr_tool_for_provider(&mut body, false);

        let tools = body.get("tools").and_then(|t| t.as_array()).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "retoken_retrieve");
        assert!(tools[0]["function"]["parameters"].is_object());
    }

    #[test]
    fn test_anthropic_ccr_tool_schema_format() {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hello"}]
        });
        inject_ccr_tool_for_provider(&mut body, true);

        let tools = body.get("tools").and_then(|t| t.as_array()).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "retoken_retrieve");
        assert!(tools[0]["input_schema"].is_object());
    }
}

//! Moves a Claude Code subagent's opening context into the system prompt.
//!
//! A subagent's first turn is laid out as `[user: reminders, task] [system: context]`: the
//! system-role context (deferred-tool list, environment, skills, date) is identical for every
//! sibling but comes after each agent's own task text, so every sibling writes it to the prompt
//! cache again. Appending it to the top-level `system` instead puts it in the prefix the
//! siblings share. No text is edited, split or dropped; only its position changes, and it is
//! moved the same way on every turn of a conversation (see the gateway's lift pin).

use serde_json::Value;

/// Smallest opening context worth moving.
const MIN_CONTEXT_BYTES: usize = 2048;

fn role(message: &Value) -> Option<&str> {
    message.get("role").and_then(|r| r.as_str())
}

/// True if the request has the layout this module handles: top-level `system` is an array and
/// the messages before the first assistant turn are exactly `[user, system]`, the system one
/// holding only text of at least [`MIN_CONTEXT_BYTES`].
pub fn can_lift(body: &Value) -> bool {
    if !body.get("system").is_some_and(Value::is_array) {
        return false;
    }
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let first_assistant = msgs
        .iter()
        .position(|m| role(m) == Some("assistant"))
        .unwrap_or(msgs.len());
    if first_assistant != 2 || role(&msgs[0]) != Some("user") || role(&msgs[1]) != Some("system") {
        return false;
    }
    match msgs[1].get("content") {
        Some(Value::String(text)) => text.len() >= MIN_CONTEXT_BYTES,
        Some(Value::Array(blocks)) => {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                && blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                    .map(str::len)
                    .sum::<usize>()
                    >= MIN_CONTEXT_BYTES
        }
        _ => false,
    }
}

/// Moves the opening system-role message to the end of the top-level `system` array, keeping
/// its blocks (and any `cache_control` on them) as they are. Returns false and leaves the
/// body untouched when [`can_lift`] does not hold.
pub fn lift_opening_context(body: &mut Value) -> bool {
    if !can_lift(body) {
        return false;
    }
    let Some(context) = body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .map(|msgs| msgs.remove(1))
    else {
        return false;
    };
    let blocks = match context.get("content").cloned() {
        Some(Value::String(text)) => vec![serde_json::json!({"type": "text", "text": text})],
        Some(Value::Array(blocks)) => blocks,
        _ => Vec::new(),
    };
    if let Some(system) = body.get_mut("system").and_then(Value::as_array_mut) {
        system.extend(blocks);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn first_turn(context: Value) -> Value {
        json!({
            "system": [{"type": "text", "text": "You are an agent."}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder>rules</system-reminder>"},
                    {"type": "text", "text": "Do the task."}]},
                {"role": "system", "content": context}
            ]
        })
    }

    #[test]
    fn opening_context_moves_into_system_unchanged() {
        let ctx = "x".repeat(3000);
        let mut body = first_turn(
            json!([{"type": "text", "text": ctx, "cache_control": {"type": "ephemeral"}}]),
        );
        assert!(lift_opening_context(&mut body));
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 2);
        assert_eq!(system[1]["text"], ctx);
        assert_eq!(system[1]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn later_turns_lift_the_same_text() {
        let ctx = "y".repeat(3000);
        let mut turn2 = first_turn(json!(ctx.clone()));
        turn2["messages"].as_array_mut().unwrap().extend([
            json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}),
            json!({"role": "user", "content": "next"}),
        ]);
        assert!(lift_opening_context(&mut turn2));
        assert_eq!(turn2["system"][1]["text"], ctx);
        assert_eq!(turn2["messages"][0]["role"], "user");
        assert_eq!(turn2["messages"][1]["role"], "assistant");
    }

    #[test]
    fn other_layouts_are_left_alone() {
        assert!(!can_lift(&first_turn(json!("short context"))));
        let mut string_system = first_turn(json!("z".repeat(3000)));
        string_system["system"] = json!("You are an agent.");
        assert!(!can_lift(&string_system));
        let three = json!({"system": [], "messages": [
            {"role": "user", "content": "a"}, {"role": "user", "content": "b"},
            {"role": "system", "content": "z".repeat(3000)}]});
        assert!(!can_lift(&three));
    }
}

use compressors::ccr::CcrStore;
use compressors::pipeline::{self, Recovery};
use retoken_core::config::AppConfig;
use retoken_core::recorder::FlightRecord;
use retrieval::packer;
use serde_json::Value;
use tracing::info;

use crate::provider::WireFormat;

/// Applies all structural optimizations to the request payload before forwarding to the provider.
///
/// Optimization pipeline:
/// 1. Tool-output compression: lossless dedup always; lossy elision only when the model can
///    recover originals (client MCP tool, or proxy-side recovery for non-streaming Anthropic)
/// 2. Prefix cache optimization: Anthropic breakpoints, or OpenAI prefix canonicalization
///
/// Behaviour follows the request's wire format, not the provider: a generic upstream serving
/// the Anthropic Messages API gets Anthropic handling.
pub fn optimize_payload(
    json_body: &mut Value,
    original_size: usize,
    format: WireFormat,
    config: &AppConfig,
    record: &mut FlightRecord,
    ccr_store: &CcrStore,
    is_stream: bool,
) -> Vec<u8> {
    let is_anthropic = format == WireFormat::Anthropic;
    let is_subagent = is_anthropic && is_claude_code_subagent(json_body);

    // Phase 0: for Claude Code subagents, move the opening context into the system prompt so
    // siblings share it in the cache. Decided once per conversation (see `lift_pin`), so every
    // turn is laid out the same way. The main agent keeps its layout: its context carries a
    // per-session scratchpad path, and its reminders are reused across sessions where they are.
    if is_subagent && crate::lift_pin::should_lift(json_body, config.subagent_context_lift) {
        compressors::opening::lift_opening_context(json_body);
    }

    // A session started with `retoken hook install` already carries the persona in its
    // opening message; adding it to the system prompt as well would only cost tokens.
    let terse = (format != WireFormat::Gemini || config.gemini_terse_mode)
        && (config.terse_mode || (config.subagent_terse_mode && is_subagent))
        && !compressors::inject::opening_messages_contain(
            json_body,
            retoken_core::config::PERSONA_MARKER,
        );
    let persona = if terse { &config.persona_prompt } else { "" };

    // Phase 1: Provider-aware heuristic compression pipeline (only run if compression_enabled)
    let mut pipeline_stats = None;
    if format == WireFormat::Gemini {
        // Gemini has no proxy-side recovery: lossy elision needs the client's `retoken mcp`
        // tool. Its implicit prefix caching needs no breakpoints, so there is no phase 2; the
        // policy keeps history byte-stable, which is what that caching relies on.
        if config.compression_enabled {
            let tool = compressors::gemini::find_retrieve_tool(json_body);
            let stats = compressors::gemini::run_pipeline(
                json_body,
                ccr_store,
                persona,
                &config.elision_note,
                tool.as_deref(),
            );
            pipeline_stats = Some(stats);
        } else if terse {
            compressors::gemini::inject_persona(json_body, persona);
        }
    } else if config.compression_enabled {
        // A client-provided retrieval tool (`retoken mcp`) works for streaming requests too,
        // since the agent executes it. Proxy-side recovery needs a buffered Anthropic response.
        let recovery = match compressors::inject::find_client_retrieve_tool(json_body) {
            Some(tool) => Recovery::ClientTool(tool),
            None if is_anthropic && !is_stream && config.ccr_enabled => Recovery::Proxy,
            None => Recovery::None,
        };
        let stats = pipeline::run_pipeline_for_provider(
            json_body,
            ccr_store,
            persona,
            &config.elision_note,
            is_anthropic,
            &recovery,
        );
        if stats.bytes_saved > 0 {
            info!(
                "Compression pipeline saved {} bytes ({:.1}%)",
                stats.bytes_saved,
                stats.ratio() * 100.0
            );
        }
        pipeline_stats = Some(stats);
    } else if terse {
        compressors::inject::inject_output_persona_for_provider(json_body, persona, is_anthropic);
    }

    // Phase 2: Format-specific prefix cache optimization
    if config.prompt_caching_enabled {
        match format {
            WireFormat::Anthropic => {
                if config.shared_preamble_breakpoint {
                    packer::inject_shared_preamble_breakpoint(json_body);
                }
                packer::inject_cache_breakpoint(
                    json_body,
                    pipeline_stats.as_ref().is_some_and(|s| s.volatile_tail),
                );
            }
            WireFormat::OpenAI => {
                packer::optimize_openai_prefix(json_body);
            }
            WireFormat::Gemini => {}
        }
    }

    // Return the optimized bytes
    let optimized = serde_json::to_vec(json_body).unwrap_or_default();
    let optimized_size = optimized.len();

    if optimized_size > 0 && optimized_size < original_size {
        record.bytes_saved = original_size - optimized_size;
        let ratio = 1.0 - (optimized_size as f64 / original_size as f64);
        record.compression_ratio = Some(ratio);
        record.context_reduction = Some(ratio);
        if let Some(stats) = pipeline_stats {
            info!(
                "Optimized request: {} -> {} bytes ({:.1}% reduction) | pipeline: logs={} json={} dups={} ccr={}",
                original_size,
                optimized_size,
                ratio * 100.0,
                stats.log_blocks_compressed,
                stats.json_arrays_collapsed,
                stats.duplicates_removed,
                stats.ccr_entries_stored
            );
        } else {
            info!(
                "Optimized request: {} -> {} bytes ({:.1}% reduction)",
                original_size,
                optimized_size,
                ratio * 100.0
            );
        }
    }

    optimized
}

/// True for a request from a Claude Code subagent (Agent/Task tool, workflows). Claude Code
/// marks them with `cc_is_subagent=true` in the billing line at the top of the system prompt.
/// A subagent's reply is read by the main agent, not by a person, which makes terse replies
/// a safe saving there (see `subagent_terse_mode`).
pub fn is_claude_code_subagent(body: &Value) -> bool {
    match body.get("system") {
        Some(Value::Array(blocks)) => blocks.iter().take(3).any(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains("cc_is_subagent=true"))
        }),
        Some(Value::String(text)) => text.contains("cc_is_subagent=true"),
        _ => false,
    }
}

#[cfg(test)]
mod subagent_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subagent_requests_are_recognised() {
        let sub = json!({"system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.332.bae; cc_entrypoint=cli; cc_is_subagent=true; cc_prompt_id=1"},
            {"type": "text", "text": "You are an agent for Claude Code."}
        ]});
        let main = json!({"system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.332.bae; cc_entrypoint=cli; cc_prompt_id=1"},
            {"type": "text", "text": "You are Claude Code."}
        ]});
        assert!(is_claude_code_subagent(&sub));
        assert!(!is_claude_code_subagent(&main));
        assert!(!is_claude_code_subagent(&json!({"messages": []})));
    }
}

use retoken_core::config::AppConfig;
use std::time::Duration;

pub async fn run_stats() -> anyhow::Result<()> {
    println!("ReToken Telemetry & Configuration Overview");
    println!("===========================================");

    let config = AppConfig::load()?;
    println!("Static Configuration:");
    println!("  Loopback Port: {}", config.port);
    println!("  Cache Enabled: {}", config.cache_enabled);
    println!("  Cache TTL: {}s", config.cache_ttl_secs);
    println!("  Max Cache Entries: {}", config.max_cache_entries);
    println!(
        "  Max Cache Memory: {} MB",
        config.max_cache_bytes / (1024 * 1024)
    );
    println!("  Token Budget: {}", config.token_budget);
    println!("  Terse Mode: {}", config.terse_mode);
    println!(
        "  Compression Enabled: {} (lossless default)",
        config.compression_enabled
    );
    println!("  CCR Enabled: {}", config.ccr_enabled);
    println!("  Exact Block Reuse: {}", config.block_reuse_enabled);
    println!(
        "  Prompt Caching: {} (literal pass-through default)",
        config.prompt_caching_enabled
    );
    println!(
        "  Max Request Body Size: {} MB",
        config.max_request_body_bytes / (1024 * 1024)
    );
    println!("  Upstream Timeout: {}s", config.upstream_timeout_secs);
    println!(
        "  Private Upstreams Allowed: {}",
        config.allow_private_upstreams
    );
    if !config.allowed_upstream_hosts.is_empty() {
        println!(
            "  Allowed Upstream Hosts: {:?}",
            config.allowed_upstream_hosts
        );
    }
    println!();

    // Query live gateway daemon for runtime telemetry
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()?;
    let stats_url = format!("http://127.0.0.1:{}/_retoken/stats", config.port);

    match client.get(&stats_url).send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                let requests = json
                    .get("total_requests")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let errors = json
                    .get("total_errors")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let bytes = json
                    .get("total_bytes_transferred")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let bytes_saved = json
                    .get("total_bytes_saved")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let in_tokens = json
                    .get("total_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let out_tokens = json
                    .get("total_output_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let cached_tokens = json
                    .get("total_cached_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let reasoning_tokens = json
                    .get("total_reasoning_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let reused_blocks = json
                    .get("total_block_reuse_blocks")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let reused_bytes = json
                    .get("total_block_reuse_bytes_saved")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                let hits = json.get("total_hits").and_then(|v| v.as_u64()).unwrap_or(0);
                let misses = json
                    .get("total_misses")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let total_cache_lookups = hits + misses;
                let hit_ratio = if total_cache_lookups > 0 {
                    (hits as f64 / total_cache_lookups as f64) * 100.0
                } else {
                    0.0
                };
                let cached = json
                    .get("cached_entries")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let max_cached = json
                    .get("max_cache_entries")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(config.max_cache_entries as u64);
                let uptime = json
                    .get("uptime_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                println!(
                    "Live Gateway Telemetry Dashboard (http://127.0.0.1:{}):",
                    config.port
                );
                println!("  Status: ACTIVE");
                println!("  Daemon Uptime: {}s", uptime);
                println!("  Total Requests: {}", requests);
                println!("  Provider Errors: {}", errors);
                println!(
                    "  Data Transferred: {:.2} KB ({} bytes)",
                    bytes as f64 / 1024.0,
                    bytes
                );
                let saved_pct = if bytes > 0 {
                    bytes_saved as f64 / bytes as f64 * 100.0
                } else {
                    0.0
                };
                println!(
                    "  Request Bytes Saved: {:.2} KB ({:.1}% of original payloads)",
                    bytes_saved as f64 / 1024.0,
                    saved_pct
                );
                println!("  Token Accounting:");
                println!("    Input Tokens Processed: {}", in_tokens);
                println!("    Output Tokens Generated: {}", out_tokens);
                println!("    Cached Tokens Saved: {}", cached_tokens);
                if reasoning_tokens > 0 {
                    println!(
                        "    Reasoning / Thinking Tokens (o1/o3/Claude thinking): {}",
                        reasoning_tokens
                    );
                }
                println!("  Exact Block Reuse:");
                println!("    Duplicate Tool Blocks Folded: {}", reused_blocks);
                println!("    Provider Bytes Avoided: {}", reused_bytes);
                println!("  Response Cache:");
                println!("    Active Entries: {} / {}", cached, max_cached);
                println!("    Cache Hits: {}", hits);
                println!("    Cache Misses: {}", misses);
                println!("    Cache Hit Ratio: {:.1}%", hit_ratio);
            }
        }
        _ => {
            println!(
                "Live Gateway Telemetry: OFFLINE (gateway not currently running on port {})",
                config.port
            );
            println!(
                "  Start the gateway with `retoken run` or wrap your tool with `retoken wrap`."
            );
        }
    }

    println!();
    let exec = crate::savings::totals();
    println!("Command Output Trimmed by `retoken exec` (hooks, desktop app, Antigravity):");
    if exec.runs == 0 {
        println!("  No shortened runs yet. `retoken hook install` turns this on for Claude Code.");
    } else {
        println!("  Shortened Runs: {}", exec.runs);
        println!(
            "  Bytes Kept Out of Context: {:.2} KB of {:.2} KB (~{} tokens)",
            exec.saved_bytes() as f64 / 1024.0,
            exec.original_bytes as f64 / 1024.0,
            exec.saved_bytes() / 4
        );
    }

    println!();
    println!("Use `retoken doctor` to diagnose network and upstream service reachability.");
    Ok(())
}

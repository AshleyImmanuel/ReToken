use anyhow::Context;
use retoken_core::config::AppConfig;

/// Base-URL variables pointed at the proxy's `/v1` root for the wrapped command: SDKs for the
/// Anthropic and OpenAI wire formats.
const PROXY_BASE_URL_VARS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "LITELLM_BASE_URL",
    "GROQ_BASE_URL",
    "MISTRAL_API_BASE",
];

/// Gemini base-URL variable (read by the Gemini SDKs and the Antigravity CLI). Gemini clients
/// append `/v1beta/...` themselves, so it gets the proxy root without `/v1`.
const GEMINI_BASE_URL_VAR: &str = "GOOGLE_GEMINI_BASE_URL";

/// Gemini clients are redirected only when they use an API key. Google sign-in (Code Assist)
/// traffic is a different API that the proxy rejects, and Google's terms reportedly forbid
/// routing that sign-in through third-party tools.
fn redirect_gemini(gemini_api_key: Option<&str>) -> bool {
    gemini_api_key.is_some_and(|k| !k.trim().is_empty())
}

pub async fn run_wrap(inject: Vec<String>, command: Vec<String>) -> anyhow::Result<()> {
    if command.is_empty() {
        anyhow::bail!("wrap requires a command to execute (e.g. `retoken wrap claude`)");
    }

    let config = AppConfig::load()?;
    let proxy_addr = format!("127.0.0.1:{}", config.port);
    let proxy_url = format!("http://127.0.0.1:{}/v1", config.port);

    if std::net::TcpStream::connect(&proxy_addr).is_err() {
        tracing::info!(
            "Gateway not running on {}. Spawning background proxy...",
            proxy_addr
        );
        let current_exe =
            std::env::current_exe().context("Failed to determine current executable path")?;
        let mut daemon_cmd = std::process::Command::new(current_exe);
        daemon_cmd
            .arg("run")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            daemon_cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        #[allow(clippy::zombie_processes)]
        let _ = daemon_cmd.spawn().with_context(|| {
            format!("Failed to spawn background proxy daemon on {}", proxy_addr)
        })?;

        // Wait for proxy to bind and verify readiness
        let mut ready = false;
        for _ in 0..30 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if std::net::TcpStream::connect(&proxy_addr).is_ok() {
                ready = true;
                break;
            }
        }

        if !ready {
            anyhow::bail!(
                "Background proxy failed to start and bind on {} within 3 seconds. Check logs or start the gateway manually with `retoken run`.",
                proxy_addr
            );
        }
    }

    tracing::info!("Wrapping command: {:?}", command);
    let mut cmd = tokio::process::Command::new(&command[0]);

    // Codex ignores OPENAI_BASE_URL when signed in with a ChatGPT plan, so it gets a provider
    // override on its command line instead (global `-c` flags, valid before any subcommand).
    if is_codex(&command[0]) {
        cmd.args(codex_provider_args(config.port, codex_uses_chatgpt()));
    }
    cmd.args(&command[1..]);
    for var in PROXY_BASE_URL_VARS {
        cmd.env(var, &proxy_url);
    }
    // Keeps Claude Code's first-party features (prompt caching, tool search, long context)
    // when its base URL is local.
    cmd.env("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL", "1");
    if redirect_gemini(std::env::var("GEMINI_API_KEY").ok().as_deref()) {
        cmd.env(
            GEMINI_BASE_URL_VAR,
            format!("http://127.0.0.1:{}", config.port),
        );
    }

    // Inject custom user-provided variables
    for var in inject {
        tracing::info!("Injecting custom env var: {}={}", var, proxy_url);
        cmd.env(var, &proxy_url);
    }

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn wrapped command '{}'. Verify that the command is installed and available in your PATH.",
            command[0]
        )
    })?;

    let status = child
        .wait()
        .await
        .context("Failed while waiting on wrapped child process")?;
    std::process::exit(status.code().unwrap_or(1));
}

/// True when the wrapped program is the Codex CLI.
fn is_codex(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = name.to_ascii_lowercase();
    name == "codex" || name == "codex.exe" || name == "codex.cmd"
}

/// True when Codex is signed in with a ChatGPT plan (`auth_mode` in `~/.codex/auth.json`),
/// whose traffic goes to the ChatGPT backend rather than the OpenAI API.
fn codex_uses_chatgpt() -> bool {
    let home = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|h| std::path::PathBuf::from(h).join(".codex"))
        });
    home.and_then(|h| std::fs::read_to_string(h.join("auth.json")).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|auth| auth["auth_mode"].as_str() == Some("chatgpt"))
}

/// `-c` overrides that route Codex through the proxy with its own stored credentials:
/// `/chatgpt` for a ChatGPT plan, `/v1` for an API key.
fn codex_provider_args(port: u16, chatgpt: bool) -> Vec<String> {
    let path = if chatgpt { "chatgpt" } else { "v1" };
    vec![
        "-c".to_string(),
        "model_provider=retoken".to_string(),
        "-c".to_string(),
        format!(
            "model_providers.retoken={{name=\"ReToken\",base_url=\"http://127.0.0.1:{port}/{path}\",wire_api=\"responses\",requires_openai_auth=true}}"
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::{codex_provider_args, is_codex, redirect_gemini, PROXY_BASE_URL_VARS};

    #[test]
    fn codex_gets_a_provider_override() {
        assert!(is_codex("codex"));
        assert!(is_codex(r"C:\Tools\Codex\bin\codex.exe"));
        assert!(!is_codex("claude"));
        let args = codex_provider_args(8888, true);
        assert_eq!(args[1], "model_provider=retoken");
        assert!(args[3].contains("base_url=\"http://127.0.0.1:8888/chatgpt\""));
        assert!(codex_provider_args(9000, false)[3].contains("http://127.0.0.1:9000/v1"));
    }

    #[test]
    fn gemini_is_not_in_the_v1_variables() {
        // Gemini clients need the proxy root, not `/v1`, so they are handled separately.
        assert!(PROXY_BASE_URL_VARS.iter().all(|v| !v.contains("GEMINI")));
        assert!(PROXY_BASE_URL_VARS.contains(&"ANTHROPIC_BASE_URL"));
        assert!(PROXY_BASE_URL_VARS.contains(&"OPENAI_BASE_URL"));
    }

    #[test]
    fn gemini_is_redirected_only_with_an_api_key() {
        assert!(redirect_gemini(Some("AIza-test")));
        assert!(!redirect_gemini(Some("  ")));
        assert!(!redirect_gemini(None));
    }
}

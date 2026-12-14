use clap::{Parser, Subcommand};
use retoken_core::telemetry;

pub mod analyze;
mod antigravity;
pub mod cache_cmd;
pub mod daemon;
pub mod doctor;
pub mod exec;
pub mod hook;
pub mod init;
pub mod mcp;
pub mod savings;
pub mod stats;
pub mod update;
pub mod wrap;

#[derive(Parser, Debug, PartialEq)]
#[command(name = "retoken")]
#[command(version, about = "Local proxy that cuts coding-agent token costs", long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug, PartialEq)]
pub enum Commands {
    /// Start the ReToken gateway proxy (default)
    Run,
    /// Analyze a repository for intelligence
    Analyze {
        #[arg(short, long, default_value = ".")]
        path: String,
    },
    /// Add agent guidance to the current directory: a Claude Code project skill
    /// (.claude/skills/retoken/SKILL.md), plus an Antigravity rule with --antigravity
    Init {
        /// Also write .agents/rules/retoken.md, telling Antigravity agents to run noisy
        /// commands through `retoken exec`
        #[arg(long)]
        antigravity: bool,
        /// Also add the Codex project skill for noisy command output.
        #[arg(long)]
        codex: bool,
        /// Also add the Antigravity output-only hook (requires ReToken MCP).
        #[arg(long, conflicts_with = "antigravity")]
        antigravity_hook: bool,
    },
    /// Run a command and print its output with noise removed (errors and summaries kept).
    /// For agents whose traffic cannot go through the proxy, such as the Antigravity app
    Exec {
        /// The command to run (e.g. `retoken exec -- cargo test`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Wrap an agent or CLI tool, automatically routing its LLM traffic through ReToken
    Wrap {
        /// Optional extra environment variables to override with the proxy URL (e.g. OLLAMA_API_BASE)
        #[arg(short, long)]
        inject: Vec<String>,

        /// The command to wrap (e.g. `claude`, `aider`, `python script.py`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Run diagnostic checks on local gateway, providers, and environment
    Doctor,
    /// Display telemetry overview and runtime configuration
    Stats,
    /// Inspect, clear, or invalidate local cache
    Cache {
        #[command(subcommand)]
        command: Option<CacheCommands>,
    },
    /// Serve the `retoken_retrieve` tool over MCP (stdio) so agents can recover elided output
    Mcp,
    /// Claude Code hooks for sessions the proxy cannot reach, such as the Claude desktop app:
    /// noisy commands (tests, builds) run through `retoken exec`, and replies use terse mode.
    /// `install [--no-terse]`, `uninstall`
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Install the latest release over this binary and restart the running proxy onto it.
    /// The proxy also does this by itself once a day (RETOKEN_AUTO_UPDATE=install|notify|off)
    Update {
        /// Only report whether a newer release exists
        #[arg(long)]
        check: bool,
        /// Install this retoken binary instead of downloading a release (e.g. a local build)
        #[arg(long, value_name = "PATH")]
        from: Option<std::path::PathBuf>,
        /// Install without restarting the running proxy
        #[arg(long)]
        no_restart: bool,
        /// Reinstall even if already on the latest release
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    /// Add the hooks to ~/.claude/settings.json (all Claude Code sessions, desktop app included)
    Install {
        /// Leave out the SessionStart hook that starts every session in ReToken's terse mode
        #[arg(long)]
        no_terse: bool,
    },
    /// Remove the hooks from ~/.claude/settings.json
    Uninstall,
    /// Run as Claude Code's PreToolUse hook for Bash and PowerShell (reads the call on stdin)
    #[command(hide = true, alias = "claude-bash")]
    ClaudeTool,
    /// Filter the completed Antigravity tool result from stdin.
    #[command(hide = true)]
    AntigravityOutput,
    /// Run as Claude Code's SessionStart hook (prints the terse-mode persona with --terse)
    #[command(hide = true)]
    ClaudeSession {
        #[arg(long)]
        terse: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum CacheCommands {
    /// Show cache status, hit ratios, and active entries (default)
    Status,
    /// Clear all cached responses from memory and persistent store
    Clear,
    /// Invalidate a specific cached entry by its key or hash
    Invalidate {
        /// The cache key to invalidate
        key: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Run);

    // MCP speaks JSON-RPC on stdout, and exec's stdout is the command's output: log lines
    // there would corrupt both.
    if !matches!(
        command,
        Commands::Mcp
            | Commands::Exec { .. }
            | Commands::Hook {
                action: HookAction::ClaudeTool
                    | HookAction::ClaudeSession { .. }
                    | HookAction::AntigravityOutput
            }
    ) {
        telemetry::init_tracing();
    }

    match command {
        Commands::Run => {
            tracing::info!("ReToken Agent Flight Recorder starting...");
            let config = retoken_core::config::AppConfig::load()?;
            gateway::start(config).await?;
        }
        Commands::Analyze { path } => {
            analyze::run_analyze(path)?;
        }
        Commands::Init {
            antigravity,
            codex,
            antigravity_hook,
        } => {
            init::run_init(antigravity, codex, antigravity_hook)?;
        }
        Commands::Exec { command } => {
            let code = exec::run_exec(command)?;
            std::process::exit(code);
        }
        Commands::Wrap { inject, command } => {
            wrap::run_wrap(inject, command).await?;
        }
        Commands::Doctor => {
            doctor::run_doctor().await?;
        }
        Commands::Stats => {
            stats::run_stats().await?;
        }
        Commands::Cache { command } => {
            cache_cmd::run_cache(command).await?;
        }
        Commands::Mcp => {
            mcp::run_mcp()?;
        }
        Commands::Hook { action } => match action {
            HookAction::Install { no_terse } => hook::install(!no_terse)?,
            HookAction::Uninstall => hook::uninstall()?,
            HookAction::ClaudeTool => hook::run_claude_tool_hook()?,
            HookAction::AntigravityOutput => antigravity::run_output_hook()?,
            HookAction::ClaudeSession { terse } => hook::run_claude_session_hook(terse)?,
        },
        Commands::Update {
            check,
            from,
            no_restart,
            force,
        } => {
            update::run_update(update::UpdateOptions {
                check,
                from,
                no_restart,
                force,
            })
            .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_cache_subcommands_parsing() {
        let cli_default = Cli::try_parse_from(["retoken", "cache"]).unwrap();
        assert_eq!(cli_default.command, Some(Commands::Cache { command: None }));

        let cli_status = Cli::try_parse_from(["retoken", "cache", "status"]).unwrap();
        assert_eq!(
            cli_status.command,
            Some(Commands::Cache {
                command: Some(CacheCommands::Status)
            })
        );

        let cli_clear = Cli::try_parse_from(["retoken", "cache", "clear"]).unwrap();
        assert_eq!(
            cli_clear.command,
            Some(Commands::Cache {
                command: Some(CacheCommands::Clear)
            })
        );

        let cli_inv =
            Cli::try_parse_from(["retoken", "cache", "invalidate", "0123456789abcdef"]).unwrap();
        assert_eq!(
            cli_inv.command,
            Some(Commands::Cache {
                command: Some(CacheCommands::Invalidate {
                    key: "0123456789abcdef".to_string()
                })
            })
        );
    }

    #[test]
    fn test_cli_wrap_parsing() {
        let cli_wrap = Cli::try_parse_from(["retoken", "wrap", "claude", "--print"]).unwrap();
        match cli_wrap.command.unwrap() {
            Commands::Wrap { inject, command } => {
                assert!(inject.is_empty());
                assert_eq!(command, vec!["claude", "--print"]);
            }
            _ => panic!("Expected Wrap command"),
        }
    }
}

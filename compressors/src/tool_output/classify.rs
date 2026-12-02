//! Classifies tool calls by what their output is: content the agent asked to read, or
//! command output. Only command output is ever elided.

use serde_json::Value;

use super::calls::ToolCall;

/// True if the tool reads files or searches content: the agent asked for exactly this text,
/// so it must reach the model verbatim.
pub fn is_file_read(call: &ToolCall) -> bool {
    const READ_TOOLS: &[&str] = &[
        "read", "view", "open", "cat", "grep", "search", "glob", "fetch",
    ];
    let name = base_tool_name(&call.name);
    if READ_TOOLS.iter().any(|t| name.contains(t)) || name.contains("file") {
        return true;
    }
    command_text(&call.input).is_some_and(|cmd| is_read_command(&cmd))
}

/// True if the call prints a file's contents (as opposed to search results or git output).
/// Only these are outlined once stale.
pub fn is_file_content_read(call: &ToolCall) -> bool {
    const FILE_TOOLS: &[&str] = &["read", "view", "open", "cat"];
    const NOT_FILE_TOOLS: &[&str] = &["grep", "search", "glob", "fetch", "web", "dir", "list"];
    let name = base_tool_name(&call.name);
    if NOT_FILE_TOOLS.iter().any(|t| name.contains(t)) {
        return false;
    }
    if FILE_TOOLS.iter().any(|t| name.contains(t)) {
        return true;
    }
    command_text(&call.input).is_some_and(|cmd| prints_file(&cmd))
}

/// True if the read asks for a specific line range (`offset`/`limit`, `start_line`, `sed -n`):
/// the agent already knows what it needs, so the result is never outlined on arrival.
pub fn is_ranged_read(call: &ToolCall) -> bool {
    const RANGE_KEYS: &[&str] = &[
        "offset",
        "limit",
        "start_line",
        "end_line",
        "line_start",
        "line_end",
        "view_range",
    ];
    RANGE_KEYS.iter().any(|k| call.input.get(*k).is_some())
        || command_text(&call.input).is_some_and(|cmd| cmd.contains("sed -n"))
}

/// True if the command shows file contents (`cat`, `sed -n`, `Get-Content`...): every command
/// in it that prints is a read (see [`is_read_command`]) and at least one prints a file.
fn prints_file(cmd: &str) -> bool {
    const FILE_PRINTERS: &[&str] = &[
        "cat",
        "type",
        "head",
        "tail",
        "less",
        "more",
        "bat",
        "nl",
        "sed",
        "get-content",
        "gc",
    ];
    is_read_command(cmd)
        && output_programs(cmd)
            .iter()
            .any(|p| FILE_PRINTERS.contains(&p.as_str()))
}

/// Lowercase program name without directory or `.exe`.
fn program_name(word: &str) -> String {
    word.rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .trim_end_matches(".exe")
        .to_ascii_lowercase()
}

/// True if the tool runs shell commands, so its output is command/log output.
pub fn is_command(call: &ToolCall) -> bool {
    const SHELL_TOOLS: &[&str] = &[
        "bash",
        "shell",
        "terminal",
        "exec",
        "command",
        "powershell",
        "run",
    ];
    let name = base_tool_name(&call.name);
    SHELL_TOOLS.iter().any(|t| name.contains(t)) || command_text(&call.input).is_some()
}

/// Tool name with MCP-style prefixes removed (`mcp__server__read_file` -> `read_file`).
fn base_tool_name(name: &str) -> String {
    name.rsplit("__")
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

/// The shell command of a tool call, if any (`{"command": "..."}` or `{"command": [...]}`).
fn command_text(input: &Value) -> Option<String> {
    match input.get("command").or_else(|| input.get("cmd"))? {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

/// True if `cmd` is a single, plain, typically noisy command (a test run, build, install or
/// linter) that can safely be run as `retoken exec -- <cmd>` instead: one program with its
/// arguments, optionally `2>&1`, and nothing that a wrapper would change the meaning of (no
/// pipes, chains, other redirections, substitutions, variable assignments or `cd`).
pub fn is_wrappable_noisy_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    let without_merge = trimmed.replace("2>&1", " ");
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || without_merge
            .chars()
            .any(|c| matches!(c, '|' | ';' | '&' | '<' | '>' | '`' | '(' | ')' | '$'))
    {
        return false;
    }
    let sequence = parse_command(trimmed);
    let [pipeline] = sequence.as_slice() else {
        return false;
    };
    let [words] = pipeline.as_slice() else {
        return false;
    };
    let Some(first) = words.first() else {
        return false;
    };
    if is_assignment(first) {
        return false;
    }
    let program = program_name(first);
    let has = |needle: &str| words.iter().skip(1).any(|w| w == needle);
    match program.as_str() {
        "cargo" | "npm" | "npx" | "pnpm" | "yarn" | "bun" | "deno" | "pytest" | "tox" | "nox"
        | "go" | "mvn" | "mvnw" | "gradle" | "gradlew" | "make" | "cmake" | "ninja" | "msbuild"
        | "dotnet" | "tsc" | "eslint" | "jest" | "vitest" | "mocha" | "rspec" | "rake"
        | "composer" | "phpunit" | "pip" | "pip3" | "ruff" | "mypy" | "flake8" | "pylint"
        | "terraform" => true,
        "python" | "python3" | "py" => {
            has("pytest") || has("unittest") || has("pip") || has("mypy") || has("tox")
        }
        "uv" | "poetry" | "pipenv" | "hatch" => {
            has("pytest") || has("test") || has("install") || has("sync") || has("build")
        }
        _ => false,
    }
}

/// True if the command's output is content the agent asked to read: every command in it
/// that prints something shows file contents, search results or git output.
///
/// A chain mixing reads with other commands is command output: in
/// `sed -i 's/a/b/' x.py && python -m pytest -v` or `pytest; ls | grep -v cache`, the test
/// log is what fills the result. A pipeline is judged by the stage that shapes its output,
/// so `cargo test 2>&1 | tail -40` is a read (the agent chose those lines) and
/// `cat log.txt | python summarize.py` is not.
fn is_read_command(cmd: &str) -> bool {
    const READ_COMMANDS: &[&str] = &[
        "cat",
        "type",
        "head",
        "tail",
        "less",
        "more",
        "bat",
        "nl",
        "sed",
        "awk",
        "grep",
        "rg",
        "ag",
        "findstr",
        "get-content",
        "gc",
        "select-string",
        "sls",
        "jq",
        "diff",
        // git output (status, log, diff, show, blame) is structured information the agent
        // asked for, not build noise.
        "git",
    ];
    let programs = output_programs(cmd);
    !programs.is_empty() && programs.iter().all(|p| READ_COMMANDS.contains(&p.as_str()))
}

/// For each command of a sequence that prints something, the program that shapes what it
/// prints: the last stage of its pipeline, looking through pass-through filters
/// (`... | Select-Object -First 20` shows what came before it). Commands that print nothing
/// (`cd`, `sed -i`, `echo ---`) are left out.
fn output_programs(cmd: &str) -> Vec<String> {
    /// Stages that reorder or trim their input without changing what kind of text it is.
    const PASS_THROUGH: &[&str] = &[
        "select-object",
        "select",
        "sort",
        "sort-object",
        "uniq",
        "cut",
        "tr",
        "column",
        "wc",
        "measure-object",
        "out-string",
        "format-table",
        "ft",
        "format-list",
        "fl",
        "out-host",
    ];
    parse_command(cmd)
        .iter()
        .filter_map(|pipeline| {
            let stage = pipeline
                .iter()
                .rev()
                .find(|stage| {
                    stage_program(stage).is_some_and(|p| !PASS_THROUGH.contains(&p.as_str()))
                })
                .or_else(|| pipeline.first())?;
            let program = stage_program(stage)?;
            (!is_silent(&program, stage)).then_some(program)
        })
        .collect()
}

/// True if the stage prints nothing worth classifying: it changes directory, edits in place,
/// moves files, or echoes a separator.
fn is_silent(program: &str, words: &[String]) -> bool {
    const SILENT: &[&str] = &[
        "cd",
        "pushd",
        "popd",
        "set-location",
        "sl",
        "export",
        "set",
        "source",
        ".",
        "mkdir",
        "cp",
        "mv",
        "rm",
        "touch",
        "echo",
        "printf",
        "write-output",
        "write-host",
        "true",
        ":",
        "clear",
        "cls",
    ];
    SILENT.contains(&program)
        || (program == "sed"
            && words
                .iter()
                .any(|w| w.starts_with("-i") || w.starts_with("--in-place")))
}

/// The program a pipeline stage runs, skipping leading `NAME=value` assignments.
fn stage_program(words: &[String]) -> Option<String> {
    words
        .iter()
        .find(|w| !is_assignment(w))
        .map(|w| program_name(w))
}

/// True for a shell variable assignment word (`RUST_LOG=debug`).
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Splits a shell command into its sequenced commands (`;`, `&&`, `||`, newline, background
/// `&`), each a pipeline of stages, each a list of words. Quotes group words and hide
/// operators; redirections such as `2>&1` and `&>file` stay words; a PowerShell call
/// operator (`& "C:\Program Files\x.exe" ...`) is dropped.
fn parse_command(cmd: &str) -> Vec<Vec<Vec<String>>> {
    #[derive(Default)]
    struct Parser {
        sequence: Vec<Vec<Vec<String>>>,
        pipeline: Vec<Vec<String>>,
        stage: Vec<String>,
        word: String,
    }
    impl Parser {
        fn end_word(&mut self) {
            if !self.word.is_empty() {
                self.stage.push(std::mem::take(&mut self.word));
            }
        }
        fn end_stage(&mut self) {
            self.end_word();
            if !self.stage.is_empty() {
                self.pipeline.push(std::mem::take(&mut self.stage));
            }
        }
        fn end_command(&mut self) {
            self.end_stage();
            if !self.pipeline.is_empty() {
                self.sequence.push(std::mem::take(&mut self.pipeline));
            }
        }
    }

    let mut p = Parser::default();
    let mut quote: Option<char> = None;
    let mut prev = '\0';
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                p.word.push(c);
            }
            prev = c;
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            ';' | '\n' => p.end_command(),
            '|' if chars.peek() == Some(&'|') => {
                chars.next();
                p.end_command();
            }
            '|' => {
                if chars.peek() == Some(&'&') {
                    chars.next(); // `|&`: pipe stdout and stderr
                }
                p.end_stage();
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                p.end_command();
            }
            '&' if prev == '>' || prev == '<' || chars.peek() == Some(&'>') => p.word.push(c),
            '&' if p.stage.is_empty() && p.word.is_empty() => {} // PowerShell call operator
            '&' => p.end_command(),
            c if c.is_whitespace() => p.end_word(),
            c => p.word.push(c),
        }
        prev = c;
    }
    p.end_command();
    p.sequence
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            name: name.into(),
            input,
        }
    }

    #[test]
    fn read_commands_are_detected_across_pipelines() {
        assert!(is_read_command("cat src/main.rs"));
        assert!(is_read_command("cd /repo && sed -n 1,80p src/lib.rs"));
        assert!(is_read_command("grep -rn foo . | head -20"));
        assert!(is_read_command("Get-Content file.txt"));
        assert!(is_read_command("git --no-pager diff HEAD~1"));
        assert!(!is_read_command("cargo build --release"));
        assert!(!is_read_command("npm test"));
        assert!(is_read_command("git status"));
        assert!(is_read_command("git log --stat -30"));
        assert!(!is_read_command("cargo test --workspace"));
    }

    #[test]
    fn only_plain_noisy_commands_are_wrapped() {
        for yes in [
            "cargo test",
            "cargo test --workspace 2>&1",
            "npm run build",
            "python -m pytest -q",
            "python -m unittest discover -v",
            "uv run pytest",
            "go test ./...",
            "dotnet build",
        ] {
            assert!(is_wrappable_noisy_command(yes), "should wrap: {yes}");
        }
        for no in [
            "cd repo && cargo test",
            "cargo test | tail -20",
            "cargo test > out.txt",
            "RUST_LOG=debug cargo test",
            "npm test; echo done",
            "cargo test &",
            "python script.py",
            "git status",
            "cat Cargo.toml",
            "echo $(cargo test)",
            "",
        ] {
            assert!(!is_wrappable_noisy_command(no), "should not wrap: {no}");
        }
    }

    #[test]
    fn chains_mixing_reads_and_commands_are_command_output() {
        // The agent's usual edit-then-test step: the test log fills the result.
        assert!(!is_read_command(
            "sed -i 's/qty > min_qty/qty >= min_qty/' shopcore/pricing.py && python -m unittest discover -v 2>&1"
        ));
        assert!(!is_read_command(
            "python -m unittest discover -v 2>&1; ls -R . | grep -v pycache"
        ));
        assert!(!is_read_command("cd /repo && npm test"));
        assert!(!is_read_command("RUST_LOG=debug cargo test 2>&1"));
        assert!(!is_read_command("cat log.txt | python summarize.py"));
        assert!(!is_read_command(
            r#"& "C:\Program Files\Python\python.exe" -m pytest -q"#
        ));
        // Operators inside quotes are not operators.
        assert!(!is_read_command(
            r#"python -c "print('a; cat b | grep c')""#
        ));
        assert!(!is_read_command("cd /repo"));
    }

    #[test]
    fn reads_stay_reads_when_chained_or_filtered() {
        assert!(is_read_command("cat a.py && cat b.py"));
        assert!(is_read_command("cat a.py; echo ---; cat b.py"));
        assert!(is_read_command("sed -i 's/a/b/' x.py && cat x.py"));
        assert!(is_read_command("python x.py 2>&1 | tail -50"));
        assert!(is_read_command("npm test |& tail -20"));
        assert!(is_read_command("cargo test 2>&1 | grep FAILED"));
        assert!(is_read_command(
            "Get-Content f.txt | Select-Object -First 50"
        ));
        assert!(is_read_command("git diff | head -100"));
        assert!(is_read_command("LC_ALL=C grep -rn foo src"));
    }

    #[test]
    fn sed_in_place_is_not_a_file_read() {
        let edit_then_test = call(
            "Bash",
            json!({"command": "sed -i 's/a/b/' x.py && python -m unittest -v"}),
        );
        assert!(!is_file_read(&edit_then_test));
        assert!(!is_file_content_read(&edit_then_test));
        assert!(is_command(&edit_then_test));
        assert!(is_file_content_read(&call(
            "Bash",
            json!({"command": "cd repo && sed -n 1,80p a.rs"})
        )));
    }

    #[test]
    fn tool_name_classification() {
        assert!(is_file_read(&call("Read", json!({"file_path": "a.rs"}))));
        assert!(is_file_read(&call("mcp__fs__read_text_file", json!({}))));
        assert!(is_file_read(&call("Bash", json!({"command": "cat a.rs"}))));
        assert!(!is_file_read(&call(
            "Bash",
            json!({"command": "cargo test"})
        )));
        assert!(is_command(&call("Bash", json!({"command": "cargo test"}))));
        assert!(is_command(&call(
            "shell",
            json!({"command": ["bash", "-lc", "make"]})
        )));
        assert!(!is_command(&call("WebSearch", json!({"query": "x"}))));
        assert!(is_file_content_read(&call(
            "Read",
            json!({"file_path": "a.rs"})
        )));
        assert!(is_file_content_read(&call(
            "Bash",
            json!({"command": "sed -n 1,80p a.rs"})
        )));
        assert!(!is_file_content_read(&call(
            "Grep",
            json!({"pattern": "fn"})
        )));
        assert!(!is_file_content_read(&call(
            "Bash",
            json!({"command": "rg fn src"})
        )));
        assert!(!is_file_content_read(&call(
            "Bash",
            json!({"command": "git show HEAD"})
        )));
    }
}

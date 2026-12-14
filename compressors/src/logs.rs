use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use tracing::debug;

/// Compiled regex matching lines worth keeping: errors, failures, warnings,
/// stack-trace frames, file locations. Ported from legacy proxy `importantLineRe`
/// and extended with Rust-specific patterns (.rs:line, thread 'main' panicked).
static IMPORTANT_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(\b(ERROR|FATAL|PANIC|EXCEPTION|TRACEBACK|FAIL|FAILED|FAILURE|WARN|WARNING)\b|\btest result\b|\b\d+ (passed|failed|tests?)\b|^\s+at\s|^\s+File\s"|\.go:\d+|\.rs:\d+|\.py:\d+|\.js:\d+|\.ts:\d+|^\s+---\>|caused by|thread\s+'[^']+'\s+panicked|\bassert|^E\s|^\s*(left|right|expected|received|actual)\s*:)"#
    ).expect("IMPORTANT_LINE_RE must compile")
});

/// Lines that start a failure report. The lines right after them usually explain the failure
/// in formats no keyword list can anticipate, so they are kept as context.
static FAILURE_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(FAILED|FAIL\b|panicked|Traceback|Exception|Error:|^error(\[|:)|^\s*E\s{2,}|^\s*●)"#,
    )
    .expect("FAILURE_LINE_RE must compile")
});

/// Lines kept after each failure line (see [`FAILURE_LINE_RE`]).
const FAILURE_CONTEXT_AFTER: usize = 4;
/// The line right before each failure line is always kept.
const FAILURE_CONTEXT_BEFORE: usize = 1;
/// How far above a failure line to look for the warning that caused it. Within this window,
/// every line that is not routine (see [`ROUTINE_SHAPE_COUNT`]) is kept, so an untagged
/// "pool exhausted, falling back to sync mode" a few lines above a traceback survives.
const CAUSE_WINDOW: usize = 12;
/// A line whose shape (see [`line_shape`]) occurs at least this many times in the log is
/// routine output: progress lines, passing tests, request logs.
const ROUTINE_SHAPE_COUNT: usize = 3;
/// A one-off line only stands out against a repetitive background. Below this share of
/// routine lines the output is prose or source code, where every line is unique and words
/// like "invalid" or "cannot" are ordinary, so the cause window and trouble phrases stay off.
const MIN_ROUTINE_SHARE: f64 = 0.5;

/// Untagged phrases that usually mean something went wrong, even without ERROR or WARN.
static TROUBLE_PHRASE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(deprecated|falling back|fallback to|retrying|timed out|could not|couldn't|cannot|can't|unable to|refused|denied|not found|no such file|missing|invalid|unexpected|out of memory|exhausted|aborted|killed)\b",
    )
    .expect("TROUBLE_PHRASE_RE must compile")
});

// Only apply the destructive line-based path to recognizable diagnostic output.
static LOG_RECORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}|level=(?:trace|debug|info|warn|warning|error|fatal)\b|\[(?:trace|debug|info|warn|warning|error|fatal)\]|(?:INFO|DEBUG|WARN|WARNING|ERROR|FATAL)[: ]|(?:Compiling|Checking|Downloading|Fetching)\s+\S|(?:test\s+\S+.*\.\.\.\s+(?:ok|FAILED|ignored)|\S+::\S+\s+(?:PASSED|FAILED|SKIPPED|ERROR))\b)")
        .expect("LOG_RECORD must compile")
});

pub(crate) fn is_recognized_log(text: &str) -> bool {
    text.lines()
        .filter(|line| LOG_RECORD.is_match(line))
        .take(3)
        .count()
        >= 3
}

// These formats explicitly report success rather than guessing it from line shape.
static ROUTINE_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:(?:\S+::\S+\s+PASSED)(?:\s+\[\s*\d+%\])?\s*$|test\s+\S+\s+\.\.\.\s+ok\s*$|\S+(?:\s+\S+)*\s+status=(?:ok|success)\b|\d{4}-\d{2}-\d{2}[T ]\S+\s+INFO\s+build target\s+\S+\s+compiled successfully(?:\s+in\s+\S+)?\s*$)")
        .expect("ROUTINE_SUCCESS_RE must compile")
});

static ATTEMPT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*attempt\s+[0-9]+:\s*").expect("ATTEMPT_PREFIX_RE must compile")
});

/// True for a rule line that separates report sections (`======`, `------`, `______`).
fn is_separator(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 8
        && t.chars()
            .all(|c| matches!(c, '=' | '-' | '_' | '*' | '~' | '#'))
}

/// The shape of a line: each run of word characters (letters, digits, `_ . : / \ -`)
/// becomes `w`, punctuation and spacing stay. Lines printed by the same statement share a
/// shape, so `test_a (t.T.test_a) ... ok` and `test_b (t.T.test_b) ... ok` both read
/// `w (w) w w`, while a one-off message has a shape of its own.
fn line_shape(line: &str) -> String {
    let mut shape = String::with_capacity(16);
    let mut in_word = false;
    for c in line.trim().chars() {
        if c.is_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '\\' | '-') {
            if !in_word {
                shape.push('w');
                in_word = true;
            }
        } else {
            in_word = false;
            if !c.is_whitespace() {
                shape.push(c);
            } else if !shape.ends_with(' ') {
                shape.push(' ');
            }
        }
    }
    shape
}

/// Pre-filter literal set for fast rejection. If the lowercased line contains
/// none of these, it cannot match the full regex -- skip the expensive match.
/// This is the same optimisation applied in `importantLogLine()`.
const FAST_LITERALS: &[&str] = &[
    "error",
    "fatal",
    "panic",
    "exception",
    "traceback",
    "fail",
    "warn",
    ".go:",
    ".rs:",
    ".py:",
    ".js:",
    ".ts:",
    "caused by",
    "thread",
    "test result",
    "passed",
    "failed",
    "test",
    "assert",
    "left",
    "right",
    "expected",
    "received",
    "actual",
];

/// Returns true when `line` carries signal: errors, stack frames, warnings.
fn is_important_line(line: &str) -> bool {
    if line.is_empty() {
        return false;
    }
    // Whitespace-leading lines (potential stack frames) and pytest `E ` detail lines go
    // straight to the regex
    if line.starts_with(' ') || line.starts_with('\t') || line.starts_with("E ") {
        return IMPORTANT_LINE_RE.is_match(line);
    }
    // Fast literal pre-filter
    let lower = line.to_ascii_lowercase();
    let might_match = FAST_LITERALS.iter().any(|lit| lower.contains(lit));
    if !might_match {
        return false;
    }
    IMPORTANT_LINE_RE.is_match(line)
}

/// Marker previously emitted by ReToken, kept on re-compression for idempotency.
static LOG_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"lines elided \(retoken\)|^\[… \d+ lines …\]$").expect("LOG_MARKER_RE must compile")
});

/// Compresses log/command output using advanced heuristics:
///
/// 1. Keep the first `keep_head` and last `keep_tail` lines for context.
/// 2. Keep any line matching the critical-signal regex (errors, stack traces,
///    warnings, file locations).
/// 3. Keep any line that is an existing elision marker (idempotency).
/// 4. Collapse consecutive unmatched lines into `... [N] lines elided (retoken) ...`.
///
/// This is a **strict superset** of the legacy `logCompressor` -- it additionally
/// detects Rust panics, .rs/.py/.js/.ts file locations, and handles mixed
/// important/unimportant runs more efficiently.
pub fn compress_logs_heuristic(log: &str, keep_head: usize, keep_tail: usize) -> String {
    compress_logs_with_markers(log, keep_head, keep_tail, false)
}

/// The local wrapper includes a separate recovery marker, so gaps only need exact line counts.
pub(crate) fn compress_cli_logs(log: &str) -> String {
    compress_logs_with_markers(log, 8, 15, true)
}

fn compress_logs_with_markers(
    log: &str,
    keep_head: usize,
    keep_tail: usize,
    compact: bool,
) -> String {
    let marker = |count| {
        if compact {
            format!("[… {count} lines …]")
        } else {
            format!("... [{count}] lines elided (retoken) ...")
        }
    };
    let lines: Vec<&str> = log.lines().collect();
    let n = lines.len();

    if n <= keep_head + keep_tail + 2 {
        // Too short to compress -- return as-is
        return log.to_string();
    }

    // Mark which lines to keep
    let mut keep = vec![false; n];

    // Preserve the context at both ends, but avoid filling the anchors with
    // dozens of explicit success rows. Keep one example at each end.
    let routine_success: Vec<bool> = lines
        .iter()
        .map(|line| {
            ROUTINE_SUCCESS_RE.is_match(line)
                && !is_important_line(line)
                && !TROUBLE_PHRASE_RE.is_match(line)
        })
        .collect();
    let mut first_example = false;
    for i in 0..keep_head.min(n) {
        keep[i] = !routine_success[i] || !first_example;
        first_example |= routine_success[i];
    }
    let mut last_example = false;
    for i in (n.saturating_sub(keep_tail)..n).rev() {
        keep[i] |= !routine_success[i] || !last_example;
        last_example |= routine_success[i];
    }
    // Routine lines: shapes the log repeats.
    let failures: Vec<usize> = (0..n)
        .filter(|&i| FAILURE_LINE_RE.is_match(lines[i]))
        .collect();
    let shapes: Vec<String> = lines.iter().map(|l| line_shape(l)).collect();
    let mut shape_counts: HashMap<&str, usize> = HashMap::new();
    for s in &shapes {
        *shape_counts.entry(s.as_str()).or_default() += 1;
    }
    let is_routine = |i: usize| {
        lines[i].trim().is_empty() || shape_counts[shapes[i].as_str()] >= ROUTINE_SHAPE_COUNT
    };
    let nonblank = lines.iter().filter(|l| !l.trim().is_empty()).count().max(1);
    let routine = (0..n)
        .filter(|&i| !lines[i].trim().is_empty() && is_routine(i))
        .count();
    let repetitive = routine as f64 / nonblank as f64 >= MIN_ROUTINE_SHARE;

    // Signal lines, plus context around each failure line
    let mut trouble_messages_seen: HashSet<&str> = HashSet::new();
    let recognized = repetitive && is_recognized_log(log);
    for (i, line) in lines.iter().enumerate() {
        if is_important_line(line) || LOG_MARKER_RE.is_match(line) {
            keep[i] = true;
        } else if repetitive && TROUBLE_PHRASE_RE.is_match(line) {
            // Deduplicate only identical diagnostics, ignoring a leading retry counter.
            // Matching a shape is insufficient: two timeouts can name different services.
            let msg = ATTEMPT_PREFIX_RE
                .find(line)
                .map_or(line.trim(), |m| &line[m.end()..]);
            let diagnostic_key = if recognized { msg } else { shapes[i].as_str() };
            let first_of_message = trouble_messages_seen.insert(diagnostic_key);
            keep[i] |= first_of_message || !is_routine(i);
        }
    }
    for &i in &failures {
        let from = i.saturating_sub(FAILURE_CONTEXT_BEFORE);
        let to = (i + FAILURE_CONTEXT_AFTER).min(n - 1);
        for j in from..=to {
            keep[j] |= j == i || !routine_success[j];
        }
        if !repetitive {
            continue;
        }
        // The cause is often a few lines up and says neither ERROR nor WARN: keep whatever
        // in that window is not routine output.
        // The look-back stops at a separator (`=====`, `-----`) or an earlier failure line:
        // what lies beyond belongs to another failure report, already kept on its own.
        for j in (i.saturating_sub(CAUSE_WINDOW)..i).rev() {
            if is_separator(lines[j]) || FAILURE_LINE_RE.is_match(lines[j]) {
                break;
            }
            if !is_routine(j) {
                keep[j] = true;
            }
        }
    }

    // Build output, collapsing runs of dropped lines
    let mut output = Vec::with_capacity(n);
    let mut elided_run = 0usize;

    for (i, line) in lines.iter().enumerate() {
        if keep[i] {
            if elided_run > 0 {
                output.push(marker(elided_run));
                elided_run = 0;
            }
            output.push(line.to_string());
        } else {
            elided_run += 1;
        }
    }
    if elided_run > 0 {
        output.push(marker(elided_run));
    }

    let result = output.join("\n");
    let saved = log.len().saturating_sub(result.len());
    if saved > 0 {
        debug!(
            "Log compressor: {} -> {} bytes ({:.1}% reduction, {} lines elided)",
            log.len(),
            result.len(),
            (saved as f64 / log.len() as f64) * 100.0,
            n - keep.iter().filter(|&&k| k).count()
        );
    }
    result
}

/// Default log compression: preserve diagnostic signal and context from the first 8 and
/// last 15 lines, sampling repetitive explicit successes rather than repeating them.
pub fn compress_logs(log: &str) -> String {
    compress_logs_heuristic(log, 8, 15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_errors_and_head_tail() {
        let log = (0..60)
            .map(|i| {
                if i == 30 {
                    "ERROR: something broke".to_string()
                } else {
                    format!("info: compiling step {}", i)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let compressed = compress_logs(&log);
        assert!(compressed.contains("ERROR: something broke"));
        assert!(compressed.contains("step 0")); // head
        assert!(compressed.contains("step 1")); // head
        assert!(compressed.contains("step 59")); // tail
        assert!(compressed.contains("step 58")); // tail
        assert!(!compressed.contains(
            "step 20
"
        )); // middle elided
        assert!(compressed.contains("lines elided (retoken)"));
    }

    #[test]
    fn keeps_failure_details_rust_pytest_jest() {
        let mut log = String::new();
        for i in 0..40 {
            log.push_str(&format!("test tests::case_{i} ... ok\n"));
        }
        log.push_str("thread 'tests::parses_header' panicked at src/lib.rs:42:9:\n");
        log.push_str("assertion `left == right` failed\n  left: \"Content-Type\"\n right: \"content-type\"\n");
        for i in 0..30 {
            log.push_str(&format!("   filler line {i}\n"));
        }
        log.push_str(">       assert parse('a') == 2\nE       assert 1 == 2\nE        +  where 1 = parse('a')\n");
        for i in 0..30 {
            log.push_str(&format!("   more filler {i}\n"));
        }
        log.push_str("  ● sum › adds\n    expect(received).toBe(expected)\n    Expected: 3\n    Received: 4\n");
        for i in 0..30 {
            log.push_str(&format!("   tail filler {i}\n"));
        }
        log.push_str("test result: FAILED. 80 passed; 1 failed\n");

        let out = compress_logs(&log);
        for needle in [
            "panicked at src/lib.rs:42:9",
            "left: \"Content-Type\"",
            "right: \"content-type\"",
            "E       assert 1 == 2",
            "where 1 = parse('a')",
            "sum › adds",
            "Expected: 3",
            "Received: 4",
            "test result: FAILED",
        ] {
            assert!(out.contains(needle), "dropped: {needle}");
        }
        assert!(!out.contains("filler line 15\n"), "noise still elided");
        assert!(out.len() < log.len() / 2);
    }

    #[test]
    fn passing_runs_get_no_failure_context() {
        // "0 failed" in a passing summary must not pull in surrounding lines.
        let mut log: String = (0..60).map(|i| format!("test t{i} ... ok\n")).collect();
        log.push_str("test result: ok. 60 passed; 0 failed\n");
        log.push_str(
            &(0..60)
                .map(|i| format!("test u{i} ... ok\n"))
                .collect::<String>(),
        );
        let out = compress_logs(&log);
        assert!(!out.contains("test t58 ... ok"));
        assert!(!out.contains("test u1 ... ok"));
    }

    #[test]
    fn keeps_untagged_cause_above_a_failure() {
        // The cause says neither ERROR nor WARN and sits several lines above the traceback.
        let mut log: String = (0..80)
            .map(|i| format!("INFO 12:00:{i:02} handled request req-{i} in 3ms\n"))
            .collect();
        log.push_str("pool at 64/64 connections, switching to sync mode\n");
        for i in 0..5 {
            log.push_str(&format!(
                "INFO 12:01:{i:02} handled request req-x{i} in 9ms\n"
            ));
        }
        log.push_str("Traceback (most recent call last):\n");
        log.push_str("  File \"app/db.py\", line 88, in query\n");
        log.push_str("RuntimeError: deadlock detected\n");
        log.push_str(
            &(0..40)
                .map(|i| format!("INFO 12:02:{i:02} handled request req-y{i} in 2ms\n"))
                .collect::<String>(),
        );

        let out = compress_logs(&log);
        assert!(
            out.contains("switching to sync mode"),
            "cause dropped:\n{out}"
        );
        assert!(out.contains("RuntimeError: deadlock detected"));
        // Routine request lines in the window are still elided.
        assert!(!out.contains("req-x1 "), "routine line kept:\n{out}");
        assert!(!out.contains("req-40 "));
        assert!(out.len() < log.len() / 3);
    }

    #[test]
    fn keeps_untagged_trouble_phrases_anywhere() {
        let mut log: String = (0..60).map(|i| format!("step {i} done\n")).collect();
        log.push_str("config.toml not found, falling back to defaults\n");
        log.push_str("cache key is deprecated; use cache_dir\n");
        log.push_str(
            &(60..120)
                .map(|i| format!("step {i} done\n"))
                .collect::<String>(),
        );

        let out = compress_logs(&log);
        assert!(out.contains("falling back to defaults"));
        assert!(out.contains("is deprecated"));
        assert!(!out.contains("step 30 done"));
    }

    #[test]
    fn keeps_distinct_trouble_even_with_identical_shape() {
        let mut log: String = (0..80).map(|i| format!("INFO stage {i} ready\n")).collect();
        for service in ["billing", "search", "export"] {
            log.push_str(&format!("attempt 1: connection to {service} timed out\n"));
        }
        log.push_str(
            &(80..160)
                .map(|i| format!("INFO stage {i} ready\n"))
                .collect::<String>(),
        );
        let out = compress_logs(&log);
        for service in ["billing", "search", "export"] {
            assert!(out.contains(&format!("connection to {service} timed out")));
        }
    }

    #[test]
    fn noisy_passing_tests_keep_failure_and_summary_without_repeated_anchors() {
        let mut log: String = (0..100)
            .map(|i| format!("tests/test_invoice.py::test_invoice_{i:03} PASSED\n"))
            .collect();
        let error = "E   AssertionError: expected subtotal 1842 but got 1802";
        log.push_str(&format!("{error}\n  File \"app/invoice.py\", line 17\n"));
        log.push_str(
            &(100..220)
                .map(|i| format!("tests/test_invoice.py::test_invoice_{i:03} PASSED\n"))
                .collect::<String>(),
        );
        log.push_str(
            "FAILED tests/test_invoice.py::test_discount_rounding\n1 failed, 220 passed in 3.52s\n",
        );
        let out = compress_logs(&log);
        assert!(out.contains(error));
        assert!(out.contains("app/invoice.py"));
        assert!(out.contains("test_discount_rounding"));
        assert!(out.contains("1 failed, 220 passed"));
        assert!(!out.contains("test_invoice_001 PASSED"));
        assert!(out.len() < 700, "{out}");
    }

    #[test]
    fn repeated_trouble_lines_cost_one_line() {
        let mut log: String = (0..20).map(|i| format!("step {i} done\n")).collect();
        for i in 0..200 {
            log.push_str(&format!(
                "attempt {i}: connection refused, retrying in 1s\n"
            ));
        }
        log.push_str("connected\n");
        log.push_str(
            &(20..40)
                .map(|i| format!("step {i} done\n"))
                .collect::<String>(),
        );

        let out = compress_logs(&log);
        assert!(out.contains("attempt 0: connection refused"));
        assert!(!out.contains("attempt 100: connection refused"));
        assert!(out.len() < log.len() / 5);
    }

    #[test]
    fn source_code_gets_no_cause_window() {
        // Printed source: every line unique, "Error" and "invalid" are ordinary words.
        let code: String = (0..60)
            .map(|i| match i % 6 {
                0 => format!("def validate_field_{i}(value):"),
                1 => format!("    \"\"\"Reject invalid field {i}.\"\"\""),
                2 => format!("    if value is None or len(value) > {i}:"),
                3 => format!("        raise OrderError(\"field_{i} cannot be empty\")"),
                4 => format!("    return value.strip()[:{i}]"),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let old_style = compress_logs_heuristic(&code, 8, 15);
        assert!(!old_style.contains("Reject invalid field 31"));
        assert!(!old_style.contains("return value.strip()[:28]"));
    }

    #[test]
    fn line_shapes_group_repeated_output() {
        assert_eq!(
            line_shape("test_a (tests.T.test_a) ... ok"),
            line_shape("test_validate_zip (tests.test_orders.T.test_validate_zip) ... ok")
        );
        assert_ne!(
            line_shape("INFO handled request req-1 in 3ms"),
            line_shape("pool at 64/64 connections, switching to sync mode")
        );
    }

    #[test]
    fn short_logs_pass_through() {
        let log = "line 1\nline 2\nline 3\nline 4\nline 5";
        let compressed = compress_logs(log);
        assert_eq!(compressed, log);
    }

    #[test]
    fn idempotent() {
        let log = (0..30)
            .map(|i| format!("info: step {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let first = compress_logs(&log);
        let second = compress_logs(&first);
        assert_eq!(first, second);
    }
}

//! The `grep` tool: ripgrep-backed, with the feature set Pi's grep has.
//!
//! The search itself runs the local `rg` — `THEGAN_RG` first, then `PATH`, then
//! a few well-known locations including the copy Pi ships. That is Pi's own
//! arrangement, and it is what makes the interesting features possible:
//! `.gitignore` awareness, hidden files, regex, `--glob`, context lines.
//!
//! ripgrep is not bundled with Thegan and is not required. Without it the tool
//! still answers, through the built-in scanner that shipped before this — and
//! says so in the result, naming exactly what it could not do, instead of
//! quietly ignoring `glob` or `context`.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use super::arg;

/// Characters kept from one match line (`GREP_MAX_LINE_LENGTH` in Pi).
const MAX_LINE_CHARS: usize = 500;
/// Bytes of output kept (`DEFAULT_MAX_BYTES` in Pi).
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
/// Matches returned when the call names no `limit` (`DEFAULT_LIMIT` in Pi).
const DEFAULT_LIMIT: usize = 100;
/// Cap on how far the built-in scanner descends.
const MAX_DEPTH: usize = 32;
/// Largest file the built-in scanner reads.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub fn run(args: &Value) -> String {
    let Some(pattern) = arg(args, "pattern") else {
        return "error: missing 'pattern'".into();
    };
    if pattern.is_empty() {
        return "error: 'pattern' must not be empty".into();
    }
    match resolve_rg() {
        Some(rg) => match via_ripgrep(&rg, args, pattern) {
            Ok(text) => text,
            Err(e) => format!("error: {e}"),
        },
        None => builtin(args, pattern),
    }
}

/// The ripgrep to use: `THEGAN_RG`, then `rg` on `PATH`, then the places a
/// copy is likely to sit — the download Pi keeps, the usual system prefixes.
pub fn resolve_rg() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("THEGAN_RG") {
        let value = value.trim();
        if !value.is_empty() {
            let path = PathBuf::from(value);
            if is_executable(&path) {
                return Some(path);
            }
            crate::debug!("grep: THEGAN_RG={value} is not executable, ignoring it");
        }
    }
    if let Some(path) = which("rg") {
        return Some(path);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join(".pi/agent/bin/rg"));
        candidates.push(home.join(".cargo/bin/rg"));
        candidates.push(home.join(".local/bin/rg"));
    }
    for dir in ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin", "/snap/bin"] {
        candidates.push(PathBuf::from(dir).join("rg"));
    }
    candidates.into_iter().find(|p| is_executable(p))
}

/// One line for `--check`, so a deploy can see which backend grep will use.
pub fn backend() -> String {
    match resolve_rg() {
        Some(path) => format!("ripgrep ({})", path.display()),
        None => "built-in scanner (no ripgrep found; set THEGAN_RG to point at one)".to_string(),
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `rg` from `PATH` without pulling in a dependency for it.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// One search through ripgrep, using the same arguments Pi passes: JSON out so
/// context lines and line numbers arrive structured, hidden files included,
/// `.gitignore` respected, and no ambient ripgrep configuration leaking in.
fn via_ripgrep(rg: &Path, args: &Value, pattern: &str) -> Result<String, String> {
    let search = arg(args, "path").unwrap_or(".");
    let search_path = PathBuf::from(search);
    let is_dir = std::fs::metadata(&search_path)
        .map_err(|e| format!("{}: {e}", search_path.display()))?
        .is_dir();

    let ignore_case = arg_bool(args, "ignoreCase");
    let literal = arg_bool(args, "literal");
    let context = arg_number(args, "context").unwrap_or(0).max(0);
    let limit = arg_number(args, "limit")
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_LIMIT as i64)
        .max(1) as usize;

    let mut argv: Vec<String> = vec![
        "--no-config".into(),
        "--json".into(),
        "--line-number".into(),
        "--color=never".into(),
        "--hidden".into(),
    ];
    if ignore_case {
        argv.push("--ignore-case".into());
    }
    if literal {
        argv.push("--fixed-strings".into());
    }
    if let Some(glob) = arg(args, "glob") {
        // rg never matches a path that still starts with "./", and "!" negates.
        let glob = strip_leading_dot_slash(glob);
        argv.push("--glob".into());
        argv.push(glob);
    }
    if context > 0 {
        argv.push("--context".into());
        argv.push(context.to_string());
    }
    argv.push("--".into());
    argv.push(pattern.to_string());
    argv.push(if is_dir { ".".into() } else { search.to_string() });

    let mut command = Command::new(rg);
    command
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if is_dir {
        command.current_dir(&search_path);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not run {}: {e}", rg.display()))?;

    let stdout = child.stdout.take().ok_or("ripgrep produced no stdout")?;
    // Drained on its own thread: a large error message must not fill the pipe
    // and leave both sides waiting for each other.
    let stderr_thread = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = err.read_to_string(&mut text);
            text
        })
    });

    let mut lines: Vec<String> = Vec::new();
    let mut output_bytes = 0usize;
    let mut output_line_count = 0usize;
    let mut matches = 0usize;
    let mut limit_hit = false;
    let mut limit_reached = false;
    let mut lines_truncated = false;
    let mut last_file = String::new();
    let mut trailing_context_end = 0i64;
    let mut killed_for_limit = false;

    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let is_match = kind == "match";
        if !is_match && kind != "context" {
            continue;
        }
        let data = &event["data"];
        let file = decode_rg_text(&data["path"]);
        let Some(number) = data["line_number"].as_i64() else {
            continue;
        };
        if file.is_empty() {
            continue;
        }
        let text = decode_rg_text(&data["lines"]);

        if !limit_hit {
            push_line(
                &mut lines,
                &mut output_bytes,
                &mut output_line_count,
                &mut lines_truncated,
                &format_path(&file, &search_path, is_dir, &mut last_file),
                number,
                &text,
                is_match,
            );
            if !is_match {
                continue;
            }
            matches += 1;
            if matches >= limit {
                limit_hit = true;
                trailing_context_end = number + context;
            }
            continue;
        }

        // Past the limit: the last match's trailing context is still shown, and
        // only another match proves that results were cut off.
        let in_window = file == last_file && number <= trailing_context_end;
        if in_window {
            push_line(
                &mut lines,
                &mut output_bytes,
                &mut output_line_count,
                &mut lines_truncated,
                &format_path(&file, &search_path, is_dir, &mut last_file),
                number,
                &text,
                false,
            );
        }
        if is_match {
            limit_reached = true;
        }
        if limit_reached && !(in_window && number < trailing_context_end) {
            killed_for_limit = true;
            let _ = child.kill();
            break;
        }
    }

    let status = child.wait();
    let stderr = stderr_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    if let Ok(status) = status {
        let code = status.code().unwrap_or(0);
        if !killed_for_limit && code != 0 && code != 1 {
            let message = stderr.trim();
            return Err(if message.is_empty() {
                format!("ripgrep exited with code {code}")
            } else {
                message.to_string()
            });
        }
    }

    if matches == 0 {
        return Ok("No matches found".to_string());
    }

    let mut output = lines.join("\n");
    let mut notices: Vec<String> = Vec::new();
    if output.len() > MAX_OUTPUT_BYTES {
        let cut = floor_char_boundary(&output, MAX_OUTPUT_BYTES);
        output.truncate(cut);
        notices.push(format!("{} limit reached", human_bytes(MAX_OUTPUT_BYTES)));
    }
    if limit_reached {
        notices.push(format!(
            "{limit} matches limit reached. Use limit={} for more, or refine pattern",
            limit * 2
        ));
    }
    if lines_truncated {
        notices.push(format!(
            "Some lines truncated to {MAX_LINE_CHARS} chars. Use read tool to see full lines"
        ));
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn push_line(
    lines: &mut Vec<String>,
    output_bytes: &mut usize,
    output_line_count: &mut usize,
    lines_truncated: &mut bool,
    path: &str,
    number: i64,
    text: &str,
    is_match: bool,
) {
    // Strip the line terminator only; a lone CR inside a line is content.
    let sanitized = text.trim_end_matches(['\n', '\r']);
    let line = if sanitized.chars().count() > MAX_LINE_CHARS {
        *lines_truncated = true;
        format!(
            "{}... [truncated]",
            sanitized.chars().take(MAX_LINE_CHARS).collect::<String>()
        )
    } else {
        sanitized.to_string()
    };
    let rendered = if is_match {
        format!("{path}:{number}: {line}")
    } else {
        format!("{path}-{number}- {line}")
    };
    // Past the byte cap the line is still counted, so the notice can say so.
    if *output_bytes <= MAX_OUTPUT_BYTES {
        lines.push(rendered.clone());
    }
    *output_bytes += rendered.len() + 1;
    *output_line_count += 1;
}

/// Path as Pi renders it: relative to the searched directory, otherwise the
/// bare file name.
fn format_path(file: &str, search_path: &Path, is_dir: bool, last_file: &mut String) -> String {
    *last_file = file.to_string();
    if !is_dir {
        return Path::new(file)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| file.to_string());
    }
    let trimmed = file.strip_prefix("./").unwrap_or(file);
    if trimmed.starts_with("..") {
        return file.to_string();
    }
    let _ = search_path;
    trimmed.replace('\\', "/")
}

fn strip_leading_dot_slash(glob: &str) -> String {
    let (bang, rest) = match glob.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", glob),
    };
    format!("{bang}{}", rest.trim_start_matches("./"))
}

/// ripgrep sends text as `text`, or base64 in `bytes` when it is not UTF-8.
fn decode_rg_text(value: &Value) -> String {
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    value
        .get("bytes")
        .and_then(Value::as_str)
        .and_then(decode_base64)
        .unwrap_or_default()
}

fn decode_base64(input: &str) -> Option<String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [255u8; 256];
    for (i, byte) in TABLE.iter().enumerate() {
        lookup[*byte as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        let value = lookup[byte as usize];
        if value == 255 {
            return None;
        }
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    String::from_utf8(out).ok()
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn human_bytes(bytes: usize) -> String {
    if bytes.is_multiple_of(1024) {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{bytes}B")
    }
}

fn arg_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn arg_number(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

/// The scanner that shipped before ripgrep was used: substring only, no
/// `.gitignore`, no hidden files. It exists so the tool keeps working on a host
/// where `rg` cannot be installed, and it names what it could not do.
fn builtin(args: &Value, pattern: &str) -> String {
    let root = arg(args, "path").unwrap_or(".");
    let ignore_case = arg_bool(args, "ignoreCase");
    let context = arg_number(args, "context").unwrap_or(0).max(0) as usize;
    let limit = arg_number(args, "limit")
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_LIMIT as i64)
        .max(1) as usize;
    let glob = arg(args, "glob").map(str::to_string);
    let needle = if ignore_case {
        pattern.to_lowercase()
    } else {
        pattern.to_string()
    };

    let mut hits: Vec<(String, usize, String)> = Vec::new();
    let path = Path::new(root);
    if path.is_file() {
        scan_file(path, &needle, ignore_case, &glob, &mut hits, limit);
    } else {
        walk(path, &needle, ignore_case, &glob, &mut hits, limit, 0);
    }

    let mut notes = vec![
        "built-in scanner: no ripgrep found (set THEGAN_RG or install ripgrep)".to_string(),
        "the pattern is matched literally, .gitignore is not honoured and hidden files are skipped"
            .to_string(),
    ];
    if glob.is_some() {
        notes.push("glob was matched against the path with a reduced dialect".to_string());
    }
    if context > 0 {
        notes.push(format!("context={context} is not available here"));
    }
    if hits.is_empty() {
        return format!("No matches found\n\n[{}]", notes.join(". "));
    }
    let mut out = String::new();
    for (file, number, line) in &hits {
        out.push_str(&format!("{file}:{number}: {line}\n"));
    }
    if hits.len() >= limit {
        notes.push(format!(
            "{limit} matches limit reached. Use limit={} for more, or refine pattern",
            limit * 2
        ));
    }
    out.push_str(&format!("\n[{}]", notes.join(". ")));
    out
}

fn scan_file(
    path: &Path,
    needle: &str,
    ignore_case: bool,
    glob: &Option<String>,
    hits: &mut Vec<(String, usize, String)>,
    limit: usize,
) {
    if hits.len() >= limit {
        return;
    }
    if !file_matches_glob(path, glob) {
        return;
    }
    match std::fs::metadata(path) {
        Ok(m) if m.len() <= MAX_FILE_BYTES => {}
        _ => return,
    }
    // Non-UTF-8 (binary) files fail here and are skipped.
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let shown = path.display().to_string();
    for (i, line) in text.lines().enumerate() {
        if hits.len() >= limit {
            return;
        }
        let haystack = if ignore_case {
            line.to_lowercase()
        } else {
            line.to_string()
        };
        if haystack.contains(needle) {
            hits.push((shown.clone(), i + 1, line.trim_end().to_string()));
        }
    }
}

fn walk(
    dir: &Path,
    needle: &str,
    ignore_case: bool,
    glob: &Option<String>,
    hits: &mut Vec<(String, usize, String)>,
    limit: usize,
    depth: usize,
) {
    if depth > MAX_DEPTH || hits.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if hits.len() >= limit {
            return;
        }
        let name = entry.file_name();
        if name == ".git" || name == "target" {
            continue;
        }
        // `file_type` does not follow symlinks, so link cycles cannot recurse.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            walk(&path, needle, ignore_case, glob, hits, limit, depth + 1);
        } else if kind.is_file() {
            scan_file(&path, needle, ignore_case, glob, hits, limit);
        }
    }
}

/// The tiny glob dialect the fallback can afford: `*` within a segment, `?`,
/// and `**` across segments. A pattern without `/` matches the file name at any
/// depth, like ripgrep's `--glob`.
fn file_matches_glob(path: &Path, glob: &Option<String>) -> bool {
    let Some(glob) = glob else { return true };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if !glob.contains('/') {
        return glob_match(glob, &name);
    }
    glob_match(glob, &path.to_string_lossy())
}

fn glob_match(pattern: &str, text: &str) -> bool {
    fn matches(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            '*' if p.len() > 1 && p[1] == '*' => {
                // `**` spans segments; a following `/` may also match nothing.
                let rest = if p.get(2) == Some(&'/') { &p[3..] } else { &p[2..] };
                (0..=t.len()).any(|skip| matches(rest, &t[skip..]))
            }
            '*' => {
                let rest = &p[1..];
                (0..=t.len())
                    .take_while(|skip| *skip == 0 || t[skip - 1] != '/')
                    .any(|skip| matches(rest, &t[skip..]))
            }
            '?' => !t.is_empty() && t[0] != '/' && matches(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && matches(&p[1..], &t[1..]),
        }
    }
    matches(
        &pattern.chars().collect::<Vec<_>>(),
        &text.chars().collect::<Vec<_>>(),
    )
}

#[cfg(test)]
mod tests {
    use super::{glob_match, run, strip_leading_dot_slash};
    use serde_json::json;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("thegan-grep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finds_a_line_with_its_number() {
        let dir = tmpdir("basic");
        std::fs::write(dir.join("a.txt"), "one\ntwo needle\nthree\n").unwrap();
        let out = run(&json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
        assert!(out.contains("a.txt:2: two needle"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_no_matches_plainly() {
        let dir = tmpdir("none");
        std::fs::write(dir.join("a.txt"), "nothing here\n").unwrap();
        let out = run(&json!({ "pattern": "absent", "path": dir.to_str().unwrap() }));
        assert!(out.starts_with("No matches found"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn survives_symlink_cycle_and_skips_binary() {
        let d = tmpdir("cycle");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::os::unix::fs::symlink(&d, d.join("sub/loop")).unwrap();
        std::fs::write(d.join("a.txt"), "needle here\n").unwrap();
        std::fs::write(
            d.join("b.bin"),
            [0xff, 0xfe, b'n', b'e', b'e', b'd', b'l', b'e'],
        )
        .unwrap();
        let out = run(&json!({"pattern": "needle", "path": d.to_str().unwrap()}));
        assert_eq!(out.lines().count(), 1, "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The arguments Pi's grep accepts must never be rejected or silently
    /// ignored — the fallback has to answer them too.
    #[test]
    fn accepts_every_argument_pi_offers() {
        let dir = tmpdir("args");
        std::fs::write(dir.join("a.rs"), "fn main() { let x = 1; }\n").unwrap();
        std::fs::write(dir.join("b.txt"), "fn main\n").unwrap();
        let base = dir.to_str().unwrap().to_string();
        for args in [
            json!({"pattern": "main", "path": base}),
            json!({"pattern": "MAIN", "path": base, "ignoreCase": true}),
            json!({"pattern": "fn main()", "path": base, "literal": true}),
            json!({"pattern": "main", "path": base, "glob": "*.rs"}),
            json!({"pattern": "main", "path": base, "glob": "!*.rs"}),
            json!({"pattern": "main", "path": base, "context": 1}),
            json!({"pattern": "main", "path": base, "limit": 1}),
        ] {
            let out = run(&args);
            assert!(!out.starts_with("error:"), "{args} -> {out}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without ripgrep the tool still answers and says what it could not do,
    /// instead of pretending to be ripgrep. The process environment is left
    /// alone on purpose: its tests run in parallel, and a test that rewrites
    /// PATH breaks every other test that spawns a program by name.
    #[test]
    fn the_fallback_names_what_it_cannot_do() {
        let dir = tmpdir("fallback");
        std::fs::write(dir.join("a.txt"), "needle\n").unwrap();
        let base = dir.to_str().unwrap().to_string();
        let out = super::builtin(&json!({ "pattern": "needle", "path": base }), "needle");
        assert!(out.contains("a.txt:1: needle"), "{out}");
        assert!(out.contains("built-in scanner"), "{out}");
        assert!(out.contains("THEGAN_RG"), "{out}");

        // An argument the fallback cannot honour is named, not silently dropped.
        let out = super::builtin(
            &json!({ "pattern": "needle", "path": base, "context": 2 }),
            "needle",
        );
        assert!(out.contains("context=2"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The backend this process will really use is reported, not guessed.
    #[test]
    fn the_backend_is_reported() {
        let out = super::backend();
        assert!(
            out.starts_with("ripgrep (") || out.starts_with("built-in scanner"),
            "{out}"
        );
    }

    #[test]
    fn glob_and_leading_dot_slash() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "main.txt"));
        assert!(glob_match("src/**/*.rs", "src/a/b/main.rs"));
        assert!(glob_match("**/*.spec.ts", "src/a.spec.ts"));
        assert_eq!(strip_leading_dot_slash("./src/*.ts"), "src/*.ts");
        assert_eq!(strip_leading_dot_slash("!./src/*.ts"), "!src/*.ts");
        assert_eq!(strip_leading_dot_slash("*.rs"), "*.rs");
    }
}

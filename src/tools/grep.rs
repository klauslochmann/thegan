//! The `grep` tool: ripgrep's own engine, compiled in.
//!
//! No shelling out and no `rg` on the host: the crates *are* ripgrep — `ignore`
//! for the walk (`.gitignore`, hidden files, `--glob` overrides, unreadable
//! paths) and `grep-searcher` with `grep-regex` for the search itself. Pi's
//! arguments and their defaults are the contract here: `pattern`, `path`,
//! `glob`, `ignoreCase`, `literal`, `context` and `limit`, with the same output
//! shape (`path:line: text`, context lines as `path-line- text`), the same caps
//! (500 chars per line, 50 KB, 100 matches) and the same notices.
//!
//! The `--glob` handling goes through `ignore`'s overrides, which is what
//! ripgrep uses for `-g`: a pattern without `/` matches a file name at any
//! depth, and a leading `!` excludes instead of selects.

use std::io;
use std::path::{Path, PathBuf};

use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::WalkBuilder;
use serde_json::Value;

use super::arg;

/// Characters kept from one match line (`GREP_MAX_LINE_LENGTH` in Pi).
const MAX_LINE_CHARS: usize = 500;
/// Bytes of output kept (`DEFAULT_MAX_BYTES` in Pi).
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
/// Matches returned when the call names no `limit` (`DEFAULT_LIMIT` in Pi).
const DEFAULT_LIMIT: usize = 100;
/// How many unreadable paths are named before the notice is cut short.
const MAX_ERRORS_REPORTED: usize = 3;

pub fn run(args: &Value) -> String {
    let Some(pattern) = arg(args, "pattern") else {
        return "error: missing 'pattern'".into();
    };
    if pattern.is_empty() {
        return "error: 'pattern' must not be empty".into();
    }
    match search(args, pattern) {
        Ok(text) => text,
        Err(e) => format!("error: {e}"),
    }
}

fn search(args: &Value, pattern: &str) -> Result<String, String> {
    let root = PathBuf::from(arg(args, "path").unwrap_or("."));
    let is_dir = std::fs::metadata(&root)
        .map_err(|e| format!("{}: {e}", root.display()))?
        .is_dir();

    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(arg_bool(args, "ignoreCase"))
        .fixed_strings(arg_bool(args, "literal"))
        .build(pattern)
        .map_err(|e| format!("invalid pattern: {e}"))?;

    let context = arg_number(args, "context").unwrap_or(0).max(0) as usize;
    let limit = arg_number(args, "limit")
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_LIMIT as i64)
        .max(1) as usize;

    let mut builder = SearcherBuilder::new();
    builder
        .line_number(true)
        .before_context(context)
        .after_context(context);
    let mut searcher = builder.build();

    let overrides = build_overrides(&root, arg(args, "glob"))?;
    let mut run = Run {
        root: root.clone(),
        relative: is_dir,
        limit,
        lines: Vec::new(),
        output_bytes: 0,
        matches: 0,
        lines_truncated: false,
        limit_reached: false,
        stop: false,
        errors: Vec::new(),
        error_count: 0,
    };

    // A strict run hands the exact files to search; there is no walk, so the
    // rest of the tree is never opened. `_files` is set by the registry, not by
    // the model, and is an absolute-path list already confined to the review.
    let explicit: Option<Vec<PathBuf>> =
        args.get("_files").and_then(Value::as_array).map(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect()
        });

    if let Some(files) = explicit {
        for file in files {
            if run.stop {
                break;
            }
            // The glob filter still applies inside the list.
            if overrides
                .as_ref()
                .is_some_and(|o| o.matched(&file, false).is_ignore())
            {
                continue;
            }
            run.file(&mut searcher, &matcher, &file);
        }
    } else if is_dir {
        let mut walk = WalkBuilder::new(&root);
        // Pi passes --hidden, so hidden files are searched; .gitignore stays in
        // force. One thread keeps the output order stable for the same tree.
        // `require_git` is ripgrep's default and is stated rather than assumed:
        // a `.gitignore` counts inside a repository, and a stray one in a
        // scratch directory does not silently shrink the search.
        walk.hidden(false)
            .threads(1)
            .follow_links(false)
            .require_git(true);
        if let Some(overrides) = &overrides {
            walk.overrides(overrides.clone());
        }
        for entry in walk.build() {
            match entry {
                Ok(entry) => {
                    if run.stop {
                        break;
                    }
                    if entry.file_type().is_some_and(|kind| kind.is_file()) {
                        run.file(&mut searcher, &matcher, entry.path());
                    }
                }
                Err(e) => run.record_error(&e.to_string()),
            }
        }
    } else {
        // A single file is not walked, so the glob filter is applied by hand.
        if overrides
            .as_ref()
            .is_some_and(|o| o.matched(&root, false).is_ignore())
        {
            return Ok("No matches found".to_string());
        }
        run.file(&mut searcher, &matcher, &root);
    }

    if run.matches == 0 {
        let mut out = "No matches found".to_string();
        let notice = run.error_notice();
        if !notice.is_empty() {
            out.push_str(&format!("\n\n[{notice}]"));
        }
        return Ok(out);
    }

    let mut output = run.lines.join("\n");
    let mut notices: Vec<String> = Vec::new();
    if run.output_bytes > MAX_OUTPUT_BYTES {
        let cut = floor_char_boundary(&output, MAX_OUTPUT_BYTES);
        output.truncate(cut);
        notices.push(format!("{} limit reached", human_bytes(MAX_OUTPUT_BYTES)));
    }
    if run.limit_reached {
        notices.push(format!(
            "{limit} matches limit reached. Use limit={} for more, or refine pattern",
            limit * 2
        ));
    }
    if run.lines_truncated {
        notices.push(format!(
            "Some lines truncated to {MAX_LINE_CHARS} chars. Use read tool to see full lines"
        ));
    }
    let error_notice = run.error_notice();
    if !error_notice.is_empty() {
        notices.push(error_notice);
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    Ok(output)
}

/// `--glob` as ripgrep reads it: `ignore`'s overrides, where a pattern without
/// `/` matches at any depth and a leading `!` excludes.
fn build_overrides(root: &Path, glob: Option<&str>) -> Result<Option<Override>, String> {
    let Some(glob) = glob else {
        return Ok(None);
    };
    // ripgrep drops a leading "./" for the same reason: a glob rooted at "./"
    // never matches anything.
    let glob = strip_leading_dot_slash(glob);
    let mut builder = OverrideBuilder::new(root);
    builder
        .add(&glob)
        .map_err(|e| format!("invalid glob {glob:?}: {e}"))?;
    builder
        .build()
        .map(Some)
        .map_err(|e| format!("invalid glob {glob:?}: {e}"))
}

fn strip_leading_dot_slash(glob: &str) -> String {
    let (bang, rest) = match glob.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", glob),
    };
    format!("{bang}{}", rest.trim_start_matches("./"))
}

/// Everything one search accumulates across files.
struct Run {
    root: PathBuf,
    /// Whether paths are shown relative to the searched directory.
    relative: bool,
    limit: usize,
    lines: Vec<String>,
    output_bytes: usize,
    matches: usize,
    lines_truncated: bool,
    limit_reached: bool,
    /// Set once the limit is proven to have cut results off.
    stop: bool,
    errors: Vec<String>,
    error_count: usize,
}

impl Run {
    fn file(&mut self, searcher: &mut Searcher, matcher: &RegexMatcher, path: &Path) {
        let display = self.display_path(path);
        let mut sink = Collect {
            run: self,
            path: display,
        };
        // A file that cannot be read is one of the walk's errors, not a reason
        // to abandon the whole search.
        if let Err(e) = searcher.search_path(matcher, path, &mut sink) {
            sink.run.record_error(&format!("{}: {e}", path.display()));
        }
    }

    /// Path as Pi renders it: relative to the searched directory, otherwise the
    /// bare file name.
    fn display_path(&self, path: &Path) -> String {
        if self.relative {
            if let Ok(relative) = path.strip_prefix(&self.root) {
                return relative.to_string_lossy().replace('\\', "/");
            }
        }
        path.file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string())
    }

    /// Keep the first few reasons a path was skipped, so an incomplete search
    /// is never indistinguishable from "no matches".
    fn record_error(&mut self, message: &str) {
        self.error_count += 1;
        if self.errors.len() < MAX_ERRORS_REPORTED {
            self.errors.push(message.to_string());
        }
    }

    fn error_notice(&self) -> String {
        if self.errors.is_empty() {
            return String::new();
        }
        let more = if self.error_count > self.errors.len() {
            format!(" (+{} more)", self.error_count - self.errors.len())
        } else {
            String::new()
        };
        format!(
            "{} path(s) could not be read: {}{more}",
            self.error_count,
            self.errors.join("; ")
        )
    }

    fn push(&mut self, path: &str, line_number: i64, bytes: &[u8], is_match: bool) {
        let text = String::from_utf8_lossy(bytes);
        let sanitized = text.trim_end_matches(['\n', '\r']);
        let body = if sanitized.chars().count() > MAX_LINE_CHARS {
            self.lines_truncated = true;
            format!(
                "{}... [truncated]",
                sanitized.chars().take(MAX_LINE_CHARS).collect::<String>()
            )
        } else {
            sanitized.to_string()
        };
        let rendered = if is_match {
            format!("{path}:{line_number}: {body}")
        } else {
            format!("{path}-{line_number}- {body}")
        };
        // Past the byte cap a line is still counted, so the notice can say so.
        if self.output_bytes <= MAX_OUTPUT_BYTES {
            self.lines.push(rendered.clone());
        }
        self.output_bytes += rendered.len() + 1;
    }
}

/// The sink that renders matches and context lines as they are found.
///
/// A fresh sink per file keeps the file name out of the searcher's way, and the
/// match counting lives here because the limit is what tells the searcher to
/// stop.
struct Collect<'a> {
    run: &'a mut Run,
    path: String,
}

impl Sink for Collect<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        self.run.matches += 1;
        // One match past the limit proves the limit cut results off: that is
        // when Pi prints its notice, and a file with exactly `limit` matches
        // must not claim there are more.
        if self.run.matches > self.run.limit {
            self.run.limit_reached = true;
            self.run.stop = true;
            return Ok(false);
        }
        let first = mat.line_number().unwrap_or(0) as i64;
        for (number, line) in (first..).zip(mat.lines()) {
            self.run.push(&self.path, number, line, true);
        }
        Ok(true)
    }

    fn context(&mut self, _searcher: &Searcher, ctx: &SinkContext<'_>) -> Result<bool, io::Error> {
        let mut number = ctx.line_number().unwrap_or(0) as i64;
        for line in ctx.bytes().split_inclusive(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            self.run.push(&self.path, number, line, false);
            number += 1;
        }
        Ok(!self.run.stop)
    }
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

#[cfg(test)]
mod tests {
    use super::{run, strip_leading_dot_slash};
    use serde_json::json;

    /// A throwaway directory for one test, made a git repository on purpose.
    ///
    /// `.gitignore` is read only inside a repository — that is `ignore`'s
    /// default, ripgrep's, and what the parity test pins down. Without the
    /// `.git` here these fixtures would depend on whatever sits above the
    /// system temp directory: in this workspace `TMPDIR` points into a
    /// repository, so the tests passed locally while the same code failed on a
    /// CI runner, whose temp directory is a bare `/tmp`.
    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("thegan-grep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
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

    /// The context lines carry `-` instead of `:` so a reader can tell them
    /// from a match, exactly like ripgrep.
    #[test]
    fn context_lines_are_marked() {
        let dir = tmpdir("context");
        std::fs::write(dir.join("a.txt"), "one\ntwo needle\nthree\n").unwrap();
        let out = run(&json!({ "pattern": "needle", "path": dir.to_str().unwrap(), "context": 1 }));
        assert!(out.contains("a.txt-1- one"), "{out}");
        assert!(out.contains("a.txt:2: two needle"), "{out}");
        assert!(out.contains("a.txt-3- three"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_folding_literal_and_limit_work() {
        let dir = tmpdir("switches");
        std::fs::write(
            dir.join("a.rs"),
            "let x = FooBar(1);\nlet y = foobar(2);\nlet z = FooBar(3);\n",
        )
        .unwrap();
        let base = dir.to_str().unwrap().to_string();
        // Without folding, only the exact case matches.
        let out = run(&json!({"pattern": "FooBar", "path": base}));
        assert_eq!(out.lines().count(), 2, "{out}");
        // With folding, all three.
        let out = run(&json!({"pattern": "foobar", "path": base, "ignoreCase": true}));
        assert_eq!(out.lines().count(), 3, "{out}");
        // `literal` keeps regex metacharacters out of the way.
        let out = run(&json!({"pattern": "FooBar(1)", "path": base, "literal": true}));
        assert!(out.contains("a.rs:1:"), "{out}");
        // A limit stops the search and says so only when there is more to find.
        let out = run(&json!({"pattern": "FooBar", "path": base, "limit": 1, "ignoreCase": true}));
        assert!(out.contains("a.rs:1:"), "{out}");
        assert!(out.contains("1 matches limit reached"), "{out}");
        assert!(!out.contains("a.rs:2:"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file with exactly `limit` matches must not claim that results were cut
    /// off — the notice means "there is more".
    #[test]
    fn an_exact_limit_does_not_claim_truncation() {
        let dir = tmpdir("exact");
        std::fs::write(dir.join("a.txt"), "hit\nhit\n").unwrap();
        let out = run(&json!({ "pattern": "hit", "path": dir.to_str().unwrap(), "limit": 2 }));
        assert!(out.contains("a.txt:1: hit"), "{out}");
        assert!(!out.contains("limit reached"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_selects_and_excludes() {
        let dir = tmpdir("glob");
        std::fs::write(dir.join("a.rs"), "needle\n").unwrap();
        std::fs::write(dir.join("b.txt"), "needle\n").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/c.rs"), "needle\n").unwrap();
        let base = dir.to_str().unwrap().to_string();
        let out = run(&json!({"pattern": "needle", "path": base, "glob": "*.rs"}));
        assert!(out.contains("a.rs:1:"), "{out}");
        assert!(
            out.contains("sub/c.rs:1:"),
            "no '/' must match at any depth: {out}"
        );
        assert!(!out.contains("b.txt"), "{out}");
        let out = run(&json!({"pattern": "needle", "path": base, "glob": "!*.rs"}));
        assert!(out.contains("b.txt:1:"), "{out}");
        assert!(!out.contains("a.rs"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole point of `ignore`: a `.gitignore` is honoured, so a search
    /// does not wade through build output.
    #[test]
    fn gitignore_is_honoured() {
        let dir = tmpdir("ignore");
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("keep.rs"), "needle\n").unwrap();
        std::fs::write(dir.join("target/drop.rs"), "needle\n").unwrap();
        let out = run(&json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
        assert!(out.contains("keep.rs"), "{out}");
        assert!(!out.contains("target/"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pi passes `--hidden`, so a hidden file is searched.
    #[test]
    fn hidden_files_are_searched() {
        let dir = tmpdir("hidden");
        std::fs::write(dir.join(".env"), "needle=1\n").unwrap();
        let out = run(&json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
        assert!(out.contains(".env:1:"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unreadable path must be named: an incomplete search that looks like
    /// "no matches" is the failure this tool must not have.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("unreadable");
        let locked = dir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(dir.join("a.txt"), "needle\n").unwrap();
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&locked, perms).unwrap();
        // Running as root defeats the permission bit; skip rather than lie.
        let unreadable = std::fs::read_dir(&locked).is_err();
        let out = run(&json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
        if unreadable {
            assert!(out.contains("could not be read"), "{out}");
        }
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&locked, perms).unwrap();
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

    /// The arguments Pi's grep accepts must all be honoured.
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

    #[test]
    fn a_long_line_is_cut_with_a_notice() {
        let dir = tmpdir("long");
        std::fs::write(dir.join("a.txt"), format!("needle {}\n", "x".repeat(900))).unwrap();
        let out = run(&json!({ "pattern": "needle", "path": dir.to_str().unwrap() }));
        assert!(out.contains("[truncated]"), "{out}");
        assert!(out.contains("Some lines truncated to 500 chars"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_invalid_pattern_is_reported_as_such() {
        let dir = tmpdir("bad");
        std::fs::write(dir.join("a.txt"), "x\n").unwrap();
        let out = run(&json!({ "pattern": "(", "path": dir.to_str().unwrap() }));
        assert!(out.starts_with("error: invalid pattern"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The one test that says "this is ripgrep": where a real `rg` is
    /// installed, the same call has to produce the same bytes. It is skipped
    /// where ripgrep is absent (CI has none), so it cannot turn into a failure
    /// that means nothing.
    #[test]
    fn matches_the_real_ripgrep_where_it_is_installed() {
        let Some(rg) = real_rg() else {
            return;
        };
        let dir = tmpdir("parity");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::create_dir_all(dir.join("ignored")).unwrap();
        std::fs::write(dir.join("ignored/x.rs"), "needle\n").unwrap();
        std::fs::write(dir.join("a.rs"), "one\ntwo needle\nthree\n").unwrap();
        std::fs::write(dir.join("sub/b.rs"), "NEEDLE\nneedle again\n").unwrap();
        std::fs::write(dir.join("c.txt"), "needle\n").unwrap();
        let base = dir.to_str().unwrap().to_string();

        let cases: Vec<(&str, serde_json::Value, Vec<&str>)> = vec![
            ("plain", json!({"pattern": "needle", "path": base}), vec![]),
            (
                "context",
                json!({"pattern": "needle", "path": base, "context": 1}),
                vec!["--context", "1"],
            ),
            (
                "case",
                json!({"pattern": "needle", "path": base, "ignoreCase": true}),
                vec!["--ignore-case"],
            ),
            (
                "literal",
                json!({"pattern": "two needle", "path": base, "literal": true}),
                vec!["--fixed-strings"],
            ),
            (
                "glob",
                json!({"pattern": "needle", "path": base, "glob": "*.rs"}),
                vec!["--glob", "*.rs"],
            ),
        ];
        for (name, args, extra) in cases {
            let ours = run(&args);
            let mut command = std::process::Command::new(&rg);
            command
                .args(["--no-config", "--line-number", "--color=never", "--hidden"])
                .args(&extra)
                .arg("--")
                .arg(args["pattern"].as_str().unwrap())
                .arg(".");
            let theirs = command.current_dir(&base).output().expect("rg runs");
            let theirs = String::from_utf8_lossy(&theirs.stdout);

            // Pi re-renders ripgrep's JSON as `path:line: text` (with a space)
            // and strips the leading `./`, so the raw text output of the real
            // rg differs in punctuation. Compare what a reader sees: path,
            // line number and line text. The lone `--` that rg prints between
            // non-contiguous context groups is dropped on both sides, because
            // Pi's renderer never prints it either.
            let mut ours_sorted: Vec<(String, u64, String)> = ours
                .lines()
                .filter(|line| !is_context_break(line))
                .map(canonical)
                .collect();
            let mut theirs_sorted: Vec<(String, u64, String)> = theirs
                .lines()
                .filter(|line| !is_context_break(line))
                .map(canonical)
                .collect();
            ours_sorted.sort_unstable();
            theirs_sorted.sort_unstable();
            assert_eq!(ours_sorted, theirs_sorted, "case {name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The group separator a human-readable ripgrep prints and Pi does not.
    fn is_context_break(line: &str) -> bool {
        line.trim() == "--"
    }

    /// `path<sep>number<sep> text` reduced to what matters, with the leading
    /// `./` gone and the separator punctuation ignored.
    fn canonical(line: &str) -> (String, u64, String) {
        let line = line.strip_prefix("./").unwrap_or(line);
        let bytes = line.as_bytes();
        for i in 0..bytes.len() {
            if bytes[i] != b':' && bytes[i] != b'-' {
                continue;
            }
            let mut end = i + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            // The digits must be followed by the same separator that opened
            // them: `:` for a match, `-` for a context line.
            if end == i + 1 || end >= bytes.len() || bytes[end] != bytes[i] {
                continue;
            }
            return (
                line[..i].to_string(),
                line[i + 1..end].parse().unwrap_or(0),
                line[end + 1..].trim().to_string(),
            );
        }
        (line.to_string(), 0, String::new())
    }

    fn real_rg() -> Option<std::path::PathBuf> {
        for candidate in ["/usr/bin/rg", "/usr/local/bin/rg"] {
            let path = std::path::PathBuf::from(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let path = std::path::PathBuf::from(home).join(".pi/agent/bin/rg");
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    #[test]
    fn glob_and_leading_dot_slash() {
        assert_eq!(strip_leading_dot_slash("./src/*.ts"), "src/*.ts");
        assert_eq!(strip_leading_dot_slash("!./src/*.ts"), "!src/*.ts");
        assert_eq!(strip_leading_dot_slash("*.rs"), "*.rs");
    }
}

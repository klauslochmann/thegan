//! Markdown → Telegram HTML. Models answer in Markdown; Telegram only renders
//! a small HTML subset, so convert what it supports and escape the rest.

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn find(c: &[char], from: usize, pat: &[char]) -> Option<usize> {
    if pat.is_empty() || c.len() < pat.len() {
        return None;
    }
    (from..=c.len() - pat.len()).find(|&i| c[i..i + pat.len()] == *pat)
}

fn slice(c: &[char], a: usize, b: usize) -> String {
    c[a..b].iter().collect()
}

/// Inline spans: `code`, **bold**, __bold__, ~~strike~~, *italic*, _italic_, [t](url).
fn inline(s: &str) -> String {
    inline_depth(s, 0)
}

/// Recursion is bounded: adversarial nested markup (e.g. web content the model
/// quotes) must not overflow the worker stack — past the cap the rest is escaped
/// as plain text.
fn inline_depth(s: &str, depth: usize) -> String {
    if depth >= 16 {
        return esc(s);
    }
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if ch == '`' {
            if let Some(j) = find(&c, i + 1, &['`']) {
                if j > i + 1 {
                    out.push_str(&format!("<code>{}</code>", esc(&slice(&c, i + 1, j))));
                    i = j + 1;
                    continue;
                }
            }
        } else if (ch == '*' && next == Some('*')) || (ch == '_' && next == Some('_')) {
            let pat = [ch, ch];
            if let Some(j) = find(&c, i + 2, &pat) {
                if j > i + 2 {
                    out.push_str(&format!(
                        "<b>{}</b>",
                        inline_depth(&slice(&c, i + 2, j), depth + 1)
                    ));
                    i = j + 2;
                    continue;
                }
            }
        } else if ch == '~' && next == Some('~') {
            if let Some(j) = find(&c, i + 2, &['~', '~']) {
                if j > i + 2 {
                    out.push_str(&format!(
                        "<s>{}</s>",
                        inline_depth(&slice(&c, i + 2, j), depth + 1)
                    ));
                    i = j + 2;
                    continue;
                }
            }
        } else if ch == '*' && next.is_some_and(|n| !n.is_whitespace()) {
            if let Some(j) = find(&c, i + 1, &['*']) {
                if j > i + 1 && !c[j - 1].is_whitespace() {
                    out.push_str(&format!(
                        "<i>{}</i>",
                        inline_depth(&slice(&c, i + 1, j), depth + 1)
                    ));
                    i = j + 1;
                    continue;
                }
            }
        } else if ch == '_'
            && next.is_some_and(|n| !n.is_whitespace())
            && (i == 0 || !c[i - 1].is_alphanumeric())
        {
            if let Some(j) = find(&c, i + 1, &['_']) {
                let after_ok = c.get(j + 1).is_none_or(|a| !a.is_alphanumeric());
                if j > i + 1 && !c[j - 1].is_whitespace() && after_ok {
                    out.push_str(&format!(
                        "<i>{}</i>",
                        inline_depth(&slice(&c, i + 1, j), depth + 1)
                    ));
                    i = j + 1;
                    continue;
                }
            }
        } else if ch == '[' {
            if let Some(m) = find(&c, i + 1, &[']', '(']) {
                if let Some(e) = find(&c, m + 2, &[')']) {
                    let url = slice(&c, m + 2, e);
                    let ok = ["http://", "https://", "tg://", "mailto:"]
                        .iter()
                        .any(|p| url.starts_with(p));
                    if ok && m > i + 1 && !url.contains(char::is_whitespace) {
                        let url = url.replace('&', "&amp;").replace('"', "&quot;");
                        out.push_str(&format!(
                            "<a href=\"{}\">{}</a>",
                            url,
                            inline_depth(&slice(&c, i + 1, m), depth + 1)
                        ));
                        i = e + 1;
                        continue;
                    }
                }
            }
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
        i += 1;
    }
    out
}

fn is_rule(t: &str) -> bool {
    t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
}

/// Convert a (chunk of) Markdown document to Telegram HTML.
pub fn to_html(md: &str) -> String {
    let lines: Vec<&str> = md.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim_start();
        if t.starts_with("```") {
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            i += 1; // closing fence (or end of text)
            out.push(format!("<pre>{}</pre>", esc(&code.join("\n"))));
            continue;
        }
        if t.starts_with('|') {
            let mut tbl = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let row = lines[i].trim();
                let sep = row.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
                if !sep {
                    tbl.push(row);
                }
                i += 1;
            }
            out.push(format!("<pre>{}</pre>", esc(&tbl.join("\n"))));
            continue;
        }
        if t.starts_with('>') {
            let mut q = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                q.push(inline(
                    lines[i].trim_start().trim_start_matches('>').trim_start(),
                ));
                i += 1;
            }
            out.push(format!("<blockquote>{}</blockquote>", q.join("\n")));
            continue;
        }
        let hashes = t.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            out.push(format!("<b>{}</b>", inline(t[hashes..].trim())));
        } else if is_rule(t.trim_end()) {
            out.push("──────────".to_string());
        } else if let Some(rest) = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
        {
            let indent = &line[..line.len() - t.len()];
            out.push(format!("{indent}• {}", inline(rest)));
        } else {
            out.push(inline(line));
        }
        i += 1;
    }
    out.join("\n")
}

/// Split Markdown into chunks of at most `n` characters, preferring line
/// breaks and re-opening a code fence that a split would otherwise cut.
pub fn chunk_md(text: &str, n: usize) -> Vec<String> {
    // `chunks(0)` panics; a zero width is a caller's mistake, not a crash.
    let n = n.max(1);
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut in_fence = false;
    let flush = |parts: &mut Vec<String>, cur: &mut String, cur_len: &mut usize, in_fence: bool| {
        if in_fence {
            cur.push_str("\n```");
        }
        parts.push(std::mem::take(cur));
        *cur_len = 0;
        if in_fence {
            cur.push_str("```\n");
            *cur_len = 4;
        }
    };
    for line in text.split('\n') {
        // Hard-split pathological long lines.
        let chars: Vec<char> = line.chars().collect();
        let pieces: Vec<String> = if chars.len() > n {
            chars.chunks(n).map(|p| p.iter().collect()).collect()
        } else {
            vec![line.to_string()]
        };
        for piece in pieces {
            let len = piece.chars().count() + 1;
            if cur_len + len + 4 > n && cur_len > 0 {
                flush(&mut parts, &mut cur, &mut cur_len, in_fence);
            }
            cur.push_str(&piece);
            cur.push('\n');
            cur_len += len;
        }
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim_end_matches('\n').to_string());
    }
    if parts.is_empty() {
        parts.push(String::new());
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        assert_eq!(
            to_html("**a** and `b<c` & *d*"),
            "<b>a</b> and <code>b&lt;c</code> &amp; <i>d</i>"
        );
        assert_eq!(to_html("# Title"), "<b>Title</b>");
        assert_eq!(to_html("- x\n  - y"), "• x\n  • y");
        assert_eq!(
            to_html("snake_case_name 2*3*4"),
            "snake_case_name 2<i>3</i>4"
        );
        assert_eq!(
            to_html("[l](https://a.b/?x=1&y=2)"),
            "<a href=\"https://a.b/?x=1&amp;y=2\">l</a>"
        );
        assert_eq!(to_html("[l](javascript:x)"), "[l](javascript:x)");
    }

    #[test]
    fn fences_tables_quotes() {
        assert_eq!(
            to_html("```rust\nlet a = 1 < 2;\n```"),
            "<pre>let a = 1 &lt; 2;</pre>"
        );
        assert_eq!(to_html("|a|b|\n|-|-|\n|1|2|"), "<pre>|a|b|\n|1|2|</pre>");
        assert_eq!(
            to_html("> hi\n> **x**"),
            "<blockquote>hi\n<b>x</b></blockquote>"
        );
    }

    #[test]
    fn chunks_keep_fences_balanced() {
        let text = format!("```\n{}\n```", "line\n".repeat(100));
        let parts = chunk_md(&text, 120);
        assert!(parts.len() > 1);
        for p in &parts {
            assert!(p.chars().count() <= 120, "{}", p.len());
            assert_eq!(p.matches("```").count() % 2, 0, "{p}");
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        // Alternating bold/italic markers nest one level per pair; far past
        // the depth cap this must return escaped text, not crash the stack.
        let mut s = String::new();
        for _ in 0..500 {
            s.push_str("*_");
        }
        s.push('x');
        for _ in 0..500 {
            s.push_str("_*");
        }
        let out = to_html(&s);
        assert!(out.contains('x'));
    }
}

/// Reproduces finding F41 of the errwise review of 2026-12-10
/// (see `thegan-errwise-review/verification.md`). Fails while the defect exists.
#[cfg(test)]
mod errwise_findings {
    /// F41: `chunk_md` is public and takes any `usize`, but `n == 0` panics
    /// inside `slice::chunks` instead of being handled.
    #[test]
    fn errwise_f41_chunk_md_zero_width_does_not_panic() {
        let r = std::panic::catch_unwind(|| super::chunk_md("hello", 0));
        assert!(r.is_ok(), "chunk_md(_, 0) panicked");
    }
}

/// Supports the *refutation* of finding F39 (errwise rejected it; the check
/// agrees). Passes: with the telegram chunk size, no part exceeds MAX_LEN.
#[cfg(test)]
mod errwise_f39_refutation {
    #[test]
    fn errwise_f39_refuted_md_chunks_never_exceed_telegram_max_len() {
        const MD_CHUNK: usize = 3300; // telegram.rs
        const MAX_LEN: usize = 4000; // telegram.rs
        let long_line = "x".repeat(20_000);
        let inputs = [
            long_line.clone(),
            format!("```\n{long_line}\n```"),
            format!("text\n```rust\n{}\n```\n{long_line}", "let a = 1;\n".repeat(900)),
            "ä".repeat(9_999),
        ];
        for text in &inputs {
            for part in super::chunk_md(text, MD_CHUNK) {
                assert!(part.chars().count() <= MAX_LEN, "part of {} chars", part.chars().count());
            }
        }
    }
}

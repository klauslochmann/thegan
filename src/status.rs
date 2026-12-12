//! Shared turn accounting, independent of the delivery channel.
//!
//! The Telegram service appends these footers to chat messages; the local CLI
//! prints the same numbers on stderr so stdout stays a clean answer stream.

// Without the `chat` feature there is no chat to format a footer for; the
// numbers themselves are still produced by the agent, so the formatters are
// inert rather than wrong.
#![cfg_attr(not(feature = "chat"), allow(dead_code))]

use std::env;

use crate::config::Config;

/// Error text when a turn is interrupted by the user.
pub(crate) const STOPPED: &str = "stopped by user";

/// The "Memory distilling finished" notice: the fact count, then the usage
/// footer on its own line.
pub(crate) fn distill_notice(facts: usize, footer: &str) -> String {
    format!("Memory distilling finished: {facts} fact(s) added.\n{footer}")
}

/// Plain-text status footer at the end of a turn: provider, model, context
/// fill, duration and cost. The cost is the provider's own figure, or a
/// `THEGAN_PRICE_*` fallback; when neither yields one it shows `n/a` (nothing
/// ran) or `unknown` (a real call with no reported price) rather than dropping
/// the field. No emoji.
pub(crate) fn status_footer(
    stats: &crate::agent::TurnStats,
    provider: &str,
    cfg: &Config,
) -> Option<String> {
    if status_disabled() {
        return None;
    }
    let budget = cfg.compact_threshold.max(1);
    let ratio = stats.context_tokens as f64 / budget as f64;
    let filled = (ratio * 10.0).round().clamp(0.0, 10.0) as usize;
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(10 - filled));
    let mut line = format!(
        "{} | [{}] {}/{} | {:.1}s | {} call{}",
        hostname(),
        bar,
        fmt_tokens(stats.context_tokens),
        fmt_tokens(budget),
        stats.elapsed_ms as f64 / 1000.0,
        stats.calls,
        if stats.calls == 1 { "" } else { "s" }
    );
    line.push_str(&cost_field(
        stats.cost_known.then_some(stats.cost),
        stats.prompt_tokens,
        stats.completion_tokens,
    ));
    if let Some(budget) = budget_field(cfg) {
        line.push_str(&budget);
    }
    Some(format!("{} {}\n{}", provider, stats.model, line))
}

/// Today's spend against `THEGAN_DAILY_BUDGET`, as a footer suffix. Absent
/// when no budget is configured — the footer never invents a limit.
fn budget_field(cfg: &Config) -> Option<String> {
    let budget = cfg.daily_budget?;
    let (today, unknown) = crate::cost::today(&cfg.memory.dir);
    let mut s = format!(
        " | today {}/{}",
        crate::cost::usd(today),
        crate::cost::usd(budget)
    );
    if today > budget {
        s.push_str(" OVER");
    }
    if unknown > 0 {
        s.push_str(" (+unpriced)");
    }
    Some(s)
}

/// Single-line footer for the interactive CLI. The Telegram service keeps the
/// two-line [`status_footer`]; a compact `·`-joined line keeps the terminal
/// readable next to a streamed answer.
pub(crate) fn cli_footer(
    stats: &crate::agent::TurnStats,
    provider: &str,
    cfg: &Config,
) -> Option<String> {
    if status_disabled() {
        return None;
    }
    let budget = cfg.compact_threshold.max(1);
    Some(format!(
        "{provider}/{} · {} · {}/{} · {:.1}s · {} call{} · {}",
        stats.model,
        hostname(),
        fmt_tokens(stats.context_tokens),
        fmt_tokens(budget),
        stats.elapsed_ms as f64 / 1000.0,
        stats.calls,
        if stats.calls == 1 { "" } else { "s" },
        cost_value(
            stats.cost_known.then_some(stats.cost),
            stats.prompt_tokens,
            stats.completion_tokens,
        ),
    ))
    .map(|line| match budget_field(cfg) {
        Some(b) => format!("{line}{b}"),
        None => line,
    })
}

/// Is the status footer switched off (`THEGAN_STATUS=off`)?
fn status_disabled() -> bool {
    matches!(
        env::var("THEGAN_STATUS").as_deref(),
        Ok("off") | Ok("0") | Ok("false") | Ok("no")
    )
}

/// Compact token counts: 812, 12.3k, 1.2m.
fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}m", n as f64 / 1_000_000.0),
    }
}

/// Cost field for a footer line. The figure is never guessed and never
/// silently dropped:
///
/// * the provider reported a cost -> `$0.0042` (a reported zero stays `$0.0000`);
/// * a call that used no tokens at all -> `n/a` (nothing was billable);
/// * a real call whose cost the provider did not report -> `unknown`.
///
/// An unpriced model can therefore never look free.
pub(crate) fn cost_field(cost: Option<f64>, prompt_tokens: u64, completion_tokens: u64) -> String {
    format!(" | {}", cost_value(cost, prompt_tokens, completion_tokens))
}

/// The cost value without the leading separator, so the CLI footer can join it
/// with `·` like the other fields. Same rules as [`cost_field`].
pub(crate) fn cost_value(cost: Option<f64>, prompt_tokens: u64, completion_tokens: u64) -> String {
    match cost {
        Some(c) if c >= 0.01 => format!("${c:.4}"),
        Some(c) if c > 0.0 => format!("${c:.6}"),
        Some(_) => "$0.0000".to_string(),
        None if prompt_tokens == 0 && completion_tokens == 0 => "n/a".to_string(),
        None => "unknown".to_string(),
    }
}

/// Short host name, for the footer.
pub(crate) fn hostname() -> String {
    #[cfg(unix)]
    if let Ok(s) = std::fs::read_to_string("/etc/hostname") {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    env::var("HOSTNAME")
        .or_else(|_| env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "host".to_string())
}

/// One-line accounting for a memory distillation call.
pub(crate) fn memory_footer(provider: &str, model: &str, usage: &crate::agent::Usage) -> String {
    compact_footer(provider, model, usage)
}

/// One-line accounting for any single model call the user did not see priced
/// elsewhere: provider, model, host, tokens and the charged amount. Same shape
/// as [`memory_footer`]; kept as its own name so the command that paid for the
/// call (`/jobs` descriptions, a curation run) can say so in front of it.
pub(crate) fn call_footer(provider: &str, model: &str, usage: &crate::agent::Usage) -> String {
    compact_footer(provider, model, usage)
}

/// One-line accounting for a compaction call: provider, model, host, tokens
/// and the amount the provider charged (sub-cent amounts with more digits).
fn compact_footer(provider: &str, model: &str, usage: &crate::agent::Usage) -> String {
    let mut line = format!(
        "{} {} {} | {} in / {} out",
        provider,
        model,
        hostname(),
        fmt_tokens(usage.prompt_tokens),
        fmt_tokens(usage.completion_tokens)
    );
    line.push_str(&cost_field(
        usage.cost,
        usage.prompt_tokens,
        usage.completion_tokens,
    ));
    line
}

/// Fold the usage of several background calls (a turn's automatic
/// distillations) into one footer's worth. The cost stays `None` if any billed
/// call left it unknown, so the footer never understates a mixed batch.
pub(crate) fn merge_usage<'a>(
    usages: impl Iterator<Item = &'a crate::agent::Usage>,
) -> crate::agent::Usage {
    let mut merged = crate::agent::Usage::default();
    let mut cost = 0.0f64;
    let mut cost_unknown = false;
    for u in usages {
        merged.prompt_tokens += u.prompt_tokens;
        merged.completion_tokens += u.completion_tokens;
        merged.total_tokens += u.total_tokens;
        if let Some(r) = u.reasoning_tokens {
            merged.reasoning_tokens = Some(merged.reasoning_tokens.unwrap_or(0) + r);
        }
        if u.total_tokens > 0 {
            match u.cost {
                Some(c) => cost += c,
                None => cost_unknown = true,
            }
        }
    }
    merged.cost = if cost_unknown { None } else { Some(cost) };
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_calls_report_zero_not_unknown() {
        // Nothing ran: the field does not apply — `n/a`, never `$0`.
        assert_eq!(cost_field(None, 0, 0), " | n/a");
        // Tokens ran but no price is known: visibly unknown, never 0.
        assert_eq!(cost_field(None, 120, 0), " | unknown");
        assert_eq!(cost_field(None, 0, 8), " | unknown");
        // A reported cost is shown as-is, including a reported zero.
        assert_eq!(cost_field(Some(0.0042), 10, 5), " | $0.004200");
        assert_eq!(cost_field(Some(0.0), 10, 5), " | $0.0000");
        assert_eq!(cost_field(Some(0.0177), 10, 5), " | $0.0177");
    }

    #[test]
    fn cost_field_is_never_silently_dropped() {
        // Unpriced provider with real usage: visible as unknown, not omitted.
        assert_eq!(cost_field(None, 100, 20), " | unknown");
        // No usage at all: not applicable, and never a made-up zero.
        assert_eq!(cost_field(None, 0, 0), " | n/a");
        // A reported zero stays a number.
        assert_eq!(cost_field(Some(0.0), 100, 20), " | $0.0000");
        // Sub-cent gets six decimals, a cent or more four.
        assert_eq!(cost_field(Some(0.0042), 100, 20), " | $0.004200");
        assert_eq!(cost_field(Some(0.0177), 100, 20), " | $0.0177");
    }
}

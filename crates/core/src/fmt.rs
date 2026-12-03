//! Describing core types as text.
//!
//! Not printing — nothing here touches a terminal, chooses a colour, or knows
//! where a line goes. It answers "what does this number say", which is a
//! property of the number, and it lives here so that two frontends cannot
//! disagree about what 62000 is called.
//!
//! The split the callers rely on:
//!
//! - [`step`] describes **one round trip** — a flow, printed once, kept.
//! - [`turn`] describes **a run of them** — the sum.
//! - A status line shows the current context level and explicit session totals.

use std::time::Duration;

use crate::item::{Cost, Usage};

/// `9600` → `9.6k`, `62000` → `62k`.
///
/// One decimal below ten units and none above it: past that the digit is noise
/// on a number nobody is auditing.
pub fn abbrev(n: u64) -> String {
    let (scale, unit) = match n {
        0..1_000 => return n.to_string(),
        1_000..1_000_000 => (1_000.0, "k"),
        _ => (1_000_000.0, "M"),
    };
    let v = n as f64 / scale;
    if v < 10.0 {
        format!("{v:.1}{unit}").replace(".0", "")
    } else {
        format!("{v:.0}{unit}")
    }
}

/// A scheduled retry is a notice, not model output or a terminal failure.
pub fn retry(attempt: u32, max_retries: u32, delay: Duration, error: &str) -> String {
    format!(
        "retry {attempt}/{max_retries} in {}: {error}",
        tool_duration(delay)
    )
}

/// Content-free progress for auxiliary transcript processing.
pub fn progress(purpose: &str, completed: usize, total: usize) -> String {
    let percent = (completed.min(total) as u128) * 100 / (total.max(1) as u128);
    format!("{purpose}: {percent}% ({completed}/{total} bytes)")
}

/// `340ms`, `2.1s`, `1m03s`.
///
/// Sub-second in milliseconds because that is the range where the difference is
/// felt; past a minute the tenths stop mattering and the minute does.
pub fn duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let secs = d.as_secs_f64();
    if secs < 60.0 {
        return format!("{secs:.1}s");
    }
    let whole = d.as_secs();
    format!("{}m{:02}s", whole / 60, whole % 60)
}

/// Compact tool runtime: `340ms`, `30s`, `1m30s`. Whole seconds are enough for
/// a settled call; milliseconds distinguish tools that finish in under a second.
pub fn tool_duration(d: Duration) -> String {
    match d.as_secs() {
        0 => format!("{}ms", d.as_millis()),
        secs @ 1..60 => format!("{secs}s"),
        secs => format!("{}m{:02}s", secs / 60, secs % 60),
    }
}

/// Overall request throughput, including reasoning output and all measured
/// request time (setup, waiting, retries and transport). Not generation speed.
///
/// TTFT is deliberately not subtracted: hidden reasoning can be generated before
/// the first received delta, and buffered delivery need not track generation.
pub fn tokens_per_second(output: u64, elapsed: Duration) -> Option<f64> {
    let secs = elapsed.as_secs_f64();
    (output > 0 && secs > 0.0).then(|| output as f64 / secs)
}

/// One provider round trip: what it cost, how long it took, how fast it went.
///
/// `in` is the whole prompt, and the cached and written parts sit beside it
/// rather than being subtracted from it — the interesting fact about a 62k
/// prompt is usually that 61k of it was free.
pub fn step(usage: &Usage, elapsed: Duration, ttft: Option<Duration>) -> String {
    let mut out = format!("{} in", abbrev(usage.input));
    if usage.cached_input > 0 {
        out.push_str(&format!(" · {} cached", abbrev(usage.cached_input)));
    }
    if usage.cache_write > 0 {
        out.push_str(&format!(" · {} written", abbrev(usage.cache_write)));
    }
    out.push_str(&format!(" · {} out", abbrev(usage.output)));
    if usage.reasoning > 0 {
        out.push_str(&format!(" ({} thinking)", abbrev(usage.reasoning)));
    }
    out.push_str(&format!(" · {}", duration(elapsed)));
    if let Some(t) = ttft {
        out.push_str(&format!(" · ttft {}", duration(t)));
    }
    if let Some(rate) = tokens_per_second(usage.output, elapsed) {
        out.push_str(&format!(" · {rate:.0} tok/s overall"));
    }
    out
}

/// A whole turn: how many round trips, and the sums.
///
/// No context size here. That is a level, it belongs on a status line, and
/// putting it in a total is how a 26-step turn came to report 712k of context.
pub fn turn(cost: &Cost) -> String {
    let mut input = format!("{} new", abbrev(cost.fresh_input));
    if cost.cached_input > 0 {
        input.push_str(&format!(" + {} cached", abbrev(cost.cached_input)));
    }
    if cost.cache_write > 0 {
        input.push_str(&format!(" + {} written", abbrev(cost.cache_write)));
    }
    format!(
        "{} {} · {input} · {} out",
        cost.steps,
        if cost.steps == 1 { "step" } else { "steps" },
        abbrev(cost.output),
    )
}

/// Tool arguments as `key=value` pairs: a string bare unless quoting is
/// needed to read it back, anything else as compact JSON, each value clipped.
pub fn arguments(fields: &serde_json::Map<String, serde_json::Value>) -> String {
    fields
        .iter()
        .map(|(key, value)| {
            let shown = match value {
                serde_json::Value::String(text)
                    if !text.is_empty()
                        && !text
                            .chars()
                            .any(|c| c.is_whitespace() || matches!(c, '"' | '=')) =>
                {
                    clip(text, 40)
                }
                value => clip(&value.to_string(), 40),
            };
            format!("{key}={shown}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn clip(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(chars).collect();
    out.push('…');
    out
}

/// Which of a script's itemized calls a view of `rows` shows, in call order:
/// up to `failures` failed calls wherever they are, then the earliest.
pub fn sample_calls(
    calls: &[crate::tool::ExecutionCall],
    rows: usize,
    failures: usize,
) -> Vec<usize> {
    let mut shown: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call.is_error)
        .map(|(index, _)| index)
        .take(failures.min(rows))
        .collect();
    for index in 0..calls.len() {
        if shown.len() >= rows {
            break;
        }
        if !shown.contains(&index) {
            shown.push(index);
        }
    }
    shown.sort_unstable();
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_read_as_pairs() {
        let fields = serde_json::json!({
            "a_date": "2026-10-16", "b_id": 7, "c_text": "two words", "d_flag": true,
            "e_list": [1, 2], "f_long": "x".repeat(50), "g_empty": "",
        });
        assert_eq!(
            arguments(fields.as_object().unwrap()),
            format!(
                "a_date=2026-10-16 b_id=7 c_text=\"two words\" d_flag=true e_list=[1,2] f_long={}… g_empty=\"\"",
                "x".repeat(40)
            )
        );
    }

    #[test]
    fn samples_keep_failures_in_view() {
        let call = |is_error| crate::tool::ExecutionCall {
            name: "t".into(),
            arguments: "{}".into(),
            result: String::new(),
            is_error,
            computer: None,
            elapsed_ms: None,
            images: 0,
        };
        let mut calls: Vec<_> = (0..20).map(|_| call(false)).collect();
        assert_eq!(sample_calls(&calls, 4, 2), [0, 1, 2, 3]);
        calls[9].is_error = true;
        calls[15].is_error = true;
        calls[17].is_error = true;
        assert_eq!(sample_calls(&calls, 4, 2), [0, 1, 9, 15]);
        assert_eq!(sample_calls(&calls[..3], 8, 3), [0, 1, 2]);
    }

    fn usage(input: u64, cached: u64, write: u64, output: u64) -> Usage {
        Usage {
            input,
            cached_input: cached,
            cache_write: write,
            output,
            reasoning: 0,
        }
    }

    #[test]
    fn abbreviates_above_a_thousand() {
        assert_eq!(abbrev(0), "0");
        assert_eq!(abbrev(999), "999");
        assert_eq!(abbrev(1_000), "1k");
        assert_eq!(abbrev(9_600), "9.6k");
        assert_eq!(abbrev(15_000), "15k");
        assert_eq!(abbrev(712_144), "712k");
        assert_eq!(abbrev(1_500_000), "1.5M");
    }

    #[test]
    fn durations_change_unit_where_the_difference_stops_mattering() {
        assert_eq!(duration(Duration::from_millis(340)), "340ms");
        assert_eq!(duration(Duration::from_millis(999)), "999ms");
        assert_eq!(duration(Duration::from_millis(2_140)), "2.1s");
        assert_eq!(duration(Duration::from_secs(63)), "1m03s");
        assert_eq!(duration(Duration::from_secs(600)), "10m00s");
    }

    #[test]
    fn tool_durations_use_compact_whole_seconds_and_minutes() {
        for (ms, expected) in [
            (0, "0ms"),
            (340, "340ms"),
            (999, "999ms"),
            (1_000, "1s"),
            (1_999, "1s"),
            (30_000, "30s"),
            (59_999, "59s"),
            (60_000, "1m00s"),
            (63_000, "1m03s"),
            (90_000, "1m30s"),
            (600_000, "10m00s"),
            (3_661_000, "61m01s"),
        ] {
            assert_eq!(tool_duration(Duration::from_millis(ms)), expected);
        }
    }

    #[test]
    fn a_step_reports_the_whole_prompt_not_the_uncached_part() {
        // 62k was sent. That 61k of it was free is a second fact, not a
        // correction to the first.
        let line = step(
            &usage(62_000, 61_000, 0, 340),
            Duration::from_millis(2_100),
            None,
        );
        assert_eq!(
            line,
            "62k in · 61k cached · 340 out · 2.1s · 162 tok/s overall"
        );
    }

    #[test]
    fn a_step_with_nothing_cached_says_so_by_omission() {
        let line = step(&usage(1_200, 0, 0, 340), Duration::from_millis(900), None);
        assert_eq!(line, "1.2k in · 340 out · 900ms · 378 tok/s overall");
    }

    #[test]
    fn cache_writes_get_their_own_term() {
        // The expensive ones. Folding them into `in` hides what a turn cost.
        let line = step(
            &usage(10_000, 6_000, 3_000, 100),
            Duration::from_secs(1),
            None,
        );
        assert_eq!(
            line,
            "10k in · 6k cached · 3k written · 100 out · 1.0s · 100 tok/s overall"
        );
    }

    #[test]
    fn thinking_is_shown_as_a_share_of_output() {
        let mut u = usage(500, 0, 0, 900);
        u.reasoning = 600;
        let line = step(&u, Duration::from_millis(500), None);
        assert_eq!(
            line,
            "500 in · 900 out (600 thinking) · 500ms · 1800 tok/s overall"
        );
    }

    #[test]
    fn a_step_reports_ttft_separately_from_overall_throughput() {
        let line = step(
            &usage(1_200, 0, 0, 340),
            Duration::from_millis(2_100),
            Some(Duration::from_millis(420)),
        );
        // All 340 tokens over the full 2.1s request, not the delta delivery window.
        assert_eq!(
            line,
            "1.2k in · 340 out · 2.1s · ttft 420ms · 162 tok/s overall"
        );
    }

    #[test]
    fn hidden_thinking_and_buffered_delivery_do_not_inflate_throughput() {
        let mut u = usage(161_000, 161_000, 0, 257);
        u.reasoning = 106;
        let elapsed = Duration::from_millis(10_500);
        // Reproduce the reported ~1434 tok/s: 257 / (10.5 - 10.320781).
        // Moving first delivery near completion must not compress the time in
        // which these output tokens (including hidden thinking) were produced.
        for ttft in [
            None,
            Some(Duration::ZERO),
            Some(Duration::from_micros(10_320_781)),
            Some(elapsed),
        ] {
            let line = step(&u, elapsed, ttft);
            assert!(line.ends_with(" · 24 tok/s overall"), "{line}");
            assert!(line.contains("257 out (106 thinking)"), "{line}");
            assert_eq!(line.contains("ttft"), ttft.is_some());
        }
        assert_eq!(tokens_per_second(257, elapsed), Some(257.0 / 10.5));
    }

    #[test]
    fn no_rate_is_claimed_without_a_measurement_to_base_it_on() {
        // Throughput needs positive output and elapsed time, but not TTFT.
        assert_eq!(tokens_per_second(0, Duration::from_secs(1)), None);
        assert_eq!(tokens_per_second(10, Duration::ZERO), None);
        for (output, elapsed) in [(0, Duration::from_secs(1)), (10, Duration::ZERO)] {
            let line = step(&usage(1_200, 0, 0, output), elapsed, None);
            assert!(!line.contains("tok/s"), "{line}");
            assert!(!line.contains("ttft"), "{line}");
        }
    }

    #[test]
    fn a_turn_sums_flows_and_names_no_context() {
        let mut cost = Cost::default();
        for s in 1..=26u64 {
            cost.record(usage(s * 2_400, s * 2_000, 0, 370));
        }

        let line = turn(&cost);
        assert!(line.starts_with("26 steps · "), "{line}");
        assert!(line.ends_with(" out"), "{line}");
        // The bug the type split exists to prevent: summed prompt sizes.
        assert!(!line.contains("712k"), "{line}");
        assert!(!line.contains("ctx"), "a level got into a total: {line}");
    }

    #[test]
    fn a_single_step_turn_is_singular() {
        // Callers suppress this one as redundant with the step line, but the
        // wording still has to be right where it is shown.
        let mut cost = Cost::default();
        cost.record(usage(65_500, 0, 0, 120));
        assert_eq!(turn(&cost), "1 step · 66k new · 120 out");
    }
}

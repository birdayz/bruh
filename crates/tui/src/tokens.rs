//! Token accounting as the terminal shows it (docs/specs/token-accounting.md):
//! the protocol's `StepUsage` per request and `Cost` for the session, both
//! as the host measured and summed them, and the lines that say so. A turn's
//! cost is what the session's grew by while it ran.

use std::time::Duration;

use bruh_core::fmt::{abbrev, duration, tokens_per_second};
use bruh_proto::pb;

/// The fresh part of a prompt: what was neither read from nor written to
/// the cache.
#[cfg(test)]
fn fresh_input(usage: &pb::StepUsage) -> u64 {
    usage
        .input
        .saturating_sub(usage.cached_input)
        .saturating_sub(usage.cache_write)
}

/// What `now` added to `base`: a turn's cost, from the session's before and
/// during it. The context is a level, so it is `now`'s.
pub fn since(now: &pb::Cost, base: &pb::Cost) -> pb::Cost {
    pb::Cost {
        steps: now.steps.saturating_sub(base.steps),
        fresh_input: now.fresh_input.saturating_sub(base.fresh_input),
        cached_input: now.cached_input.saturating_sub(base.cached_input),
        cache_write: now.cache_write.saturating_sub(base.cache_write),
        output: now.output.saturating_sub(base.output),
        context: now.context,
        ..Default::default()
    }
}

/// Add one main request, as core's `Cost::record` does: tests build the
/// host's sums with it.
#[cfg(test)]
pub fn record(cost: &mut pb::Cost, usage: &pb::StepUsage) {
    cost.steps += 1;
    cost.fresh_input = cost.fresh_input.saturating_add(fresh_input(usage));
    cost.cached_input = cost.cached_input.saturating_add(usage.cached_input);
    cost.cache_write = cost.cache_write.saturating_add(usage.cache_write);
    cost.output = cost.output.saturating_add(usage.output);
    cost.context = usage.input;
}

/// Add interceptor-owned work without replacing the conversation's context
/// level with the auxiliary prompt's unrelated size.
#[cfg(test)]
pub fn record_auxiliary(cost: &mut pb::Cost, usage: &pb::StepUsage) {
    let context = cost.context;
    record(cost, usage);
    cost.context = context;
}

/// Every whole prompt sent, cached and cache-write portions included.
pub fn input(cost: &pb::Cost) -> u64 {
    cost.fresh_input
        .saturating_add(cost.cached_input)
        .saturating_add(cost.cache_write)
}

/// A step's exact timing, where the host sends it: its throughput is
/// derived from these.
pub fn timing(usage: &pb::StepUsage) -> (Duration, Option<Duration>) {
    let elapsed = usage.elapsed_ns.map_or_else(
        || Duration::from_millis(usage.elapsed_ms),
        Duration::from_nanos,
    );
    let ttft = match (usage.ttft_ns, usage.ttft_ms) {
        (Some(ns), _) => Some(Duration::from_nanos(ns)),
        (None, ms) => ms.map(Duration::from_millis),
    };
    (elapsed, ttft)
}

/// One round trip, as `bruh_core::fmt::step` says it.
pub fn step(usage: &pb::StepUsage, elapsed: Duration, ttft: Option<Duration>) -> String {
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

/// A whole turn, as `bruh_core::fmt::turn` says it.
pub fn turn(cost: &pb::Cost) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, cached: u64, written: u64, output: u64, reasoning: u64) -> pb::StepUsage {
        pb::StepUsage {
            input,
            cached_input: cached,
            cache_write: written,
            output,
            reasoning,
            ..Default::default()
        }
    }

    /// The same sums and the same words as core's, which the plain renderer
    /// uses: the two must not drift.
    #[test]
    fn steps_and_turns_read_as_cores() {
        let cases = [
            usage(12_000, 0, 0, 300, 0),
            usage(65_432, 60_000, 1_200, 4_321, 1_000),
            usage(1, 0, 1, 0, 0),
        ];
        let mut ours = pb::Cost::default();
        let mut cores = bruh_core::Cost::default();
        for u in &cases {
            let core = bruh_core::Usage {
                input: u.input,
                cached_input: u.cached_input,
                cache_write: u.cache_write,
                output: u.output,
                reasoning: u.reasoning,
            };
            let elapsed = Duration::from_millis(2_345);
            let ttft = Some(Duration::from_millis(456));
            assert_eq!(
                step(u, elapsed, ttft),
                bruh_core::fmt::step(&core, elapsed, ttft)
            );
            record(&mut ours, u);
            cores.record(core);
            assert_eq!(turn(&ours), bruh_core::fmt::turn(&cores));
            assert_eq!(input(&ours), cores.input());
            assert_eq!(ours.context, cores.context);
        }
        record_auxiliary(&mut ours, &cases[0]);
        cores.record_auxiliary(bruh_core::Usage {
            input: 12_000,
            cached_input: 0,
            cache_write: 0,
            output: 300,
            reasoning: 0,
        });
        assert_eq!(ours.context, cores.context);
        assert_eq!(turn(&ours), bruh_core::fmt::turn(&cores));
    }

    /// An older host times a step in milliseconds only: those are read when
    /// the nanosecond fields are absent, and the nanoseconds win when both are.
    #[test]
    fn timing_falls_back_to_milliseconds_without_nanoseconds() {
        let older = pb::StepUsage {
            elapsed_ms: 55,
            ttft_ms: Some(20),
            ..Default::default()
        };
        assert_eq!(
            timing(&older),
            (Duration::from_millis(55), Some(Duration::from_millis(20)))
        );
        let untimed = pb::StepUsage {
            elapsed_ms: 55,
            ..Default::default()
        };
        assert_eq!(timing(&untimed), (Duration::from_millis(55), None));
        let exact = pb::StepUsage {
            elapsed_ms: 55,
            elapsed_ns: Some(55_123_456),
            ttft_ms: Some(20),
            ttft_ns: Some(20_000_001),
            ..Default::default()
        };
        assert_eq!(
            timing(&exact),
            (
                Duration::from_nanos(55_123_456),
                Some(Duration::from_nanos(20_000_001))
            )
        );
    }
}

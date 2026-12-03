//! Deterministic, best-effort virtio-balloon policy; no I/O or wall clock.
//!
//! Firecracker v1.17.0's GET /balloon/statistics exposes cached guest statistics
//! without a timestamp. Its successful response is NOT a freshness signal.
//! The adapter must pair device actual/target pages with a nonce-validated,
//! newly requested guest memory probe. `sample_started_at` is the host monotonic
//! request-start time, not its completion time; generations increase only for
//! validated replies. All times use one controller epoch. Clear observation
//! history after a lifecycle pause, retaining cooldown; never call this policy while lifecycle work owns the
//! guest. Initial device target is zero and deflate_on_oom must be enabled.
//!
//! Guest totals/availability are bytes; Firecracker device pages are 4096 bytes;
//! PATCH /balloon takes MiB. Ballooning does not make emergency deflation fit an
//! oversubscribed host: aggregate hard containment and headroom remain required.
use std::time::Duration;

const MIB: u64 = 1 << 20;
const PAGE: u64 = 4096;
const MINIMUM_GUEST: u64 = 128 * MIB;
const MINIMUM_HEADROOM: u64 = 256 * MIB;
const HYSTERESIS: u64 = 64 * MIB;
const MAX_INFLATION: u64 = 256 * MIB;
const MINIMUM_INTERVAL: Duration = Duration::from_secs(1);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(5);
const COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Config {
    /// Effective hard limit. The VM's configured RAM is rounded down to MiB.
    pub memory_limit_bytes: u64,
    /// Effective request, already defaulted by host admission. Zero is invalid.
    pub memory_request_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Observation {
    pub sample_generation: u64,
    pub sample_started_at: Duration,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub major_faults: u64,
    pub actual_pages: u32,
    pub target_pages: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct State {
    last_observation: Option<Observation>,
    last_now: Option<Duration>,
    last_inflation_at: Option<Duration>,
    cooldown_until: Duration,
    healthy_samples: u8,
}

impl State {
    /// Parking must not erase a recent pressure cooldown or the inflation rate
    /// limit. The adapter must still obtain new nonce-validated probes on resume.
    pub(super) fn reset_observations(&mut self) {
        self.last_observation = None;
        self.healthy_samples = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    InvalidConfig,
    MissingSample,
    InvalidSample,
    StaleSample,
    ReplayedSample,
    ClockRollback,
    Pressure,
    MajorFaults,
    CounterReset,
    AutonomousDeflation,
    MinimumFootprint,
    Cooldown,
    Settling,
    WarmingUp,
    Hysteresis,
    RateLimited,
    Inflate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Decision {
    pub next_state: State,
    /// None: leave the device untouched. Some(0): request complete deflation.
    /// The adapter must apply this while holding its lifecycle/controller gate.
    pub target_mib: Option<u32>,
    pub reason: Reason,
}

fn hold(state: State, reason: Reason) -> Decision {
    Decision {
        next_state: state,
        target_mib: None,
        reason,
    }
}

fn deflate(mut state: State, now: Duration, reason: Reason) -> Decision {
    state.healthy_samples = 0;
    state.cooldown_until = state.cooldown_until.max(now.saturating_add(COOLDOWN));
    Decision {
        next_state: state,
        target_mib: Some(0),
        reason,
    }
}

/// Calculate one decision from explicit inputs. Advance to `next_state` even
/// after a failed PATCH: it does not assume that requested changes took effect;
/// actual/target from the next device observation remain authoritative. A failed
/// or missing probe is None, never a zero-filled synthetic Observation.
///
/// Two healthy, settled, increasing probes are required. Inflation retains
/// max(256 MiB, 10% of usable RAM) plus a 64 MiB deadband, and is limited to
/// 256 MiB per second. Availability below headroom, major faults, counter resets,
/// autonomous deflation or unsafe telemetry request target zero and a 60-second
/// inflation cooldown. Deflation is deliberately not rate-limited.
pub(super) fn decide(
    config: Config,
    previous: &State,
    now: Duration,
    observation: Option<Observation>,
) -> Decision {
    let mut state = previous.clone();
    if previous.last_now.is_some_and(|last| now < last) {
        return deflate(state, now, Reason::ClockRollback);
    }
    state.last_now = Some(now);
    if config.memory_limit_bytes < MINIMUM_GUEST
        || config.memory_request_bytes == 0
        || config.memory_request_bytes > config.memory_limit_bytes
    {
        return deflate(state, now, Reason::InvalidConfig);
    }
    let limit = config.memory_limit_bytes / MIB * MIB;
    let floor = config.memory_request_bytes.max(MINIMUM_GUEST);
    let maximum_balloon = limit.saturating_sub(floor);
    let Some(sample) = observation else {
        return deflate(state, now, Reason::MissingSample);
    };
    let Some(age) = now.checked_sub(sample.sample_started_at) else {
        return deflate(state, now, Reason::InvalidSample);
    };
    if age > MAX_SAMPLE_AGE {
        return deflate(state, now, Reason::StaleSample);
    }
    if let Some(last) = previous.last_observation
        && (sample.sample_generation <= last.sample_generation
            || sample.sample_started_at <= last.sample_started_at)
    {
        return deflate(state, now, Reason::ReplayedSample);
    }
    let actual = u64::from(sample.actual_pages) * PAGE;
    let target = u64::from(sample.target_pages) * PAGE;
    if actual > limit
        || target > limit
        || sample.total_bytes == 0
        || sample.total_bytes > limit
        || sample.available_bytes > sample.total_bytes
        || sample.available_bytes > limit - actual
    {
        return deflate(state, now, Reason::InvalidSample);
    }
    // Store validated observations even when they report pressure or a counter
    // reset: later healthy samples must be able to establish a new baseline.
    state.last_observation = Some(sample);
    if let Some(last) = previous.last_observation {
        if sample.major_faults < last.major_faults {
            return deflate(state, now, Reason::CounterReset);
        }
        if sample.major_faults > last.major_faults {
            return deflate(state, now, Reason::MajorFaults);
        }
        // The guest's OOM path can return pages without lowering the device's
        // requested target. Do not fight it by immediately inflating again.
        // A decrease toward an explicitly lowered target is ordinary deflation.
        if sample.actual_pages < last.actual_pages && sample.target_pages >= last.actual_pages {
            return deflate(state, now, Reason::AutonomousDeflation);
        }
    }
    if actual > maximum_balloon || target > maximum_balloon {
        return deflate(state, now, Reason::MinimumFootprint);
    }
    let usable = limit - actual;
    let headroom = MINIMUM_HEADROOM.max(usable / 10).min(limit);
    if sample.available_bytes < headroom {
        return deflate(state, now, Reason::Pressure);
    }
    // A previous emergency PATCH may have failed. Until cooldown expires,
    // keep requesting zero if the device still has a nonzero target; do not
    // mistake its unchanged target for permission to resume inflation.
    if now < state.cooldown_until && target > 0 {
        state.healthy_samples = 0;
        return Decision {
            next_state: state,
            target_mib: Some(0),
            reason: Reason::Cooldown,
        };
    }
    if actual != target {
        state.healthy_samples = 0;
        return hold(state, Reason::Settling);
    }
    // A long gap cannot supply the first half of a two-sample health check.
    let consecutive = previous.last_observation.is_some_and(|last| {
        now.checked_sub(last.sample_started_at)
            .is_some_and(|age| age <= MAX_SAMPLE_AGE)
    });
    state.healthy_samples = if consecutive {
        previous.healthy_samples.saturating_add(1).min(2)
    } else {
        1
    };
    if now < state.cooldown_until {
        return hold(state, Reason::Cooldown);
    }
    if state.healthy_samples < 2 {
        return hold(state, Reason::WarmingUp);
    }
    if state
        .last_inflation_at
        .is_some_and(|last| now.saturating_sub(last) < MINIMUM_INTERVAL)
    {
        return hold(state, Reason::RateLimited);
    }
    let reclaimable = sample
        .available_bytes
        .saturating_sub(headroom)
        .saturating_sub(HYSTERESIS);
    let increment = reclaimable.min(MAX_INFLATION).min(maximum_balloon - actual);
    // Round the absolute target down, never taking more than the calculated
    // allowance, and do not claim progress for sub-MiB differences.
    let target_mib = (actual + increment) / MIB;
    if target_mib * MIB <= actual {
        return hold(state, Reason::Hysteresis);
    }
    let Ok(target_mib) = u32::try_from(target_mib) else {
        return deflate(state, now, Reason::InvalidConfig);
    };
    state.last_inflation_at = Some(now);
    state.healthy_samples = 0;
    Decision {
        next_state: state,
        target_mib: Some(target_mib),
        reason: Reason::Inflate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            memory_limit_bytes: 4 * 1024 * MIB,
            memory_request_bytes: 1024 * MIB,
        }
    }
    fn sample(generation: u64, second: u64) -> Observation {
        Observation {
            sample_generation: generation,
            sample_started_at: Duration::from_secs(second),
            total_bytes: config().memory_limit_bytes - 64 * MIB,
            available_bytes: 3 * 1024 * MIB,
            major_faults: 10,
            actual_pages: 0,
            target_pages: 0,
        }
    }
    fn step(state: &State, second: u64, sample: Observation) -> Decision {
        decide(config(), state, Duration::from_secs(second), Some(sample))
    }
    fn warmed() -> State {
        step(&State::default(), 0, sample(1, 0)).next_state
    }
    fn assert_deflates(decision: &Decision, reason: Reason, now: u64) {
        assert_eq!(decision.target_mib, Some(0));
        assert_eq!(decision.reason, reason);
        assert_eq!(decision.next_state.healthy_samples, 0);
        assert!(decision.next_state.cooldown_until >= Duration::from_secs(now + 60));
    }

    #[test]
    fn initial_device_waits_for_two_fresh_settled_samples() {
        let first = step(&State::default(), 0, sample(1, 0));
        assert_eq!(first.target_mib, None);
        assert_eq!(first.reason, Reason::WarmingUp);
        let second = step(&first.next_state, 1, sample(2, 1));
        assert_eq!(second.target_mib, Some(256));
        assert_eq!(second.reason, Reason::Inflate);
    }

    #[test]
    fn fresh_nonce_generations_not_stat_value_changes_establish_freshness() {
        let first = warmed();
        // Guest memory and fault values can stay identical indefinitely. Fresh
        // independently validated probes still count, unlike cached FC GETs.
        assert_eq!(step(&first, 1, sample(2, 1)).target_mib, Some(256));
        assert_deflates(&step(&first, 1, sample(1, 1)), Reason::ReplayedSample, 1);
        assert_deflates(&step(&first, 1, sample(2, 0)), Reason::ReplayedSample, 1);
    }

    #[test]
    fn missing_stale_future_and_malformed_data_never_inflate() {
        assert_deflates(
            &decide(config(), &warmed(), Duration::from_secs(1), None),
            Reason::MissingSample,
            1,
        );
        assert_deflates(&step(&warmed(), 7, sample(2, 1)), Reason::StaleSample, 7);
        assert_deflates(&step(&warmed(), 1, sample(2, 2)), Reason::InvalidSample, 1);
        for bad in [
            Observation {
                total_bytes: 0,
                ..sample(2, 1)
            },
            Observation {
                total_bytes: u64::MAX,
                ..sample(2, 1)
            },
            Observation {
                available_bytes: u64::MAX,
                ..sample(2, 1)
            },
            Observation {
                actual_pages: u32::MAX,
                ..sample(2, 1)
            },
            Observation {
                target_pages: u32::MAX,
                ..sample(2, 1)
            },
        ] {
            assert_deflates(&step(&warmed(), 1, bad), Reason::InvalidSample, 1);
        }
    }

    #[test]
    fn zero_available_is_pressure_not_a_healthy_zero_filled_sample() {
        assert_deflates(
            &step(
                &warmed(),
                1,
                Observation {
                    available_bytes: 0,
                    ..sample(2, 1)
                },
            ),
            Reason::Pressure,
            1,
        );
    }

    #[test]
    fn sample_age_boundary_and_long_gaps_require_new_health_baseline() {
        let boundary = step(&State::default(), 5, sample(1, 0));
        assert_eq!(boundary.reason, Reason::WarmingUp);
        let gap = step(&warmed(), 10, sample(2, 10));
        assert_eq!(gap.reason, Reason::WarmingUp);
        assert_eq!(gap.target_mib, None);
    }

    #[test]
    fn faults_reset_and_autonomous_deflation_back_off() {
        for (faults, reason) in [(11, Reason::MajorFaults), (9, Reason::CounterReset)] {
            assert_deflates(
                &step(
                    &warmed(),
                    1,
                    Observation {
                        major_faults: faults,
                        ..sample(2, 1)
                    },
                ),
                reason,
                1,
            );
        }
        let inflated = Observation {
            actual_pages: 256 * 256,
            target_pages: 256 * 256,
            ..sample(1, 0)
        };
        let first = step(&State::default(), 0, inflated);
        let returned = Observation {
            actual_pages: 128 * 256,
            ..inflated
        };
        assert_deflates(
            &step(
                &first.next_state,
                1,
                Observation {
                    sample_generation: 2,
                    sample_started_at: Duration::from_secs(1),
                    ..returned
                },
            ),
            Reason::AutonomousDeflation,
            1,
        );
        // Deflation toward a lower requested target is not autonomous OOM.
        let normal = step(
            &first.next_state,
            1,
            Observation {
                target_pages: 0,
                sample_generation: 2,
                sample_started_at: Duration::from_secs(1),
                ..returned
            },
        );
        assert_eq!(normal.reason, Reason::Settling);
    }

    #[test]
    fn cooldown_expiry_still_needs_two_recent_healthy_samples() {
        let failed = step(
            &warmed(),
            1,
            Observation {
                major_faults: 11,
                ..sample(2, 1)
            },
        );
        let healthy = |generation, second| Observation {
            major_faults: 11,
            ..sample(generation, second)
        };
        let cooling = step(&failed.next_state, 60, healthy(3, 60));
        assert_eq!(cooling.reason, Reason::Cooldown);
        let resumed = step(&cooling.next_state, 61, healthy(4, 61));
        assert_eq!(resumed.target_mib, Some(256));
        // Counter resets do not wedge the old counter baseline forever.
        let reset = step(
            &warmed(),
            1,
            Observation {
                major_faults: 0,
                ..sample(2, 1)
            },
        );
        let a = step(
            &reset.next_state,
            61,
            Observation {
                major_faults: 0,
                ..sample(3, 61)
            },
        );
        let b = step(
            &a.next_state,
            62,
            Observation {
                major_faults: 0,
                ..sample(4, 62)
            },
        );
        assert_eq!(b.target_mib, Some(256));
    }

    #[test]
    fn no_stacked_inflation_while_actual_has_not_reached_target() {
        let commanded = step(&warmed(), 1, sample(2, 1));
        let settling = step(
            &commanded.next_state,
            2,
            Observation {
                target_pages: 256 * 256,
                ..sample(3, 2)
            },
        );
        assert_eq!(settling.reason, Reason::Settling);
        assert_eq!(settling.target_mib, None);
        let settled = Observation {
            target_pages: 256 * 256,
            actual_pages: 256 * 256,
            ..sample(4, 3)
        };
        let first = step(&settling.next_state, 3, settled);
        assert_eq!(first.reason, Reason::WarmingUp);
        let second = step(
            &first.next_state,
            4,
            Observation {
                sample_generation: 5,
                sample_started_at: Duration::from_secs(4),
                ..settled
            },
        );
        assert_eq!(second.target_mib, Some(512));
    }

    #[test]
    fn maximum_rate_is_256_mib_per_second_even_with_fast_probes() {
        let commanded = step(&warmed(), 1, sample(2, 1));
        let at = |generation, millis| Observation {
            sample_generation: generation,
            sample_started_at: Duration::from_millis(millis),
            target_pages: 256 * 256,
            actual_pages: 256 * 256,
            ..sample(1, 0)
        };
        let first = decide(
            config(),
            &commanded.next_state,
            Duration::from_millis(1100),
            Some(at(3, 1100)),
        );
        let fast = decide(
            config(),
            &first.next_state,
            Duration::from_millis(1200),
            Some(at(4, 1200)),
        );
        assert_eq!(fast.reason, Reason::RateLimited);
        assert_eq!(fast.target_mib, None);
        let allowed = decide(
            config(),
            &fast.next_state,
            Duration::from_secs(2),
            Some(at(5, 2000)),
        );
        assert_eq!(allowed.target_mib, Some(512));
    }

    #[test]
    fn hysteresis_and_headroom_bound_reclamation() {
        let headroom = config().memory_limit_bytes / 10;
        let near = Observation {
            available_bytes: headroom + HYSTERESIS,
            ..sample(2, 1)
        };
        let held = step(&warmed(), 1, near);
        assert_eq!(held.reason, Reason::Hysteresis);
        let surplus = Observation {
            available_bytes: headroom + HYSTERESIS + 100 * MIB,
            ..sample(2, 1)
        };
        assert_eq!(step(&warmed(), 1, surplus).target_mib, Some(100));
        assert_deflates(
            &step(
                &warmed(),
                1,
                Observation {
                    available_bytes: headroom - 1,
                    ..sample(2, 1)
                },
            ),
            Reason::Pressure,
            1,
        );
    }

    #[test]
    fn request_and_minimum_guest_footprints_are_never_crossed() {
        for request in [
            1,
            MINIMUM_GUEST,
            1024 * MIB,
            4 * 1024 * MIB - 1,
            4 * 1024 * MIB,
        ] {
            let cfg = Config {
                memory_request_bytes: request,
                ..config()
            };
            let first = decide(cfg, &State::default(), Duration::ZERO, Some(sample(1, 0)));
            let next = decide(
                cfg,
                &first.next_state,
                Duration::from_secs(1),
                Some(sample(2, 1)),
            );
            if let Some(target) = next.target_mib {
                assert!(
                    u64::from(target) * MIB
                        <= cfg
                            .memory_limit_bytes
                            .saturating_sub(request.max(MINIMUM_GUEST))
                );
            }
        }
        let cfg = Config {
            memory_request_bytes: 3 * 1024 * MIB,
            ..config()
        };
        let excessive = Observation {
            actual_pages: 1280 * 256,
            target_pages: 1280 * 256,
            available_bytes: 1024 * MIB,
            ..sample(1, 0)
        };
        assert_deflates(
            &decide(cfg, &State::default(), Duration::ZERO, Some(excessive)),
            Reason::MinimumFootprint,
            0,
        );
    }

    #[test]
    fn invalid_configuration_and_clock_reversal_fail_safe() {
        for cfg in [
            Config {
                memory_limit_bytes: 0,
                ..config()
            },
            Config {
                memory_request_bytes: 0,
                ..config()
            },
            Config {
                memory_request_bytes: u64::MAX,
                ..config()
            },
        ] {
            assert_deflates(
                &decide(cfg, &State::default(), Duration::ZERO, Some(sample(1, 0))),
                Reason::InvalidConfig,
                0,
            );
        }
        let previous = step(&State::default(), 2, sample(1, 2)).next_state;
        assert_deflates(&step(&previous, 1, sample(2, 1)), Reason::ClockRollback, 1);
        let maximum = decide(config(), &State::default(), Duration::MAX, None);
        assert_eq!(maximum.target_mib, Some(0));
        assert_eq!(maximum.next_state.cooldown_until, Duration::MAX);
    }

    #[test]
    fn actual_pages_and_mib_are_not_interchangeable_and_round_down_safely() {
        let tiny_balloon = Observation {
            actual_pages: 1,
            target_pages: 1,
            ..sample(1, 0)
        };
        let first = step(&State::default(), 0, tiny_balloon);
        let second = step(
            &first.next_state,
            1,
            Observation {
                sample_generation: 2,
                sample_started_at: Duration::from_secs(1),
                ..tiny_balloon
            },
        );
        assert_eq!(second.target_mib, Some(256));
        assert!(u64::from(second.target_mib.unwrap()) * MIB - PAGE <= MAX_INFLATION);
    }

    #[test]
    fn parking_resets_health_without_erasing_pressure_cooldown() {
        let failed = step(
            &warmed(),
            1,
            Observation {
                available_bytes: 0,
                ..sample(2, 1)
            },
        );
        let mut parked = failed.next_state;
        parked.reset_observations();
        assert_eq!(parked.cooldown_until, Duration::from_secs(61));
        let first = step(&parked, 61, sample(3, 61));
        assert_eq!(first.reason, Reason::WarmingUp);
        let second = step(&first.next_state, 62, sample(4, 62));
        assert_eq!(second.target_mib, Some(256));
    }

    #[test]
    fn failed_deflation_is_retried_without_extending_a_healthy_cooldown() {
        let failed = step(
            &warmed(),
            1,
            Observation {
                available_bytes: 0,
                ..sample(2, 1)
            },
        );
        let observed = Observation {
            actual_pages: 256 * 256,
            target_pages: 256 * 256,
            ..sample(3, 2)
        };
        let retry = step(&failed.next_state, 2, observed);
        assert_eq!(retry.reason, Reason::Cooldown);
        assert_eq!(retry.target_mib, Some(0));
        assert_eq!(retry.next_state.cooldown_until, Duration::from_secs(61));
    }

    #[test]
    fn transitions_are_deterministic_and_do_not_mutate_previous_state() {
        let previous = warmed();
        let copy = previous.clone();
        let a = step(&previous, 1, sample(2, 1));
        let b = step(&previous, 1, sample(2, 1));
        assert_eq!(a, b);
        assert_eq!(previous, copy);
    }
}

//! A resize invalidates cells even when the dimensions change and change back.
//! Keep that fact outside the terminal reader and its coalesced readiness wakes.

use std::time::{Duration, Instant};

/// Do not repeatedly clear and rebuild an inline frame while the terminal is
/// still reflowing it. This gate never sleeps or owns the input reader.
#[derive(Default)]
pub(super) struct Quiet {
    observed: Option<((u16, u16), u64, Instant)>,
}

impl Quiet {
    pub fn ready(&mut self, size: (u16, u16), generation: u64, now: Instant) -> bool {
        match self.observed {
            Some((previous, epoch, since)) if previous == size && epoch == generation => {
                now.duration_since(since) >= Duration::from_millis(100)
            }
            _ => {
                self.observed = Some((size, generation, now));
                false
            }
        }
    }
}

#[cfg(unix)]
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

pub(super) struct Resizes {
    #[cfg(unix)]
    generation: Arc<AtomicU64>,
    #[cfg(unix)]
    signal: signal_hook::SigId,
}

impl Resizes {
    pub fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let generation = Arc::new(AtomicU64::new(0));
            let counter = generation.clone();
            // The handler does nothing but a lock-free atomic increment. The
            // registration owns its Arc until unregistered on drop.
            let signal = unsafe {
                signal_hook::low_level::register(signal_hook::consts::SIGWINCH, move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                })?
            };
            Ok(Self { generation, signal })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    pub fn generation(&self) -> u64 {
        #[cfg(unix)]
        {
            self.generation.load(Ordering::Relaxed)
        }
        #[cfg(not(unix))]
        {
            0
        }
    }
}

#[cfg(unix)]
impl Drop for Resizes {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.signal);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn every_signal_invalidates_each_live_screen_and_drop_unregisters_it() {
        let first = Resizes::new().unwrap();
        let second = Resizes::new().unwrap();
        let before = (first.generation(), second.generation());
        signal_hook::low_level::raise(signal_hook::consts::SIGWINCH).unwrap();
        assert!(first.generation() > before.0);
        assert!(second.generation() > before.1);
        let removed = first.generation.clone();
        drop(first);
        let before = (removed.load(Ordering::Relaxed), second.generation());
        signal_hook::low_level::raise(signal_hook::consts::SIGWINCH).unwrap();
        assert_eq!(removed.load(Ordering::Relaxed), before.0);
        assert!(second.generation() > before.1);
    }
}

#[cfg(test)]
mod quiet_tests {
    use super::*;

    #[test]
    fn recovery_needs_a_quiet_period_not_a_number_of_polls() {
        let mut quiet = Quiet::default();
        let now = Instant::now();
        for _ in 0..100 {
            assert!(!quiet.ready((80, 24), 1, now));
        }
        assert!(!quiet.ready((80, 24), 1, now + Duration::from_millis(99)));
        assert!(quiet.ready((80, 24), 1, now + Duration::from_millis(100)));
    }

    #[test]
    fn either_dimension_and_same_size_signal_bounces_restart_the_period() {
        let now = Instant::now();
        for (size, generation) in [((79, 24), 1), ((80, 23), 1), ((80, 24), 2)] {
            let mut quiet = Quiet::default();
            assert!(!quiet.ready((80, 24), 1, now));
            assert!(!quiet.ready(size, generation, now + Duration::from_millis(90)));
            assert!(!quiet.ready(size, generation, now + Duration::from_millis(189)));
            assert!(quiet.ready(size, generation, now + Duration::from_millis(190)));
        }
    }

    #[test]
    fn a_later_drag_cannot_reuse_an_earlier_quiet_period() {
        let mut quiet = Quiet::default();
        let now = Instant::now();
        assert!(!quiet.ready((80, 24), 1, now));
        assert!(quiet.ready((80, 24), 1, now + Duration::from_secs(1)));
        assert!(!quiet.ready((80, 24), 2, now + Duration::from_secs(2)));
    }
}

//! What a review cost: wall time since the plan, and the tokens its agents used. The Go
//! tool read the tokens from bruh's session journals; here the harness, which keeps that
//! accounting itself, hands them in as [`Usage`].

use serde::{Deserialize, Serialize};

use crate::gofmt;
use crate::model::Run;

/// The tokens and requests of a review's agents, from the harness's accounting: the
/// reviewers and verifier it started, and the calling script's agent from the plan on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Reviewer and verifier agents of this run.
    pub agents: i64,
    /// Some started agents' counters were unavailable. The counts below are
    /// then subtotals, not measurements of the whole review.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    /// Model requests.
    pub requests: i64,
    /// Every input token, cached ones included.
    pub input: i64,
    pub cached_input: i64,
    /// Input tokens written to the provider's cache (part of `input`).
    #[serde(default)]
    pub cache_write: i64,
    /// Output tokens, reasoning included.
    pub output: i64,
    /// When the review's work began (Unix seconds), if not when it was planned:
    /// a plan made earlier is executed later, and spend counts from execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

/// Spend as `report.json` records it and every rendering shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Spend {
    pub seconds: i64,
    /// False when accounting is absent or partial. Never display partial
    /// request or token counts as totals.
    pub measured: bool,
    pub agents: i64,
    pub requests: i64,
    pub input: i64,
    pub cached_input: i64,
    /// Input tokens written to the provider's cache (part of `input`); priced
    /// above fresh input by providers that charge for writes.
    #[serde(default)]
    pub cache_write: i64,
    pub output: i64,
}

impl Spend {
    /// The run's spend as of now: the time since the plan (or since `usage.since`), and
    /// `usage` if the harness gave it.
    pub fn measure(run: &Run, usage: Option<Usage>) -> Spend {
        let mut s = Spend::default();
        let since = usage.and_then(|u| u.since);
        if let Some(started) = since.or_else(|| gofmt::parse_rfc3339(&run.started)) {
            let (secs, nanos) = gofmt::now();
            // time.Since(started).Seconds(), truncated toward zero; a Duration saturates.
            let ns = (i128::from(secs) - i128::from(started)) * 1_000_000_000 + i128::from(nanos);
            let ns = ns.clamp(i128::from(i64::MIN), i128::from(i64::MAX));
            s.seconds = (ns / 1_000_000_000) as i64;
        }
        if let Some(u) = usage {
            s.measured = !u.incomplete;
            s.agents = u.agents;
            s.requests = u.requests;
            s.input = u.input;
            s.cached_input = u.cached_input;
            s.cache_write = u.cache_write;
            s.output = u.output;
        }
        s
    }
}

impl std::fmt::Display for Spend {
    /// The one-line summary every rendering shows.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let t = duration(self.seconds);
        if !self.measured {
            if self.agents == 0 {
                return write!(f, "{t} · tokens not measured (no bruh session journal)");
            }
            let unit = if self.agents == 1 { "agent" } else { "agents" };
            return write!(
                f,
                "{t} · {} {unit} · token and model call totals unavailable",
                self.agents
            );
        }
        let cached = if self.input > 0 {
            format!(", {}% cached", self.cached_input * 100 / self.input)
        } else {
            String::new()
        };
        write!(
            f,
            "{t} · {} tokens ({} input{cached}, {} output) · {} agents, {} model calls",
            tokens(self.input + self.output),
            tokens(self.input),
            tokens(self.output),
            self.agents,
            self.requests
        )
    }
}

fn duration(seconds: i64) -> String {
    if seconds < 60 {
        return format!("{seconds} s");
    }
    let minutes = (seconds + 30) / 60;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    format!("{} h {} min", minutes / 60, minutes % 60)
}

fn tokens(n: i64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{}k", (n + 500) / 1000)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A plan executed later counts from execution.
    #[test]
    fn spend_counts_from_since_when_given() {
        let run = Run {
            started: "0001-01-01T00:00:00Z".into(),
            ..Run::default()
        };
        let now = gofmt::now().0;
        let usage = Usage {
            since: Some(now - 90),
            input: 5,
            ..Usage::default()
        };
        let spend = Spend::measure(&run, Some(usage));
        assert!((90..95).contains(&spend.seconds), "{spend:?}");
        assert!(spend.measured && spend.input == 5);
    }

    // time.Since saturates at the largest Duration; so do the seconds here.
    #[test]
    fn elapsed_time_saturates() {
        let run = Run {
            started: "0001-01-01T00:00:00Z".into(),
            ..Run::default()
        };
        assert_eq!(Spend::measure(&run, None).seconds, 9_223_372_036);
    }
}

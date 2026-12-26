//! Provider-neutral retry policy. Providers classify errors; core owns replay,
//! backoff, cancellation, and the events frontends use to explain the wait.

use std::time::Duration;

use anyhow::{Result, ensure};
use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::event::{self, Event, EventTx};
use crate::provider::{Provider, Request, Response, ResponseFailure};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryPolicy {
    /// Retries after the original attempt, per transport stage. Zero disables
    /// all automatic replay, including a provider's optional fallback stage.
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 5,
            initial_backoff_ms: 200,
            max_backoff_ms: 30000,
        }
    }
}

impl RetryPolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_retries <= 100,
            "retry.max_retries must be at most 100"
        );
        ensure!(
            (1..=300000).contains(&self.max_backoff_ms),
            "retry.max_backoff_ms must be between 1 and 300000"
        );
        ensure!(
            (1..=self.max_backoff_ms).contains(&self.initial_backoff_ms),
            "retry.initial_backoff_ms must be positive and no larger than max_backoff_ms"
        );
        Ok(())
    }

    /// Retry only this provider request, never the agent loop or any tools.
    /// Failed text/reasoning is live presentation, not authoritative history.
    /// `output` may be closed for auxiliary work; notices still go to `events`.
    pub async fn stream(
        &self,
        provider: &dyn Provider,
        request: Request<'_>,
        output: &EventTx,
        events: &EventTx,
    ) -> Result<Response> {
        self.stream_observed(provider, request, output, events, || {})
            .await
            .map(|(response, _)| response)
            .map_err(|failure| failure.error)
    }

    /// Signal actual dispatch only after local validation, once per logical
    /// request (retries reuse its snapshot). No await separates the signal
    /// from polling the first provider attempt.
    pub(crate) async fn stream_observed(
        &self,
        provider: &dyn Provider,
        request: Request<'_>,
        output: &EventTx,
        events: &EventTx,
        dispatched: impl FnOnce() + Send,
    ) -> std::result::Result<(Response, Vec<Stretch>), AttemptFailure> {
        self.validate()?;
        provider.validate_output(&request.output)?;
        // Private auxiliary generations share notices, not the live draft.
        // Pin ownership once; a later receiver close cannot change the scope.
        let reset_output = !output.is_closed();
        dispatched();
        let started = tokio::time::Instant::now();
        let mut fallback = false;
        let mut retried = 0;
        let mut attempts = 0;
        let mut delay = self.initial_backoff_ms;
        loop {
            let prior_elapsed = started.elapsed();
            attempts += 1;
            let (result, committed, reasoned) =
                attempt(provider, request.clone(), output, fallback, started).await;
            match result {
                Err(error)
                    if !committed && !measured_failure(&error) && provider.is_retryable(&error) =>
                {
                    if retried < self.max_retries {
                        retried += 1;
                        let now = tokio::time::Instant::now();
                        let retry_at = provider
                            .retry_at(&error)
                            .unwrap_or_else(|| now + jittered_delay(delay, self.max_backoff_ms));
                        let _ = events.send(Event::Retry {
                            attempt: retried,
                            max_retries: self.max_retries,
                            delay: retry_at.saturating_duration_since(now),
                            error: crate::diagnostics::diagnostic_error(&error),
                            reset_output,
                        });
                        tokio::time::sleep_until(retry_at).await;
                        delay = delay.saturating_mul(2).min(self.max_backoff_ms);
                        continue;
                    }
                    if self.max_retries > 0
                        && !fallback
                        && let Some(description) = provider.retry_fallback(&error)
                    {
                        let _ = events.send(Event::Notice {
                            source: if reset_output {
                                "provider_retry"
                            } else {
                                "provider_retry_auxiliary"
                            }
                            .into(),
                            message: description.into(),
                        });
                        // Switching paths must not bypass a server deadline.
                        if let Some(retry_at) = provider.retry_at(&error) {
                            tokio::time::sleep_until(retry_at).await;
                        }
                        fallback = true;
                        retried = 0;
                        delay = self.initial_backoff_ms;
                        continue;
                    }
                    return Err(final_failure(error, attempts, prior_elapsed).into());
                }
                Err(error) => {
                    return Err(AttemptFailure {
                        error: final_failure(error, attempts, prior_elapsed),
                        committed,
                    });
                }
                Ok(mut response) => {
                    response.ttft = response.ttft.map(|ttft| ttft.saturating_add(prior_elapsed));
                    // One per stretch of reasoning, in order: each from the
                    // output before it (the logical request's start for the
                    // first, prior attempts included) to its last text.
                    let thinking = reasoned
                        .into_iter()
                        .map(|(from, to, text)| Stretch {
                            time: to.saturating_duration_since(from),
                            text,
                        })
                        .collect();
                    return Ok((response, thinking));
                }
            }
        }
    }
}

/// A failed sample and whether its provider reported committed activity.
#[derive(Debug)]
pub(crate) struct AttemptFailure {
    pub(crate) error: anyhow::Error,
    pub(crate) committed: bool,
}

impl From<anyhow::Error> for AttemptFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            committed: false,
        }
    }
}

/// One stretch of streamed reasoning: how long it took, from the output before
/// it, and the text it streamed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Stretch {
    pub(crate) time: Duration,
    pub(crate) text: String,
}

/// Each reasoning item's thinking time, in item order: the stretch whose
/// streamed text it is. Stretches and items do not correspond one to one: an
/// item may stream nothing (redacted thinking, a signature-only thought), and
/// two items with no text between them share one stretch. So an item is matched
/// by its text, not its position: it takes the time of the stretch its text
/// starts, and an item that starts no stretch, or follows another item inside
/// the same one, has none. A provider that gathers a response's reasoning into
/// one item (chat-completions wires) can cover several stretches with it; the
/// item then takes their summed time. When no item has a time, there are none:
/// the step measured nothing.
pub(crate) fn thinking_times(
    items: &[crate::Item],
    stretches: &[Stretch],
) -> Vec<Option<Duration>> {
    let mut times = Vec::new();
    let mut next = 0;
    // The current stretch's text that no item has taken yet.
    let mut open: Option<&str> = None;
    for item in items {
        let crate::Item::Reasoning { text, .. } = item else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            times.push(None);
            continue;
        }
        if let Some(rest) = open
            && let Some(after) = rest.trim_start().strip_prefix(text)
        {
            // Inside a stretch an earlier item already took the time of.
            open = (!after.trim().is_empty()).then_some(after);
            times.push(None);
            continue;
        }
        let found = stretches[next..]
            .iter()
            .position(|stretch| stretch.text.trim_start().starts_with(text))
            .map(|offset| next + offset);
        match found {
            Some(at) => {
                let after = &stretches[at].text.trim_start()[text.len()..];
                open = (!after.trim().is_empty()).then_some(after);
                next = at + 1;
                times.push(Some(stretches[at].time));
            }
            None => match covering(text, &stretches[next..]) {
                Some((count, time)) => {
                    open = None;
                    next += count;
                    times.push(Some(time));
                }
                None => times.push(None),
            },
        }
    }
    if times.iter().all(Option::is_none) {
        times.clear();
    }
    times
}

/// Finds the first run of two or more consecutive stretches whose texts
/// together make up `text`. Returns how far past `stretches[0]` the run ends
/// (skipped stretches included), and the run's summed time. One stretch alone
/// is the ordinary match.
fn covering(text: &str, stretches: &[Stretch]) -> Option<(usize, Duration)> {
    (0..stretches.len()).find_map(|first| {
        let mut rest = text;
        let mut time = Duration::ZERO;
        for (n, stretch) in stretches[first..].iter().enumerate() {
            let part = stretch.text.trim();
            rest = rest.strip_prefix(part)?.trim_start();
            time += stretch.time;
            if rest.is_empty() {
                return (n >= 1).then_some((first + n + 1, time));
            }
        }
        None
    })
}

pub(crate) fn jittered_delay(base_ms: u64, cap_ms: u64) -> Duration {
    let factor = rand::rng().random_range(0.9..1.1);
    Duration::from_millis(((base_ms as f64 * factor) as u64).min(cap_ms))
}

fn measured_failure(error: &anyhow::Error) -> bool {
    // Anyhow context payloads are downcastable through Error, but are not
    // necessarily exposed as their own std::error::Error source-chain node.
    error.downcast_ref::<ResponseFailure>().is_some()
        || error.chain().any(|cause| cause.is::<ResponseFailure>())
}

fn final_failure(
    mut error: anyhow::Error,
    attempts: u32,
    prior_elapsed: Duration,
) -> anyhow::Error {
    if attempts > 1 {
        if let Some(failure) = error.downcast_mut::<ResponseFailure>() {
            failure.include_retry_time(prior_elapsed);
        }
        error.context(format!("provider request failed after {attempts} attempts"))
    } else {
        error
    }
}

async fn attempt(
    provider: &dyn Provider,
    request: Request<'_>,
    output: &EventTx,
    fallback: bool,
    started: tokio::time::Instant,
) -> (
    Result<Response>,
    bool,
    Vec<(tokio::time::Instant, tokio::time::Instant, String)>,
) {
    if output.is_closed() {
        let result = if fallback {
            provider.stream_fallback(request, output).await
        } else {
            provider.stream(request, output).await
        };
        return (result, false, Vec::new());
    }
    let (tx, mut rx) = event::channel();
    let mut committed = false;
    // Each stretch of reasoning text, as far as anyone outside the provider
    // can tell: it starts where the output before it ended (the request's
    // start for the first) and ends at its last text. A model may think again
    // after writing, before a tool call; that is a stretch of its own.
    let mut reasoned: Vec<(tokio::time::Instant, tokio::time::Instant, String)> = Vec::new();
    let mut thinking = false;
    let mut since = started;
    let mut forward = |event: Event| {
        let now = tokio::time::Instant::now();
        match &event {
            Event::ReasoningDelta(text) if !text.is_empty() => {
                match reasoned.last_mut() {
                    Some((_, end, streamed)) if thinking => {
                        *end = now;
                        streamed.push_str(text);
                    }
                    _ => reasoned.push((since, now, text.clone())),
                }
                thinking = true;
            }
            Event::TextDelta(text) if !text.is_empty() => {
                thinking = false;
                since = now;
            }
            _ => {}
        }
        // Display-only text and reasoning may be abandoned behind a retry
        // boundary. A provider reporting committed items or tool activity is
        // outside the sampling contract; never replay those effects.
        let effect = matches!(
            event,
            Event::Item(_) | Event::ToolStart { .. } | Event::ToolEnd { .. }
        );
        committed |= effect;
        let _ = output.send(event);
    };
    let result = {
        let run = if fallback {
            provider.stream_fallback(request, &tx)
        } else {
            provider.stream(request, &tx)
        };
        tokio::pin!(run);
        loop {
            tokio::select! {
                biased;
                Some(event) = rx.recv() => forward(event),
                result = &mut run => break result,
            }
        }
    };
    // A provider may enqueue deltas and return an error in the same poll.
    while let Ok(event) = rx.try_recv() {
        forward(event);
    }
    (result, committed, reasoned)
}

#[cfg(test)]
mod tests;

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
    ) -> Result<(Response, Vec<Duration>)> {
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
                    return Err(final_failure(error, attempts, prior_elapsed));
                }
                Err(error) => return Err(final_failure(error, attempts, prior_elapsed)),
                Ok(mut response) => {
                    response.ttft = response.ttft.map(|ttft| ttft.saturating_add(prior_elapsed));
                    // One time per stretch of reasoning, in order: each from
                    // the output before it (the logical request's start for the
                    // first, prior attempts included) to its last text.
                    let thinking = reasoned
                        .into_iter()
                        .map(|(from, to)| to.saturating_duration_since(from))
                        .collect();
                    return Ok((response, thinking));
                }
            }
        }
    }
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
) -> (Result<Response>, bool, Vec<(tokio::time::Instant, tokio::time::Instant)>) {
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
    let mut reasoned: Vec<(tokio::time::Instant, tokio::time::Instant)> = Vec::new();
    let mut thinking = false;
    let mut since = started;
    let mut forward = |event: Event| {
        let now = tokio::time::Instant::now();
        match &event {
            Event::ReasoningDelta(text) if !text.is_empty() => {
                match reasoned.last_mut() {
                    Some((_, end)) if thinking => *end = now,
                    _ => reasoned.push((since, now)),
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
        committed |= output.send(event).is_ok() && effect;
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

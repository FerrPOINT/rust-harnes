//! The `llm-retry` recovery listener (`packages/llm/llm-retry`): the durable
//! series fold, and the `agent/request-error` waterfall participant that
//! schedules bounded (`normal`) or unbounded (`always`) retries.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use dsh_events::agent;
use dsh_llm::retry::{ResolvedRetryPolicy, RetryDecision};
use dsh_protocol::events::{LlmRetryData, LlmRetryStartedData, SessionEvent, SessionEventKind};
use dsh_protocol::ids::RetryId;

use crate::error::LoopError;
use crate::events::{AgentChannels, RequestErrorArgs, RetryRequest};

/// One recorded retry series of a `(provider, policyKey)` pair.
#[derive(Debug, Clone)]
pub struct RetrySeries {
    /// Number of retries the series already scheduled.
    pub retry: i64,
    /// Stable retry sequence id of the series.
    pub retry_id: RetryId,
}

/// Durable retry fold (`llmRetryProjectionDefinition`, `stateVersion` 1):
/// step boundaries and turn ends reset every series.
#[derive(Debug, Clone, Default)]
pub struct RetryFold {
    /// Series keyed by `(provider, policy_key)`.
    pub series: HashMap<(String, String), RetrySeries>,
}

impl RetryFold {
    /// Fold one committed event.
    pub fn apply(&mut self, event: &SessionEvent) {
        match &event.kind {
            SessionEventKind::StepStart(_) | SessionEventKind::TurnEnd(_) => {
                self.series.clear();
            }
            SessionEventKind::LlmRetry(data) => {
                let (provider, policy_key, retry, retry_id) = match data {
                    LlmRetryData::Normal {
                        provider,
                        policy_key,
                        retry,
                        retry_id,
                        ..
                    }
                    | LlmRetryData::Always {
                        provider,
                        policy_key,
                        retry,
                        retry_id,
                        ..
                    } => (provider, policy_key, *retry, retry_id.clone()),
                };
                self.series.insert(
                    (provider.clone(), policy_key.clone()),
                    RetrySeries { retry, retry_id },
                );
            }
            _ => {}
        }
    }
}

/// Randomness source for jitter, injectable for determinism.
pub type RandomSource = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Install the LLM retry recovery listener (`installLlmRetry` without the
/// plugin wrapper): the durable `llm/retry` / `llm/retry-started` writes and
/// the cancellable backoff wait.
pub fn install_llm_retry(channels: &AgentChannels, random: RandomSource) -> agent::Subscription {
    channels.request_error.on_fn(move |args, next| {
        let random = Arc::clone(&random);
        Box::pin(async move { recover(args, next, &random).await })
    })
}

async fn recover(
    args: &mut RequestErrorArgs,
    next: dsh_events::Next<'_, RequestErrorArgs, Option<RetryRequest>, LoopError>,
    random: &RandomSource,
) -> Result<Option<RetryRequest>, LoopError> {
    let Some(policy) = args.retry_policy.clone() else {
        return next.call(args).await;
    };
    // A cancelled (or disposed) activity never schedules.
    if args.signal.is_cancelled() {
        return Ok(None);
    }
    // `next` is single-use; the `always` policy consults it first.
    let mut next = Some(next);
    if matches!(policy, ResolvedRetryPolicy::Always { .. }) {
        // `always` settles downstream recovery first; a downstream retry wins.
        let downstream = match next.take() {
            Some(next) => next.call(args).await?,
            None => None,
        };
        if args.signal.is_cancelled() {
            return Ok(None);
        }
        if downstream.is_some() {
            return Ok(downstream);
        }
    }
    let policy_key = policy.policy_key();
    let previous = args.session.retry_series(&args.provider, &policy_key).await;
    let previous_retries = previous.as_ref().map(|(retry, _)| *retry).unwrap_or(0);
    let decision = policy.decide(&args.failure, previous_retries as u64, random());
    let RetryDecision::Retry { retry, delay } = decision else {
        return match next.take() {
            Some(next) => next.call(args).await,
            // The `always` policy already consumed the chain and retries
            // unconditionally, so this arm is unreachable in practice.
            None => Ok(None),
        };
    };
    let retry_id = previous
        .map(|(_, retry_id)| retry_id)
        .unwrap_or_else(|| RetryId::new(uuid::Uuid::new_v4().to_string()));
    backoff(args, &policy, retry_id, retry, delay).await
}

/// Append `llm/retry`, wait out the cancellable delay, then append
/// `llm/retry-started` (`backoff`).
async fn backoff(
    args: &mut RequestErrorArgs,
    policy: &ResolvedRetryPolicy,
    retry_id: RetryId,
    retry: u64,
    delay: Duration,
) -> Result<Option<RetryRequest>, LoopError> {
    let delay_ms = delay.as_secs_f64() * 1000.0;
    let data = match policy {
        ResolvedRetryPolicy::Normal { max_retries, .. } => LlmRetryData::Normal {
            retry_id: retry_id.clone(),
            turn: args.turn,
            step: args.step,
            provider: args.provider.clone(),
            policy_key: policy.policy_key(),
            retry: retry as i64,
            max_retries: *max_retries as i64,
            delay_ms,
            failure: args.failure.clone(),
        },
        ResolvedRetryPolicy::Always { .. } => LlmRetryData::Always {
            retry_id: retry_id.clone(),
            turn: args.turn,
            step: args.step,
            provider: args.provider.clone(),
            policy_key: policy.policy_key(),
            retry: retry as i64,
            delay_ms,
            failure: args.failure.clone(),
        },
    };
    args.session
        .append(SessionEventKind::LlmRetry(data), None, None)
        .await?;
    tokio::select! {
        () = tokio::time::sleep(delay) => {}
        () = args.signal.cancelled() => return Ok(None),
    }
    args.session
        .append(
            SessionEventKind::LlmRetryStarted(LlmRetryStartedData {
                retry_id,
                turn: args.turn,
                step: args.step,
                retry: retry as i64,
            }),
            None,
            None,
        )
        .await?;
    Ok(Some(RetryRequest))
}

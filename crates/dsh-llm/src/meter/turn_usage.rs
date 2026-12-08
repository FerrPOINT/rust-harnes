//! Exact per-turn token accounting folded from durable attempt lifecycle
//! events (`packages/llm/token-meter/src/turn-usage.ts`).
//!
//! No attempt is inferred from a usage sample. Any missing lifecycle boundary,
//! incomplete attempt usage, unsafe count, or contradictory exact total makes
//! the whole disclosure unavailable (`None`).

use dsh_protocol::events::{SessionEvent, SessionEventKind};
use dsh_protocol::message::{AssistantMessage, TokenUsage};

use crate::assistant_stream::stream_usage;

/// Largest accepted count (`Number.isSafeInteger`).
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// One provider/model route that contributed a billed request attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnTokenUsageRoute {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
}

/// Exact provider-reported token accounting for every attempt in one completed
/// turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnTokenUsage {
    /// Sum of uncached prompt input across all attempts.
    pub uncached_input_tokens: i64,
    /// Sum of output tokens across all attempts.
    pub output_tokens: i64,
    /// Exact aggregate prompt plus output total across all attempts.
    pub total_tokens: i64,
    /// Present only when every attempt reported the bucket.
    pub cache_read_tokens: Option<i64>,
    /// Present only when every attempt reported the bucket.
    pub cache_write_tokens: Option<i64>,
    /// Output subset, present only when every attempt reported it.
    pub reasoning_tokens: Option<i64>,
    /// Present only when every billed attempt has provider/model attribution.
    pub routes: Option<Vec<TurnTokenUsageRoute>>,
}

#[derive(Debug, Clone)]
struct NormalizedAttempt {
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    route: Option<TurnTokenUsageRoute>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettledBy {
    Message,
    Retry,
}

#[derive(Debug, Clone)]
enum AttemptState {
    Idle,
    Open {
        turn: i64,
        step: i64,
        sample: Option<TokenUsage>,
    },
    FinishClosed {
        turn: i64,
        step: i64,
    },
    Settled {
        turn: i64,
        step: i64,
        by: SettledBy,
    },
}

impl AttemptState {
    fn position(&self) -> Option<(i64, i64)> {
        match self {
            Self::Idle => None,
            Self::Open { turn, step, .. }
            | Self::FinishClosed { turn, step }
            | Self::Settled { turn, step, .. } => Some((*turn, *step)),
        }
    }
}

fn is_count(value: i64) -> bool {
    (0..=MAX_SAFE_INTEGER).contains(&value)
}

fn safe_sum(values: impl Iterator<Item = i64>) -> Option<i64> {
    let mut total = 0_i64;
    for value in values {
        total = total.checked_add(value)?;
        if !is_count(total) {
            return None;
        }
    }
    Some(total)
}

fn message_route(message: &AssistantMessage) -> Option<TurnTokenUsageRoute> {
    let provider = &message.source.provider;
    let model = &message.source.model;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(TurnTokenUsageRoute {
        provider: provider.clone(),
        model: model.clone(),
    })
}

fn normalize_usage(
    usage: &TokenUsage,
    route: Option<TurnTokenUsageRoute>,
) -> Option<NormalizedAttempt> {
    let input_tokens = usage.input_tokens;
    let output_tokens = usage.output_tokens;
    if !is_count(input_tokens) || !is_count(output_tokens) {
        return None;
    }
    if let Some(cache_read) = usage.cache_read_tokens
        && !is_count(cache_read)
    {
        return None;
    }
    if let Some(cache_write) = usage.cache_write_tokens
        && !is_count(cache_write)
    {
        return None;
    }
    if let Some(reasoning) = usage.reasoning_tokens
        && (!is_count(reasoning) || reasoning > output_tokens)
    {
        return None;
    }

    let known_prompt = safe_sum(
        [
            Some(input_tokens),
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        ]
        .into_iter()
        .flatten(),
    )?;

    let exact_total = match usage.total_tokens {
        Some(total) => {
            if !is_count(total) {
                return None;
            }
            let exact_prompt = total - output_tokens;
            if !is_count(exact_prompt) || exact_prompt < known_prompt {
                return None;
            }
            if let (Some(_), Some(_)) = (usage.cache_read_tokens, usage.cache_write_tokens)
                && exact_prompt != known_prompt
            {
                return None;
            }
            total
        }
        None => {
            usage.cache_read_tokens?;
            usage.cache_write_tokens?;
            safe_sum([known_prompt, output_tokens].into_iter())?
        }
    };

    Some(NormalizedAttempt {
        input_tokens,
        output_tokens,
        total_tokens: exact_total,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        route,
    })
}

fn aggregate_attempts(attempts: &[NormalizedAttempt]) -> Option<TurnTokenUsage> {
    if attempts.is_empty() {
        return None;
    }
    let input_tokens = safe_sum(attempts.iter().map(|attempt| attempt.input_tokens))?;
    let output_tokens = safe_sum(attempts.iter().map(|attempt| attempt.output_tokens))?;
    let total_tokens = safe_sum(attempts.iter().map(|attempt| attempt.total_tokens))?;

    let optional_sum = |pick: fn(&NormalizedAttempt) -> Option<i64>| -> Option<i64> {
        if attempts.iter().all(|attempt| pick(attempt).is_some()) {
            safe_sum(attempts.iter().filter_map(pick))
        } else {
            None
        }
    };
    let cache_read_tokens = optional_sum(|attempt| attempt.cache_read_tokens);
    let cache_write_tokens = optional_sum(|attempt| attempt.cache_write_tokens);
    let reasoning_tokens = optional_sum(|attempt| attempt.reasoning_tokens);

    let routes = if attempts.iter().all(|attempt| attempt.route.is_some()) {
        let mut unique: Vec<TurnTokenUsageRoute> = Vec::new();
        for route in attempts.iter().filter_map(|attempt| attempt.route.clone()) {
            if !unique.contains(&route) {
                unique.push(route);
            }
        }
        Some(unique)
    } else {
        None
    };

    Some(TurnTokenUsage {
        uncached_input_tokens: input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens,
        routes,
    })
}

/// Folds one complete turn's durable attempt lifecycle into exact token
/// accounting (`deriveTurnTokenUsage`).
///
/// `events` are the turn-local durable events from `turn/start` through
/// `turn/end`. Returns the exact aggregate usage, or `None` when it cannot be
/// proven.
pub fn derive_turn_token_usage(events: &[SessionEvent]) -> Option<TurnTokenUsage> {
    let mut state = AttemptState::Idle;
    let mut attempts: Vec<NormalizedAttempt> = Vec::new();
    let mut turn: Option<i64> = None;
    let mut saw_end = false;
    let mut invalid = false;

    // Closes the open attempt into `attempts`; false when no sample exists.
    macro_rules! close_open {
        ($state:expr, $route:expr) => {{
            let closed = match &$state {
                AttemptState::Open {
                    sample: Some(sample),
                    ..
                } => normalize_usage(sample, $route),
                _ => None,
            };
            match closed {
                Some(attempt) => {
                    attempts.push(attempt);
                    true
                }
                None => false,
            }
        }};
    }

    for event in events {
        if invalid {
            break;
        }
        match &event.kind {
            SessionEventKind::TurnStart(data) => {
                if turn.is_some() || !matches!(state, AttemptState::Idle) {
                    invalid = true;
                } else {
                    turn = Some(data.turn);
                }
            }
            SessionEventKind::TurnEnd(data) => {
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                if data.turn != current || !matches!(state, AttemptState::Idle) || saw_end {
                    invalid = true;
                } else {
                    saw_end = true;
                }
            }
            SessionEventKind::StepStart(data) => {
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                if saw_end || data.turn != current || !matches!(state, AttemptState::Idle) {
                    invalid = true;
                } else {
                    state = AttemptState::Open {
                        turn: data.turn,
                        step: data.step,
                        sample: None,
                    };
                }
            }
            SessionEventKind::LlmRetryStarted(data) => {
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                match state {
                    AttemptState::Settled {
                        turn: t,
                        step: s,
                        by: SettledBy::Retry,
                    } if Some(current) == turn && t == data.turn && s == data.step && !saw_end => {
                        state = AttemptState::Open {
                            turn: data.turn,
                            step: data.step,
                            sample: None,
                        };
                    }
                    _ => invalid = true,
                }
                if invalid {
                    continue;
                }
            }
            SessionEventKind::AssistantAttempt(data) => {
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                let same = state.position() == Some((data.turn, data.step));
                if saw_end
                    || data.turn != current
                    || !matches!(state, AttemptState::Open { .. })
                    || !same
                {
                    invalid = true;
                    continue;
                }
                let sample = stream_usage(&data.stream).or_else(|| match &state {
                    AttemptState::Open { sample, .. } => sample.clone(),
                    _ => None,
                });
                state = AttemptState::Open {
                    turn: data.turn,
                    step: data.step,
                    sample,
                };
                if !close_open!(state, None) {
                    invalid = true;
                } else {
                    state = AttemptState::FinishClosed {
                        turn: data.turn,
                        step: data.step,
                    };
                }
            }
            SessionEventKind::AssistantMessage(data) => {
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                let same = state.position() == Some((data.turn, data.step));
                if saw_end
                    || data.turn != current
                    || !matches!(state, AttemptState::Open { .. })
                    || !same
                {
                    invalid = true;
                    continue;
                }
                let sample = data.usage.clone().or_else(|| stream_usage(&data.stream));
                if let Some(sample) = sample {
                    state = AttemptState::Open {
                        turn: data.turn,
                        step: data.step,
                        sample: Some(sample),
                    };
                }
                if !close_open!(state, message_route(&data.message)) {
                    invalid = true;
                } else {
                    state = AttemptState::Settled {
                        turn: data.turn,
                        step: data.step,
                        by: SettledBy::Message,
                    };
                }
            }
            SessionEventKind::LlmRetry(data) => {
                let (data_turn, data_step) = match data {
                    dsh_protocol::events::LlmRetryData::Normal { turn, step, .. }
                    | dsh_protocol::events::LlmRetryData::Always { turn, step, .. } => {
                        (*turn, *step)
                    }
                };
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                let same = state.position() == Some((data_turn, data_step));
                if saw_end || data_turn != current || matches!(state, AttemptState::Idle) || !same {
                    invalid = true;
                    continue;
                }
                let ok = match &state {
                    AttemptState::Open { .. } => close_open!(state, None),
                    AttemptState::FinishClosed { .. } => true,
                    _ => false,
                };
                if !ok {
                    invalid = true;
                } else {
                    state = AttemptState::Settled {
                        turn: data_turn,
                        step: data_step,
                        by: SettledBy::Retry,
                    };
                }
            }
            SessionEventKind::StepEnd(data) => {
                let Some(current) = turn else {
                    invalid = true;
                    break;
                };
                let same = state.position() == Some((data.turn, data.step));
                if saw_end || data.turn != current || matches!(state, AttemptState::Idle) || !same {
                    invalid = true;
                    continue;
                }
                if matches!(state, AttemptState::Open { .. }) && !close_open!(state, None) {
                    invalid = true;
                }
                if !invalid {
                    state = AttemptState::Idle;
                }
            }
            _ => {}
        }
    }

    if invalid || !saw_end || !matches!(state, AttemptState::Idle) {
        return None;
    }
    aggregate_attempts(&attempts)
}

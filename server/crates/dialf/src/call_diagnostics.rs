//! Job-scoped call observations, recorded at frame receipt rather than at the wait poll.

use std::collections::VecDeque;
use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use serde::Serialize;

use crate::protocol::{CallState, Direction};
use crate::registry::CallInfo;

const MAX_TRANSITIONS: usize = 16;

#[derive(Debug, Clone, Serialize)]
struct Timing {
    utc: String,
    elapsed_ms: u64,
}

impl Timing {
    fn since(started: Instant) -> Self {
        Self {
            utc: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            elapsed_ms: started.elapsed().as_millis() as u64,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Transition {
    state: CallState,
    #[serde(skip_serializing_if = "Option::is_none")]
    disconnect_cause: Option<i32>,
    #[serde(flatten)]
    timing: Timing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnswerFailure {
    Disconnected,
    PhoneConnectionLost,
    Cancelled,
    AnswerTimeout,
}

impl AnswerFailure {
    fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::PhoneConnectionLost => "phone_connection_lost",
            Self::Cancelled => "cancelled",
            Self::AnswerTimeout => "answer_timeout",
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct CallDiagnostics {
    reason: AnswerFailure,
    job_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(flatten)]
    timing: Timing,
    transitions: VecDeque<Transition>,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct AnswerWaitError {
    message: String,
    pub(crate) diagnostics: CallDiagnostics,
}

impl AnswerWaitError {
    pub(crate) fn log(&self) {
        let d = &self.diagnostics;
        let disconnect_cause = d
            .transitions
            .back()
            .and_then(|event| event.disconnect_cause);
        tracing::warn!(
            target: "job",
            job_name = %d.job_name,
            call_id = d.call_id.as_deref(),
            reason = d.reason.as_str(),
            disconnect_cause,
            utc = %d.timing.utc,
            elapsed_ms = d.timing.elapsed_ms,
            error = %self,
            "call answer wait failed"
        );
    }
}

#[derive(Debug)]
pub(crate) struct JobCallTrace {
    device_id: String,
    job_name: String,
    started: Instant,
    call_id: Option<String>,
    /// A new outbound leg can't be the call that was already on the device before dial.
    exclude_call_id: Option<String>,
    outgoing: bool,
    transitions: VecDeque<Transition>,
    was_active: bool,
    pub(crate) connection_lost: bool,
}

impl JobCallTrace {
    pub(crate) fn new(
        device_id: &str,
        job_name: &str,
        started: Instant,
        outgoing: bool,
        current: Option<&CallInfo>,
    ) -> Self {
        let mut trace = Self {
            device_id: device_id.to_owned(),
            job_name: job_name.to_owned(),
            started,
            call_id: None,
            exclude_call_id: None,
            outgoing,
            transitions: VecDeque::new(),
            was_active: false,
            connection_lost: false,
        };
        if let Some(call) = current {
            if outgoing {
                trace.exclude_call_id = Some(call.call_id.clone());
            } else {
                trace.record(device_id, call, None);
            }
        }
        trace
    }

    // Android generates ac-<sequence>. Leave oversized or malformed IDs out of diagnostics.
    fn diagnostic_call_id(&self) -> Option<&str> {
        self.call_id.as_deref().filter(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
    }

    pub(crate) fn state(&self) -> Option<CallState> {
        self.transitions.back().map(|event| event.state)
    }

    pub(crate) fn record(&mut self, device_id: &str, call: &CallInfo, cause: Option<i32>) {
        if self.device_id != device_id
            || self.exclude_call_id.as_ref() == Some(&call.call_id)
            || self.call_id.as_ref().is_some_and(|id| *id != call.call_id)
            || (self.outgoing && self.call_id.is_none() && call.direction != Direction::Out)
        {
            return;
        }
        let state = call.state;
        if self.state() == Some(CallState::Ended) && state != CallState::Ended {
            return;
        }
        self.call_id.get_or_insert_with(|| call.call_id.clone());
        self.connection_lost = false;
        self.was_active |= state == CallState::Active;
        let cause = if state == CallState::Ended {
            cause
        } else {
            None
        };
        if let Some(last) = self
            .transitions
            .back_mut()
            .filter(|last| last.state == state)
        {
            // onCallRemoved can repeat Ended, sometimes with a cause the first report lacked.
            if cause.is_none() || cause == last.disconnect_cause {
                return;
            }
            last.disconnect_cause = cause;
        }
        let timing = Timing::since(self.started);
        if self.state() != Some(state) {
            if self.transitions.len() == MAX_TRANSITIONS {
                self.transitions.pop_front();
            }
            self.transitions.push_back(Transition {
                state,
                disconnect_cause: cause,
                timing: timing.clone(),
            });
        }
        tracing::info!(target: "job", job_name = %self.job_name,
            call_id = self.diagnostic_call_id().unwrap_or(""), ?state, disconnect_cause = ?cause,
            utc = %timing.utc, elapsed_ms = timing.elapsed_ms, "call state");
    }

    pub(crate) fn disconnected(&mut self, device_id: &str) {
        if self.device_id != device_id
            || self.state() == Some(CallState::Ended)
            || self.connection_lost
        {
            return;
        }
        self.connection_lost = true;
        let timing = Timing::since(self.started);
        tracing::info!(target: "job", job_name = %self.job_name,
            call_id = self.diagnostic_call_id().unwrap_or(""),
            utc = %timing.utc, elapsed_ms = timing.elapsed_ms, "phone connection lost");
    }

    pub(crate) fn wait_failed(&self, reason: AnswerFailure, timeout_ms: u64) -> AnswerWaitError {
        let timing = Timing::since(self.started);
        let call_id = self.diagnostic_call_id();
        let message = match reason {
            AnswerFailure::Disconnected => {
                let message = if self.was_active {
                    "call was briefly answered and ended before the job could continue"
                } else {
                    "call ended before it was answered"
                };
                match self
                    .transitions
                    .back()
                    .and_then(|event| event.disconnect_cause)
                {
                    Some(code) => format!("{message} (Android Telecom disconnect cause {code})"),
                    None => message.to_owned(),
                }
            }
            AnswerFailure::PhoneConnectionLost => {
                "lost phone connection while waiting for the call to be answered".to_owned()
            }
            AnswerFailure::Cancelled => {
                "cancelled while waiting for the call to be answered".to_owned()
            }
            AnswerFailure::AnswerTimeout => format!("call not answered within {timeout_ms}ms"),
        };
        AnswerWaitError {
            message,
            diagnostics: CallDiagnostics {
                reason,
                job_name: self.job_name.clone(),
                call_id: call_id.map(str::to_owned),
                timing,
                transitions: self.transitions.clone(),
            },
        }
    }
}

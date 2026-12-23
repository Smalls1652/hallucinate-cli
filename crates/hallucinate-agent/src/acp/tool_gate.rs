//! ACP tool authorization gate backed by `session/request_permission`.
//!
//! One gate is installed per prompt turn. Every registered tool call is
//! announced as `pending`, then the client is asked for a single-use
//! decision. Only the exact offered `allow_once` option proceeds; every
//! other outcome — rejection, an unknown option ID, a cancelled outcome, a
//! peer error, a timeout, or a turn cancellation — denies the call.
//! Approvals are never cached across calls.
//!
//! Status messages and the denied tool result are fixed text: raw tool
//! output and raw errors never appear in them.

use std::{sync::Mutex, time::Duration};

use agent_client_protocol::{
    Client,
    Error,
    v1::{
        ConnectionTo,
        schema::{
            PermissionOption,
            PermissionOptionId,
            PermissionOptionKind,
            RequestPermissionOutcome,
            RequestPermissionRequest,
            SessionId,
            SessionNotification,
            SessionUpdate,
            ToolCall,
            ToolCallId,
            ToolCallStatus,
            ToolCallUpdate,
            ToolCallUpdateFields,
        },
    },
};
use futures::future::BoxFuture;
use serde_json::Value;
use uuid::Uuid;

use crate::agent::{
    runtime::{AgentError, ToolGate, ToolGateDecision},
    types::AgentCancellation,
};

/// How long the gate waits for a client's permission decision before
/// denying the call.
#[cfg(not(test))]
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Test builds inject a short deadline so the timeout stays observable.
#[cfg(test)]
const PERMISSION_TIMEOUT: Duration = Duration::from_millis(100);

/// Fixed option ID of the single-use allow option offered to the client.
const ALLOW_ONCE_ID: &str = "allow_once";

/// Fixed option ID of the single-use reject option offered to the client.
const REJECT_ONCE_ID: &str = "reject_once";

/// A tool authorization gate that asks the ACP client once per tool call.
pub(crate) struct AcpToolGate {
    /// The connection used to notify and ask the client.
    connection: ConnectionTo<Client>,

    /// The session the prompt turn belongs to.
    session_id: SessionId,

    /// The turn's cancellation handle. Cancellation takes precedence in
    /// every wait this gate performs.
    cancellation: AgentCancellation,

    /// Announced calls without a terminal status, in allocation order.
    open_calls: Mutex<Vec<ToolCallId>>,

    /// First update enqueue failure, propagated by turn finalization.
    transport_error: Mutex<Option<Error>>,
}

impl AcpToolGate {
    /// Create a gate for one prompt turn of one session.
    pub(crate) fn new(
        connection: ConnectionTo<Client>,
        session_id: SessionId,
        cancellation: AgentCancellation,
    ) -> Self {
        Self {
            connection,
            session_id,
            cancellation,
            open_calls: Mutex::new(Vec::new()),
            transport_error: Mutex::new(None),
        }
    }

    /// Announce a known tool call as pending and record it as open.
    ///
    /// The registered name and arguments appear only in the permission request.
    fn announce_pending(
        &self,
        tool_call_id: &ToolCallId,
    ) -> Result<(), Error> {
        let update = SessionUpdate::ToolCall(
            ToolCall::new(tool_call_id.clone(), "Tool call").status(ToolCallStatus::Pending),
        );

        self.send_update(update)?;

        self.open_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(tool_call_id.clone());

        Ok(())
    }

    /// Send one status update for an announced call.
    fn send_status(
        &self,
        tool_call_id: &ToolCallId,
        status: ToolCallStatus,
    ) -> Result<(), Error> {
        let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            tool_call_id.clone(),
            ToolCallUpdateFields::new().status(status),
        ));

        self.send_update(update)
    }

    /// Record notification failures so the turn cannot recycle the session.
    fn send_update(
        &self,
        update: SessionUpdate,
    ) -> Result<(), Error> {
        let mut transport_error = self
            .transport_error
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(error) = transport_error.as_ref() {
            return Err(error.clone());
        }

        self.connection
            .send_notification(SessionNotification::new(self.session_id.clone(), update))
            .inspect_err(|error| *transport_error = Some(error.clone()))
    }

    /// Mark a call terminal, dropping it from the open set.
    fn close_call(
        &self,
        tool_call_id: &ToolCallId,
    ) {
        self.open_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|open| open != tool_call_id);
    }

    /// Build the fixed single-use permission options.
    fn permission_options() -> Vec<PermissionOption> {
        vec![
            PermissionOption::new(
                PermissionOptionId::new(ALLOW_ONCE_ID),
                "Allow once",
                PermissionOptionKind::AllowOnce,
            ),
            PermissionOption::new(
                PermissionOptionId::new(REJECT_ONCE_ID),
                "Reject once",
                PermissionOptionKind::RejectOnce,
            ),
        ]
    }
}

impl ToolGate for AcpToolGate {
    fn authorize<'a>(
        &'a self,
        tool_name: &'a str,
        arguments: &'a Value,
    ) -> BoxFuture<'a, ToolGateDecision> {
        Box::pin(async move {
            // The permission request carries the exact effective arguments,
            // which must be a JSON object. Anything else cannot be presented
            // and must not execute.
            if !arguments.is_object() {
                return ToolGateDecision::Failed;
            }

            let tool_call_id = ToolCallId::new(Uuid::new_v4().to_string());

            if self.cancellation.is_cancelled() {
                return ToolGateDecision::Denied;
            }

            if self.announce_pending(&tool_call_id).is_err() {
                return ToolGateDecision::Failed;
            }

            // Only the exact offered allow_once ID proceeds.
            let allow_once = PermissionOptionId::new(ALLOW_ONCE_ID);

            let tool_call = ToolCallUpdate::new(
                tool_call_id.clone(),
                ToolCallUpdateFields::new()
                    .name(tool_name.to_string())
                    .raw_input(arguments.clone()),
            );

            let request = RequestPermissionRequest::new(
                self.session_id.clone(),
                tool_call,
                Self::permission_options(),
            );

            // Publication and transport errors surface through the response
            // future below; a dead wire denies and then fails on status.
            let sent = self.connection.send_request(request);

            // Cancellation is selected first; dropping the wait never
            // executes a late approval. A timeout denies like a rejection.
            let approved = tokio::select! {
                biased;

                _ = self.cancellation.cancelled() => {
                    tracing::debug!("permission wait cancelled; denying call");
                    false
                },

                result = sent.block_task() => match result {
                    Ok(response) => matches!(
                        response.outcome,
                        RequestPermissionOutcome::Selected(selected)
                            if selected.option_id == allow_once
                    ),
                    Err(_) => false,
                },

                _ = tokio::time::sleep(PERMISSION_TIMEOUT) => {
                    tracing::debug!("permission wait timed out; denying call");
                    false
                },
            };

            let approved = approved && !self.cancellation.is_cancelled();
            let status = if approved {
                ToolCallStatus::InProgress
            } else {
                ToolCallStatus::Failed
            };

            if self.send_status(&tool_call_id, status).is_err() {
                return ToolGateDecision::Failed;
            }

            if approved {
                ToolGateDecision::Allowed {
                    tool_call_id: tool_call_id.to_string(),
                }
            } else {
                self.close_call(&tool_call_id);
                ToolGateDecision::Denied
            }
        })
    }

    fn complete<'a>(
        &'a self,
        tool_call_id: &'a str,
        is_error: bool,
    ) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            let tool_call_id = ToolCallId::new(tool_call_id);

            let status = if is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Completed
            };

            self.send_status(&tool_call_id, status)
                .map_err(|_| AgentError::ToolGateFailed)?;

            self.close_call(&tool_call_id);

            Ok(())
        })
    }
}

impl AcpToolGate {
    /// Send a fixed `failed` status for every call still awaiting a terminal
    /// status, in allocation order, then clear the open set.
    ///
    /// Call this after the runtime future completes or is dropped and before
    /// the prompt's terminal response.
    pub(crate) fn finish_open_calls(&self) -> Result<(), Error> {
        if let Some(error) = self
            .transport_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            return Err(error);
        }

        let open_calls = std::mem::take(
            &mut *self
                .open_calls
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );

        for tool_call_id in &open_calls {
            self.send_status(tool_call_id, ToolCallStatus::Failed)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::ToolCallUpdateFields as Fields;

    use super::*;

    #[test]
    fn permission_options_are_single_use_and_fixed() {
        let options = AcpToolGate::permission_options();

        assert_eq!(options.len(), 2);
        assert_eq!(options[0].option_id, PermissionOptionId::new(ALLOW_ONCE_ID));
        assert_eq!(options[0].kind, PermissionOptionKind::AllowOnce);
        assert_eq!(
            options[1].option_id,
            PermissionOptionId::new(REJECT_ONCE_ID)
        );
        assert_eq!(options[1].kind, PermissionOptionKind::RejectOnce);
    }

    #[test]
    fn permission_timeout_is_short_in_test_builds() {
        assert!(PERMISSION_TIMEOUT < Duration::from_secs(1));
        assert!(PERMISSION_TIMEOUT > Duration::ZERO);
    }

    #[test]
    fn tool_call_update_fields_carry_name_and_raw_input() {
        let fields = Fields::new()
            .name("read")
            .raw_input(serde_json::json!({"path": "a.txt"}));

        assert_eq!(fields.name.as_deref(), Some("read"));
        assert_eq!(fields.raw_input, Some(serde_json::json!({"path": "a.txt"})));
    }
}

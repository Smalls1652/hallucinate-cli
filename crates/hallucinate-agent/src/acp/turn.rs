//! The prompt turn loop: streaming, cancellation, rollback, and finalization.
//!
//! One turn owns one prompt. It snapshots the pre-turn history, subscribes
//! to runtime events before adding the user message, and streams every
//! non-empty assistant text delta exactly once, in order. The terminal
//! response is enqueued after all updates of the turn.
//!
//! Cancellation, max-turn exhaustion, and failures restore the pre-turn
//! snapshot with [`Agent::load_history`]; an accepted client cancellation
//! always takes precedence in the terminal response. A notification that
//! cannot be enqueued stops updates, drops the run future, removes the
//! session slot, and propagates the SDK transport error without recycling
//! the agent.

use std::sync::Arc;

use agent_client_protocol::{
    Client,
    Error,
    v1::{
        ConnectionTo,
        Responder,
        schema::{
            ContentBlock,
            ContentChunk,
            PromptResponse,
            SessionId,
            SessionNotification,
            SessionUpdate,
            StopReason,
            TextContent,
        },
    },
};

use super::{
    mapping::{TurnOutcome, TurnResponse, internal_error, map_run_error, map_stop_reason},
    sessions::Sessions,
    tool_gate::AcpToolGate,
};
use crate::{
    agent::{
        runtime::{Agent, AgentError, ToolGate},
        types::{AgentCancellation, AgentEvent},
    },
    ai::types::{AssistantContent, AssistantMessage, Message, StopReason as RuntimeStopReason},
};

/// Outcome of the turn loop before the terminal response is decided.
enum LoopOutcome {
    /// The runtime future resolved with this result.
    Run(Result<RuntimeStopReason, AgentError>),

    /// A session update could not be enqueued; the connection is failing.
    Transport(Error),
}

/// Run one prompt turn to its terminal response.
///
/// The caller has already decoded the prompt, reserved the turn with
/// [`Sessions::begin_prompt`], and spawned this task. On success the agent
/// returns to the session pool through
/// [`Sessions::finish_prompt`](super::Sessions::finish_prompt).
pub(super) async fn run_prompt(
    cx: ConnectionTo<Client>,
    sessions: Arc<Sessions>,
    session_id: SessionId,
    mut agent: Agent,
    cancellation: AgentCancellation,
    user_text: String,
    responder: Responder<PromptResponse>,
) -> Result<(), Error> {
    // The pre-turn snapshot lives on this task, never in the registry. It
    // rolls back cancelled, max-turn, and failed turns.
    let snapshot: Vec<Message> = agent.messages();

    // Subscribe before adding the user message so every event of the turn,
    // including tool lifecycle events, is observed.
    let mut events = agent.subscribe();

    agent.add_user_message(user_text);

    // Install the per-turn tool permission gate. It is cleared before the
    // agent returns to idle.
    let gate = Arc::new(AcpToolGate::new(
        cx.clone(),
        session_id.clone(),
        cancellation.clone(),
    ));
    let gate_handle: Arc<dyn ToolGate> = gate.clone();
    agent.set_tool_gate(Some(gate_handle));

    // Whether the assistant message being streamed emitted a text delta.
    // It decides the fallback without duplicating streamed text.
    let mut message_emitted_text = false;

    // The run future borrows the agent mutably, so the whole streaming
    // phase is scoped: once it resolves, the future is dropped here, which
    // stops provider work and releases the agent for finalization.
    let run_result = {
        let run = agent.run();
        tokio::pin!(run);

        let outcome = 'turn: loop {
            tokio::select! {
                event = events.recv() => {
                    match event {
                        Some(AgentEvent::AssistantTextDelta { delta }) if !delta.is_empty() => {
                            message_emitted_text = true;

                            if let Err(error) = send_text_update(&cx, &session_id, &delta) {
                                break 'turn LoopOutcome::Transport(error);
                            }
                        },

                        Some(AgentEvent::AssistantMessageCompleted { message, .. }) => {
                            // A completed message without preceding deltas
                            // sends its non-empty text blocks as the fallback,
                            // never as a second copy.
                            if !message_emitted_text {
                                if let Err(error) =
                                    send_fallback_text(&cx, &session_id, &message)
                                {
                                    break 'turn LoopOutcome::Transport(error);
                                }
                            }

                            message_emitted_text = false;
                        },

                        // All other runtime events are ignored: ACP exposes
                        // only text, tool-call lifecycle, and the terminal
                        // response.
                        _ => {},
                    }
                },

                result = &mut run => break 'turn LoopOutcome::Run(result),
            }
        };

        let run_result = match outcome {
            LoopOutcome::Run(run_result) => run_result,

            LoopOutcome::Transport(error) => {
                // The transport is failing. The pinned run future is dropped
                // when this scope ends, which stops provider work. The slot
                // is removed under the registry lock and the SDK error
                // propagates; the agent is never recycled because its
                // cancellation handle was not reset.
                sessions.remove(&session_id);

                return Err(error);
            },
        };

        // Drain events queued before the run future resolved so every delta
        // is sent exactly once before the terminal response.
        while let Ok(event) = events.try_recv() {
            match event {
                AgentEvent::AssistantTextDelta { delta } if !delta.is_empty() => {
                    message_emitted_text = true;

                    if let Err(error) = send_text_update(&cx, &session_id, &delta) {
                        sessions.remove(&session_id);

                        return Err(error);
                    }
                },

                AgentEvent::AssistantMessageCompleted { message, .. } => {
                    if !message_emitted_text {
                        if let Err(error) = send_fallback_text(&cx, &session_id, &message) {
                            sessions.remove(&session_id);

                            return Err(error);
                        }
                    }

                    message_emitted_text = false;
                },

                _ => {},
            }
        }

        run_result
    };

    // Finalize outstanding tool-call statuses before the terminal response.
    if let Err(error) = gate.finish_open_calls() {
        sessions.remove(&session_id);

        return Err(error);
    }

    // Clear the gate before the agent returns to its session pool.
    agent.set_tool_gate(None);

    // Map the runtime result to the provisional ACP outcome. An accepted
    // client cancellation read from the reserved handle takes precedence
    // over any racing underlying failure.
    let outcome = match run_result {
        Ok(stop_reason) => map_stop_reason(stop_reason),
        Err(AgentError::Cancelled) => Some(StopReason::Cancelled),
        Err(error) => map_run_error(&error),
    }
    .map_or(TurnOutcome::Failed, TurnOutcome::Completed);

    let respond = |response: TurnResponse| match response {
        TurnResponse::Stop(stop_reason) => responder.respond(PromptResponse::new(stop_reason)),

        TurnResponse::InternalError => responder.respond_with_error(internal_error()),
    };

    sessions.finish_prompt(&session_id, agent, snapshot, outcome, respond)
}

/// Send one assistant text chunk as a session update.
///
/// The update is queued synchronously, so chunks keep their relative order
/// and precede the terminal response.
fn send_text_update(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    text: &str,
) -> Result<(), Error> {
    let update = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
        TextContent::new(text.to_string()),
    )));

    cx.send_notification(SessionNotification::new(session_id.clone(), update))
}

/// Send the fallback text blocks of a completed assistant message.
///
/// Used only when the message emitted no preceding text deltas, so the
/// blocks are never sent as a second copy.
fn send_fallback_text(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    message: &AssistantMessage,
) -> Result<(), Error> {
    for content in &message.content {
        let AssistantContent::Text(text) = content else {
            continue;
        };

        if text.text.is_empty() {
            continue;
        }

        send_text_update(cx, session_id, &text.text)?;
    }

    Ok(())
}

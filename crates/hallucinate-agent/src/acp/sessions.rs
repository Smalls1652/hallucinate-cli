//! Bounded in-memory session state for the ACP agent endpoint.
//!
//! The registry owns one [`Agent`] per successfully opened session and the
//! prompt-turn reservations between them. All transitions are synchronous:
//! the registry lock is never held across an `.await`, so a cancel handler
//! and a finishing turn serialize on short critical sections.

use std::{collections::HashMap, sync::Mutex};

use agent_client_protocol::{
    Error,
    v1::schema::{SessionId, StopReason},
};
use uuid::Uuid;

use super::mapping::{TurnOutcome, TurnResponse};
use crate::{
    agent::{runtime::Agent, types::AgentCancellation},
    ai::types::Message,
};

/// Maximum number of sessions retained per ACP connection process.
const MAX_SESSIONS: usize = 64;

/// Fixed data for a session-capacity rejection.
const SESSION_CAPACITY: &str = "session capacity exceeded";

/// Fixed data for an unknown session ID.
const UNKNOWN_SESSION: &str = "unknown session";

/// Fixed data for a session that cannot start a turn right now.
const SESSION_BUSY: &str = "session is busy";

/// Lifecycle state of one ACP session.
enum SessionSlot {
    /// A session ID is reserved while its agent is validated and constructed.
    Opening,

    /// An idle agent ready to accept the next prompt turn.
    Idle(Box<Agent>),

    /// A prompt turn is running; the handle cancels that turn.
    Running(AgentCancellation),
}

/// The bounded registry of ACP sessions for one connection process.
pub(super) struct Sessions {
    sessions: Mutex<HashMap<SessionId, SessionSlot>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new()
    }
}

impl Sessions {
    /// Create an empty session registry.
    pub(super) fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Reserve an opaque session ID for a new session.
    ///
    /// The reservation inserts an [`Opening`](SessionSlot::Opening) slot and
    /// only succeeds below the session cap.
    ///
    /// # Errors
    ///
    /// Returns `invalid_request` when the registry is at capacity.
    pub(super) fn reserve_session(&self) -> Result<SessionId, Error> {
        let mut sessions = self.lock();

        if sessions.len() >= MAX_SESSIONS {
            return Err(Error::invalid_request().data(SESSION_CAPACITY));
        }

        let session_id = SessionId::new(Uuid::new_v4().to_string());

        sessions.insert(session_id.clone(), SessionSlot::Opening);

        Ok(session_id)
    }

    /// Commit a reserved session with its constructed agent.
    ///
    /// # Errors
    ///
    /// Returns `invalid_request` when the ID is not an opening reservation.
    pub(super) fn commit_session(
        &self,
        session_id: &SessionId,
        agent: Agent,
    ) -> Result<(), Error> {
        let mut sessions = self.lock();

        match sessions.get(session_id) {
            Some(SessionSlot::Opening) => {
                sessions.insert(session_id.clone(), SessionSlot::Idle(Box::new(agent)));

                Ok(())
            },

            _ => Err(Error::invalid_request().data(UNKNOWN_SESSION)),
        }
    }

    /// Release a reservation or a failed session.
    pub(super) fn remove(
        &self,
        session_id: &SessionId,
    ) {
        self.lock().remove(session_id);
    }

    /// Reserve a prompt turn for a session.
    ///
    /// Atomically moves the idle agent out of the registry and installs a
    /// clone of its current cancellation handle as the running slot, so a
    /// cancel that arrives immediately after the prompt is observable.
    ///
    /// # Errors
    ///
    /// Returns `invalid_params` for an unknown session ID and `invalid_request`
    /// when the session is busy or still opening.
    pub(super) fn begin_prompt(
        &self,
        session_id: &SessionId,
    ) -> Result<(Agent, AgentCancellation), Error> {
        let mut sessions = self.lock();

        let slot = sessions
            .get(session_id)
            .ok_or_else(|| Error::invalid_params().data(UNKNOWN_SESSION))?;

        match slot {
            SessionSlot::Idle(_) => {},

            SessionSlot::Running(_) => return Err(Error::invalid_request().data(SESSION_BUSY)),

            SessionSlot::Opening => {
                return Err(Error::invalid_request().data(SESSION_BUSY));
            },
        }

        let slot = sessions.remove(session_id).expect("checked presence above");

        let SessionSlot::Idle(agent) = slot else {
            return Err(Error::invalid_request().data(UNKNOWN_SESSION));
        };

        let cancellation = agent.cancellation();

        sessions.insert(
            session_id.clone(),
            SessionSlot::Running(cancellation.clone()),
        );

        Ok((*agent, cancellation))
    }

    /// Signal cancellation of a running prompt turn.
    ///
    /// Unknown and idle IDs are no-ops.
    pub(super) fn cancel(
        &self,
        session_id: &SessionId,
    ) {
        let sessions = self.lock();

        if let Some(SessionSlot::Running(cancellation)) = sessions.get(session_id) {
            cancellation.cancel();
        }
    }

    /// Signal cancellation of every running prompt turn.
    pub(super) fn cancel_all(&self) {
        let sessions = self.lock();

        for slot in sessions.values() {
            if let SessionSlot::Running(cancellation) = slot {
                cancellation.cancel();
            }
        }
    }

    /// Finish a prompt turn and return the agent to the idle pool.
    ///
    /// The terminal response enqueue and the idle transition are serialized
    /// under the registry lock shared with [`cancel`](Self::cancel), and the
    /// running slot's cancellation handle is read under that lock so an
    /// accepted client cancellation always takes precedence over the
    /// computed outcome.
    ///
    /// On cancellation or failure, the pre-turn message snapshot is restored
    /// with [`Agent::load_history`] while the lock is released and the slot
    /// stays running; cancellation is rechecked after the restore.
    ///
    /// # Errors
    ///
    /// Propagates the terminal response enqueue failure. A failed rollback
    /// removes only this session and responds with the fixed internal error,
    /// unless the turn was cancelled, which still responds `cancelled`.
    pub(super) fn finish_prompt(
        &self,
        session_id: &SessionId,
        mut agent: Agent,
        snapshot: Vec<Message>,
        outcome: TurnOutcome,
        respond: impl FnOnce(TurnResponse) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let is_cancelled = |sessions: &HashMap<SessionId, SessionSlot>| matches!(sessions.get(session_id), Some(SessionSlot::Running(handle)) if handle.is_cancelled());
        let mut sessions = self.lock();
        let mut response = outcome.to_response();
        if is_cancelled(&sessions)
            || !matches!(
                response,
                TurnResponse::Stop(StopReason::EndTurn | StopReason::MaxTokens)
            )
        {
            // Leave the slot running while restoring history, so cancellation
            // can still take precedence until the response is queued.
            drop(sessions);
            let restored = agent.load_history(snapshot).is_ok();
            sessions = self.lock();
            if is_cancelled(&sessions) {
                response = TurnResponse::Stop(StopReason::Cancelled);
            } else if !restored {
                response = TurnResponse::InternalError;
            }
            if !restored {
                sessions.remove(session_id);
                return respond(response);
            }
        }

        if let Err(error) = respond(response) {
            sessions.remove(session_id);
            return Err(error);
        }
        if matches!(sessions.get(session_id), Some(SessionSlot::Running(_))) {
            sessions.insert(session_id.clone(), SessionSlot::Idle(Box::new(agent)));
        }

        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SessionSlot>> {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::types::AgentConfig,
        ai::{
            providers::faux::FauxProvider,
            types::{Api, Model},
        },
    };

    /// Return a small test agent for use in registry tests.
    fn test_agent() -> Agent {
        Agent::new(
            Box::new(FauxProvider::new()),
            Model::new(
                "test-model",
                "Test Model",
                Api::OpenaiCompletions,
                "test",
                "http://localhost:0",
                false,
                128_000,
                16_384,
            ),
            AgentConfig::default(),
        )
    }

    /// Reserve and commit a session with a fresh test agent.
    fn committed_session(sessions: &Sessions) -> SessionId {
        let session_id = sessions.reserve_session().expect("reservation succeeds");
        sessions
            .commit_session(&session_id, test_agent())
            .expect("commit succeeds");
        session_id
    }

    #[test]
    fn rejects_overlap_and_keeps_sessions_independent() {
        let sessions = Sessions::new();

        let first = committed_session(&sessions);
        let second = committed_session(&sessions);

        assert_ne!(first, second);

        let (agent, _cancellation) = sessions
            .begin_prompt(&first)
            .expect("first prompt reserves");

        let error = sessions
            .begin_prompt(&first)
            .err()
            .expect("overlapping prompt is rejected");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::INVALID_REQUEST
        );

        // The second session is independent while the first is running.
        let (_agent, _cancellation) = sessions
            .begin_prompt(&second)
            .expect("independent session starts");

        // Unknown IDs are rejected with invalid params.
        let unknown = SessionId::new("missing");
        let error = sessions
            .begin_prompt(&unknown)
            .err()
            .expect("unknown session is rejected");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);

        sessions
            .finish_prompt(
                &first,
                agent,
                Vec::new(),
                TurnOutcome::Completed(StopReason::EndTurn),
                |_| Ok(()),
            )
            .expect("finish enqueues");

        // A finished session accepts a fresh turn with an uncancelled handle.
        let (agent, cancellation) = sessions.begin_prompt(&first).expect("fresh turn starts");
        assert!(!cancellation.is_cancelled());
        sessions
            .finish_prompt(
                &second,
                test_agent(),
                Vec::new(),
                TurnOutcome::Completed(StopReason::EndTurn),
                |_| Ok(()),
            )
            .expect("second finish enqueues");
        sessions
            .finish_prompt(
                &first,
                agent,
                Vec::new(),
                TurnOutcome::Completed(StopReason::EndTurn),
                |_| Ok(()),
            )
            .expect("first finish enqueues again");
    }

    #[test]
    fn cancels_only_running_session() {
        let sessions = Sessions::new();

        let idle = committed_session(&sessions);
        let running = committed_session(&sessions);

        let (_agent, cancellation) = sessions
            .begin_prompt(&running)
            .expect("running prompt reserves");

        // Cancelling an idle session and an unknown ID are harmless no-ops.
        sessions.cancel(&idle);
        sessions.cancel(&SessionId::new("missing"));

        sessions.cancel(&running);
        assert!(cancellation.is_cancelled());

        // The idle session was untouched: its next turn starts uncancelled.
        let (_agent, cancellation) = sessions.begin_prompt(&idle).expect("idle session starts");
        assert!(!cancellation.is_cancelled());

        sessions.cancel_all();
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn enforces_session_limit() {
        let sessions = Sessions::new();

        let mut reserved = Vec::new();
        for _ in 0..MAX_SESSIONS {
            reserved.push(sessions.reserve_session().expect("below cap"));
        }

        let error = sessions
            .reserve_session()
            .expect_err("65th session is rejected");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::INVALID_REQUEST
        );

        // A failed construction releases its reservation for the next request.
        sessions.remove(&reserved[0]);

        let replacement = sessions.reserve_session().expect("slot freed");
        assert!(!reserved.contains(&replacement));
    }

    #[test]
    fn failed_session_construction_releases_reservation() {
        let sessions = Sessions::new();

        let session_id = sessions.reserve_session().expect("reservation succeeds");

        // Simulate a construction failure: the opening slot is released.
        sessions.remove(&session_id);

        let error = sessions
            .commit_session(&session_id, test_agent())
            .expect_err("released reservation cannot commit");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::INVALID_REQUEST
        );

        // The freed capacity accepts a new reservation.
        sessions.reserve_session().expect("capacity restored");
    }

    #[test]
    fn accepted_cancellation_takes_precedence_over_outcome() {
        let sessions = Sessions::new();

        let session_id = committed_session(&sessions);
        let (agent, _cancellation) = sessions.begin_prompt(&session_id).expect("prompt reserves");

        sessions.cancel(&session_id);

        let responded = std::sync::Arc::new(Mutex::new(Vec::new()));
        let collector = std::sync::Arc::clone(&responded);

        sessions
            .finish_prompt(
                &session_id,
                agent,
                Vec::new(),
                TurnOutcome::Completed(StopReason::EndTurn),
                move |response| {
                    collector.lock().unwrap().push(match response {
                        TurnResponse::Stop(stop_reason) => stop_reason,
                        TurnResponse::InternalError => StopReason::Refusal,
                    });
                    Ok(())
                },
            )
            .expect("finish enqueues");

        assert_eq!(*responded.lock().unwrap(), vec![StopReason::Cancelled]);
    }
}

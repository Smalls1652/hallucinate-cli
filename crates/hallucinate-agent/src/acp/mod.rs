//! Agent Client Protocol (ACP) v1 agent endpoint.
//!
//! This module exposes `hallucinate` as an ACP agent: an editor or another
//! agent launches the process, opens conversations with `session/new`,
//! streams answers with `session/prompt`, and cancels active turns with
//! `session/cancel`. The launching process is the ACP client; `hallucinate`
//! is the agent endpoint.
//!
//! The implementation covers a documented subset of ACP v1 rather than full
//! conformance. One runtime [`Agent`](crate::agent::runtime::Agent) is kept
//! per session and successful conversation history is retained in memory;
//! nothing is written to the JSONL session store.
//!
//! # Security posture
//!
//! The client's `cwd` is an isolation boundary, never a permission grant.
//! Client-provided MCP servers, additional directories, config options, and
//! system prompts are rejected. When tool execution is enabled, sessions are
//! pinned to the canonical launch directory and every registered tool call
//! requires a fresh single-use client approval. Error data is fixed and
//! non-sensitive; provider details and raw provider errors are never
//! serialized.

mod mapping;
mod sessions;
mod tool_gate;
mod turn;

#[cfg(test)]
mod tests;

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub use agent_client_protocol::Error;
use agent_client_protocol::{
    Agent,
    ConnectTo,
    Stdio,
    v1::{
        Responder,
        schema::{
            CancelNotification,
            InitializeRequest,
            InitializeResponse,
            NewSessionRequest,
            NewSessionResponse,
            PromptRequest,
        },
    },
};
use sessions::Sessions;

/// The state shared by every handler of one ACP connection.
struct ServeState {
    /// The bounded session registry for this connection process.
    sessions: Arc<Sessions>,

    /// Whether `initialize` has completed successfully.
    initialized: AtomicBool,
}

/// Fixed data for requests that arrive before initialization.
const UNINITIALIZED: &str = "agent is not initialized";

/// Fixed data for an invalid or missing working directory.
const INVALID_CWD: &str = "cwd must be an existing absolute directory";

/// Fixed data for client-provided session options this endpoint rejects.
const UNSUPPORTED_SESSION_OPTIONS: &str =
    "mcpServers, additionalDirectories, configOptions, and systemPrompt must be empty or unset";

/// Fixed data for a cwd that is not the launch directory when tools are on.
const WORKSPACE_MISMATCH: &str = "cwd must be the launch directory when tools are enabled";

/// Serve the ACP agent endpoint over stdio.
///
/// `session_factory` constructs one agent per session; its errors are never
/// serialized and surface as the fixed internal error. `tool_dir` is the
/// canonical tool launch directory captured by the binary at startup; when
/// it is set, every session's cwd must canonicalize to it. The factory must
/// create fresh agents with compaction disabled and must not register tools
/// when `tool_dir` is absent.
pub async fn serve_stdio<F, Fut>(
    session_factory: F,
    tool_dir: Option<PathBuf>,
) -> Result<(), Error>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<crate::agent::runtime::Agent, Error>> + Send + 'static,
{
    serve(Stdio::new(), session_factory, tool_dir).await
}

/// Serve the ACP agent endpoint over a generic transport.
///
/// The typed v1 handlers cover `initialize`, `session/new`, `session/prompt`,
/// and `session/cancel`; the SDK answers unregistered methods and envelope
/// errors. New sessions and prompt turns run in tasks spawned by the
/// connection, so the dispatch loop is never blocked.
async fn serve<F, Fut>(
    transport: impl ConnectTo<Agent> + 'static,
    session_factory: F,
    tool_dir: Option<PathBuf>,
) -> Result<(), Error>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<crate::agent::runtime::Agent, Error>> + Send + 'static,
{
    let state = Arc::new(ServeState {
        sessions: Arc::new(Sessions::new()),
        initialized: AtomicBool::new(false),
    });

    let factory = Arc::new(session_factory);

    Agent
        .v1()
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |_request: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _cx| {
                    responder.respond(mapping::initialize_response())?;

                    // Mark initialized only after the response is enqueued.
                    // A repeated successful initialize never erases the
                    // existing sessions.
                    state.initialized.store(true, Ordering::SeqCst);

                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                let factory = Arc::clone(&factory);
                let tool_dir = tool_dir.clone();

                async move |request: NewSessionRequest, responder, cx| {
                    if !state.initialized.load(Ordering::SeqCst) {
                        return responder.respond_with_error(uninitialized_error());
                    }

                    // Check capacity and reserve the opening slot
                    // synchronously, before the factory runs and before the
                    // task is spawned.
                    let session_id = match state.sessions.reserve_session() {
                        Ok(session_id) => session_id,
                        Err(error) => return responder.respond_with_error(error),
                    };

                    if let Err(error) = cx.spawn({
                        // The spawned task owns clones of everything it
                        // needs; nothing is moved out of the handler's
                        // environment.
                        let state = Arc::clone(&state);
                        let factory = Arc::clone(&factory);
                        let tool_dir = tool_dir.clone();
                        let session_id = session_id.clone();

                        async move {
                            // Validation and construction run off the
                            // dispatch loop. Factory-provided errors are
                            // internal: replace them with the fixed error
                            // instead of serializing details.
                            let agent = if let Err(error) =
                                validate_new_session(&request, tool_dir.as_deref())
                            {
                                Err(error)
                            } else {
                                factory().await.map_err(|_| mapping::internal_error())
                            };

                            match agent {
                                Ok(agent) => {
                                    state.sessions.commit_session(&session_id, agent)?;

                                    if let Err(error) = responder
                                        .respond(NewSessionResponse::new(session_id.clone()))
                                    {
                                        state.sessions.remove(&session_id);
                                        return Err(error);
                                    }
                                },

                                Err(error) => {
                                    // Release the reservation on validation,
                                    // construction, or response failure.
                                    state.sessions.remove(&session_id);

                                    responder.respond_with_error(error)?;
                                },
                            }

                            Ok(())
                        }
                    }) {
                        // Spawn failure: release the reservation and let the
                        // SDK tear the connection down.
                        state.sessions.remove(&session_id);

                        return Err(error);
                    }

                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);

                async move |request: PromptRequest, responder, cx| {
                    if !state.initialized.load(Ordering::SeqCst) {
                        return responder.respond_with_error(uninitialized_error());
                    }

                    // Decode before reserving so invalid input never
                    // disturbs a session.
                    let user_text = match mapping::decode_prompt(&request.prompt) {
                        Ok(user_text) => user_text,
                        Err(error) => return responder.respond_with_error(error),
                    };

                    let session_id = request.session_id.clone();

                    // Reserve the turn synchronously so a cancel that
                    // immediately follows the prompt is observable.
                    let (agent, cancellation) = match state.sessions.begin_prompt(&session_id) {
                        Ok(reserved) => reserved,
                        Err(error) => return responder.respond_with_error(error),
                    };

                    if let Err(error) = cx.spawn(turn::run_prompt(
                        cx.clone(),
                        Arc::clone(&state.sessions),
                        session_id,
                        agent,
                        cancellation,
                        user_text,
                        responder,
                    )) {
                        // Spawn failure: remove the reserved running slot
                        // and propagate the transport error.
                        state.sessions.remove(&request.session_id);

                        return Err(error);
                    }

                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = Arc::clone(&state);

                async move |notification: CancelNotification, _cx| {
                    // Signal only; the running turn observes the
                    // cancellation. Unknown and idle IDs are no-ops.
                    state.sessions.cancel(&notification.session_id);

                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_close({
            let state = Arc::clone(&state);

            move |_cx| {
                let state = Arc::clone(&state);

                async move {
                    // Clean EOF: cancel every running turn. Tasks spawned by
                    // the connection never outlive the SDK driver.
                    state.sessions.cancel_all();

                    Ok(())
                }
            }
        })
        .connect_to(transport)
        .await
}

/// The fixed error for requests that arrive before initialization.
fn uninitialized_error() -> Error {
    Error::invalid_request().data(UNINITIALIZED)
}

/// Validate a `session/new` request against the fixed ACP subset.
///
/// The cwd must be absolute and already exist; the agent never creates it.
/// Client-provided MCP servers, additional directories, config options, and
/// system prompts are rejected. When tool execution is enabled, the
/// canonical cwd must equal the canonical launch directory.
///
/// # Errors
///
/// Returns `invalid_params` with fixed data for every rejected case.
fn validate_new_session(
    request: &NewSessionRequest,
    tool_dir: Option<&Path>,
) -> Result<(), Error> {
    let cwd = Path::new(&request.cwd);

    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(Error::invalid_params().data(INVALID_CWD));
    }

    if !request.mcp_servers.is_empty()
        || !request.additional_directories.is_empty()
        || !request.config_options.is_empty()
        || request.system_prompt.is_some()
    {
        return Err(Error::invalid_params().data(UNSUPPORTED_SESSION_OPTIONS));
    }

    if let Some(tool_dir) = tool_dir {
        let canonical_cwd = cwd
            .canonicalize()
            .map_err(|_| Error::invalid_params().data(INVALID_CWD))?;

        if canonical_cwd != tool_dir {
            return Err(Error::invalid_params().data(WORKSPACE_MISMATCH));
        }
    }

    Ok(())
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    /// Return a request with a valid default cwd for validation tests.
    fn valid_request(cwd: PathBuf) -> NewSessionRequest {
        NewSessionRequest::new(cwd)
    }

    #[test]
    fn rejects_relative_and_missing_cwd() {
        let error = validate_new_session(&valid_request(PathBuf::from("relative/dir")), None)
            .err()
            .expect("relative cwd is rejected");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
        assert_eq!(error.data, Some(serde_json::json!(INVALID_CWD)));

        let error = validate_new_session(
            &valid_request(PathBuf::from("/definitely/missing/dir")),
            None,
        )
        .err()
        .expect("missing cwd is rejected");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn accepts_absolute_existing_cwd() {
        let dir = std::env::temp_dir();

        validate_new_session(&valid_request(dir.clone()), None)
            .expect("absolute existing cwd is accepted");
    }

    #[test]
    fn rejects_client_provided_session_options() {
        use agent_client_protocol::v1::schema::{McpServer, McpServerStdio, SystemPrompt};

        let dir = std::env::temp_dir();

        // A stdio MCP descriptor supplied by the client.
        let stdio_server = McpServer::Stdio(McpServerStdio::new("fixture", "cat"));

        let mut request = valid_request(dir.clone());
        request.mcp_servers = vec![stdio_server];

        let error = validate_new_session(&request, None)
            .err()
            .expect("stdio MCP descriptor is rejected");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
        assert_eq!(
            error.data,
            Some(serde_json::json!(UNSUPPORTED_SESSION_OPTIONS))
        );

        let mut request = valid_request(dir.clone());
        request.additional_directories = vec![PathBuf::from("/tmp")];
        assert!(validate_new_session(&request, None).is_err());

        use agent_client_protocol::v1::schema::{ContentBlock, TextContent};

        let mut request = valid_request(dir);
        request.system_prompt = Some(SystemPrompt::new(vec![ContentBlock::Text(
            TextContent::new("override".to_string()),
        )]));
        assert!(validate_new_session(&request, None).is_err());
    }

    #[test]
    fn pins_sessions_to_launch_directory_when_tools_enabled() {
        let launch = std::env::temp_dir().canonicalize().unwrap();
        let other = std::env::temp_dir().join("..");

        // The canonical launch directory accepts itself.
        validate_new_session(&valid_request(launch.clone()), Some(&launch))
            .expect("canonical launch directory is accepted");

        // A different existing workspace is rejected.
        let error = validate_new_session(&valid_request(other.clone()), Some(&launch))
            .err()
            .expect("other workspace is rejected");
        assert_eq!(error.data, Some(serde_json::json!(WORKSPACE_MISMATCH)));
    }
}

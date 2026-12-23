//! SDK interop tests for the ACP agent endpoint.
//!
//! These tests drive the real [`serve`] connection over an in-memory duplex
//! channel with a typed ACP v1 client, a faux provider, and a gated provider
//! whose first stream blocks until dropped. Each conversation is bounded by
//! [`TIMEOUT`]; synchronization uses channels rather than sleeps.
//!
//! Coverage:
//! - `sdk_client_streams_two_turns_and_keeps_history_isolated`
//! - `cancel_interrupts_stream_and_allows_follow_up`
//! - `eof_releases_active_turn`
//! - `rejects_bad_requests_without_leaking_provider_errors`
//! - `tools_require_single_use_approval`
//! - `cancel_during_permission_wait`

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use agent_client_protocol::{
    Channel,
    Client,
    ErrorCode,
    schema::ProtocolVersion,
    v1::{
        Responder,
        schema::{
            CancelNotification,
            ContentBlock,
            ImageContent,
            InitializeRequest,
            LoadSessionRequest,
            McpServer,
            McpServerStdio,
            NewSessionRequest,
            PromptRequest,
            RequestPermissionOutcome,
            RequestPermissionRequest,
            RequestPermissionResponse,
            SelectedPermissionOutcome,
            SessionId,
            SessionNotification,
            SessionUpdate,
            StopReason,
            TextContent,
            ToolCallStatus,
        },
    },
};
use tokio::sync::{mpsc, oneshot};

use super::{Error, serve};
use crate::{
    agent::{
        runtime::Agent,
        tools::types::{AsyncToolExecutionResult, Tool as AgentTool, ToolResult},
        types::AgentConfig,
    },
    ai::{
        provider::{Provider, ProviderResult},
        providers::faux::{FauxProvider, FauxResponse},
        streaming::AssistantMessageEventStream,
        types::{Api, Context, Message, Model, StreamOptions},
    },
};

/// Bound applied to every await in these tests.
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The cwd used for `session/new`; the temp directory always exists.
fn test_cwd() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// A fixed model used by every test agent.
fn test_model() -> Model {
    Model::new(
        "test-model",
        "Test Model",
        Api::OpenaiCompletions,
        "test",
        "http://localhost:0",
        false,
        128_000,
        16_384,
    )
}

/// Build an agent with compaction disabled and the given tools registered.
fn build_agent(
    provider: Box<dyn Provider>,
    tools: Vec<Arc<dyn AgentTool + Send + Sync>>,
) -> Agent {
    let mut config = AgentConfig::default();
    config.enable_compaction = false;

    let mut agent = Agent::new(provider, test_model(), config);

    for tool in tools {
        agent
            .add_tool_checked(tool)
            .expect("test tool registers without conflict");
    }

    agent
}

/// A tool that echoes its `text` argument, used to exercise the gate.
#[derive(Debug, Default)]
struct EchoTool {
    executions: AtomicU32,
    started: Option<mpsc::UnboundedSender<()>>,
}

impl AgentTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echoes the provided text"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        })
    }

    fn execute<'a>(
        &'a self,
        arguments: &'a serde_json::Value,
        _cwd: Option<&'a str>,
    ) -> AsyncToolExecutionResult<'a> {
        let text = arguments
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();

        Box::pin(async move {
            self.executions.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = &self.started {
                let _ = started.send(());
                std::future::pending::<()>().await;
            }
            if text == "fail" {
                return Ok(ToolResult::error("", "echo", "fixture internal failure"));
            }
            Ok(ToolResult::success(
                "",
                "echo",
                format!("native result: {text}"),
            ))
        })
    }
}

/// Fires a one-shot signal exactly once when dropped.
struct OneShotSignal(Arc<Mutex<Option<oneshot::Sender<()>>>>);

impl OneShotSignal {
    fn fire(&self) {
        if let Some(sender) = self.0.lock().unwrap().take() {
            let _ = sender.send(());
        }
    }
}

/// Records that the gated stream future was dropped, whichever way that
/// happens (cancellation, EOF, or normal completion).
struct StreamDropGuard(OneShotSignal);

impl Drop for StreamDropGuard {
    fn drop(&mut self) {
        self.0.fire();
    }
}

/// Shared state for [`GatedProvider`].
struct GatedState {
    /// Number of stream calls made so far.
    calls: AtomicU32,

    /// Fires when the first stream starts blocking.
    started: Arc<Mutex<Option<oneshot::Sender<()>>>>,

    /// Fires when the first stream is dropped.
    dropped: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

/// A provider whose first stream call blocks until dropped, recording when
/// that stream starts and when it is dropped.
/// Later calls delegate to an inner faux provider so follow-up prompts
/// succeed.
#[derive(Clone)]
struct GatedProvider {
    inner: FauxProvider,
    state: Arc<GatedState>,
}

impl GatedProvider {
    /// Build the provider and return the started/dropped receivers.
    fn new(inner: FauxProvider) -> (Self, oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (started_tx, started_rx) = oneshot::channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();

        let state = Arc::new(GatedState {
            calls: AtomicU32::new(0),
            started: Arc::new(Mutex::new(Some(started_tx))),
            dropped: Arc::new(Mutex::new(Some(dropped_tx))),
        });

        (
            Self {
                inner,
                state: Arc::clone(&state),
            },
            started_rx,
            dropped_rx,
        )
    }
}

impl Provider for GatedProvider {
    fn complete(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
    ) -> Pin<Box<dyn Future<Output = ProviderResult<crate::ai::types::AssistantMessage>> + Send + '_>>
    {
        self.inner.complete(model, context, options)
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
    ) -> Pin<Box<dyn Future<Output = ProviderResult<AssistantMessageEventStream>> + Send + '_>>
    {
        let call = self.state.calls.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.clone();
        let model = model.clone();
        let context = context.clone();
        let options = options.clone();
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            if call == 0 {
                // Signal when the stream starts, then wait for cancellation or
                // EOF.
                if let Some(sender) = state.started.lock().unwrap().take() {
                    let _ = sender.send(());
                }

                let _guard = StreamDropGuard(OneShotSignal(Arc::clone(&state.dropped)));

                std::future::pending::<()>().await;
            }

            inner.stream(&model, &context, &options).await
        })
    }
}

/// A permission request captured for the test, paired with a reply channel.
struct CapturedPermission {
    /// The session the request belongs to.
    session_id: SessionId,

    /// The tool the request asks to run.
    name: Option<String>,

    /// The id of the tool call the request refers to.
    tool_call_id: String,

    /// The effective arguments shown to the user.
    raw_input: Option<serde_json::Value>,

    /// The option ids the agent offered, in order.
    option_ids: Vec<String>,

    /// The handler waits for the test to send one of these.
    decision: oneshot::Sender<PermissionReply>,
}

/// The decision the test sends back for a captured permission request.
#[derive(Debug)]
enum PermissionReply {
    /// Select the `allow_once` option.
    AllowOnce,

    /// Select the `reject_once` option.
    RejectOnce,

    /// Select an arbitrary option id (used to prove only exact ids pass).
    Selected(String),

    /// Respond with the cancelled outcome.
    Cancelled,

    /// Respond with a JSON-RPC error instead of an outcome.
    PeerError,
}

/// Handle the client-side `session/request_permission` request by capturing
/// it and waiting for the test's decision.
async fn handle_permission(
    request: RequestPermissionRequest,
    responder: Responder<RequestPermissionResponse>,
    permission_tx: mpsc::UnboundedSender<CapturedPermission>,
) -> Result<(), Error> {
    let (decision_tx, decision_rx) = oneshot::channel();

    let captured = CapturedPermission {
        session_id: request.session_id.clone(),
        name: request.tool_call.fields.name.clone(),
        tool_call_id: request.tool_call.tool_call_id.0.to_string(),
        raw_input: request.tool_call.fields.raw_input.clone(),
        option_ids: request
            .options
            .iter()
            .map(|option| option.option_id.0.to_string())
            .collect(),
        decision: decision_tx,
    };

    // If the test is gone, deny by cancelling.
    let _ = permission_tx.send(captured);

    let reply = decision_rx.await.unwrap_or(PermissionReply::Cancelled);

    let outcome = match reply {
        PermissionReply::AllowOnce => {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("allow_once"))
        },

        PermissionReply::RejectOnce => {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("reject_once"))
        },

        PermissionReply::Selected(option_id) => {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id))
        },

        PermissionReply::Cancelled => RequestPermissionOutcome::Cancelled,

        PermissionReply::PeerError => {
            return responder.respond_with_error(Error::invalid_params().data("peer declined"));
        },
    };

    responder.respond(RequestPermissionResponse::new(outcome))
}

/// Spawn the agent side of a duplex connection.
fn spawn_agent<F, Fut>(
    agent_ep: Channel,
    factory: F,
    tool_dir: Option<std::path::PathBuf>,
) -> tokio::task::JoinHandle<Result<(), Error>>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Agent, Error>> + Send + 'static,
{
    tokio::spawn(serve(agent_ep, factory, tool_dir))
}

/// Build a session factory that constructs an agent from a provider clone and
/// a fixed tool set on every call.
///
/// The returned closure yields a boxed future so its type is concrete while
/// still satisfying `Fn() -> Fut` with `Fut: Future + Send + 'static`.
fn make_factory<P>(
    provider: P,
    tools: Vec<Arc<dyn AgentTool + Send + Sync>>,
) -> impl Fn() -> futures::future::BoxFuture<'static, Result<Agent, Error>> + Send + Sync
where
    P: Provider + Clone + Send + Sync + 'static,
{
    move || {
        let provider = provider.clone();
        let tools = tools.clone();

        Box::pin(async move { Ok(build_agent(Box::new(provider), tools)) })
    }
}

/// Collect text streamed to the client from an agent message chunk update.
fn chunk_text(update: &SessionUpdate) -> Option<String> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        },

        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TEST-003: streaming and history isolation
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn sdk_client_streams_two_turns_and_keeps_history_isolated() {
    let provider = FauxProvider::new();

    // FauxProvider pops from the back, so queue in reverse consumption order:
    // A turn 1, A turn 2, then session B.
    provider.set_responses(vec![
        FauxResponse::Text("B answer".to_string(), crate::ai::types::StopReason::Stop),
        FauxResponse::FinalText("A2 answer".to_string(), crate::ai::types::StopReason::Stop),
        FauxResponse::Text("A1 answer".to_string(), crate::ai::types::StopReason::Stop),
    ]);

    let (agent_ep, client_ep) = Channel::duplex();
    let factory = make_factory(provider.clone(), Vec::new());
    let agent_task = spawn_agent(agent_ep, factory, None);

    let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
    let provider_for_contexts = provider.clone();
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx| {
            let _ = updates_tx.send(notification);
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    );

    tokio::time::timeout(
        TIMEOUT,
        client.connect_with(client_ep, async move |cx| {
            let init = cx
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            assert_eq!(init.protocol_version, ProtocolVersion::V1);
            assert!(init.auth_methods.is_empty(), "no ACP auth methods");
            assert_eq!(
                init.agent_info.as_ref().map(|info| info.name.as_str()),
                Some("hallucinate"),
            );

            // Session A: two turns.
            let session_a = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;

            let resp = cx
                .send_request(PromptRequest::new(
                    session_a.clone(),
                    vec![ContentBlock::Text(TextContent::new(
                        "A1 question".to_string(),
                    ))],
                ))
                .block_task()
                .await?;
            assert_eq!(resp.stop_reason, StopReason::EndTurn);

            let update = updates_rx
                .try_recv()
                .expect("text precedes prompt response");
            assert_eq!(update.session_id, session_a);
            assert_eq!(chunk_text(&update.update).as_deref(), Some("A1 answer"));
            assert!(updates_rx.try_recv().is_err(), "no duplicate text updates");

            let resp = cx
                .send_request(PromptRequest::new(
                    session_a.clone(),
                    vec![ContentBlock::Text(TextContent::new(
                        "A2 question".to_string(),
                    ))],
                ))
                .block_task()
                .await?;
            assert_eq!(resp.stop_reason, StopReason::EndTurn);

            let update = updates_rx
                .try_recv()
                .expect("text precedes prompt response");
            assert_eq!(update.session_id, session_a);
            assert_eq!(chunk_text(&update.update).as_deref(), Some("A2 answer"));
            assert!(updates_rx.try_recv().is_err(), "no duplicate text updates");

            // Session B: one turn, isolated from A.
            let session_b = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;
            assert_ne!(session_a, session_b, "sessions are distinct");

            let resp = cx
                .send_request(PromptRequest::new(
                    session_b.clone(),
                    vec![ContentBlock::Text(TextContent::new(
                        "B question".to_string(),
                    ))],
                ))
                .block_task()
                .await?;
            assert_eq!(resp.stop_reason, StopReason::EndTurn);

            let update = updates_rx
                .try_recv()
                .expect("text precedes prompt response");
            assert_eq!(update.session_id, session_b);
            assert_eq!(chunk_text(&update.update).as_deref(), Some("B answer"));
            assert!(updates_rx.try_recv().is_err(), "no duplicate text updates");

            Ok(())
        }),
    )
    .await
    .expect("ACP conversation exceeded deadline")
    .expect("client connection failed");

    agent_task.abort();

    // History isolation, judged on the contexts the provider recorded.
    let contexts = provider_for_contexts.contexts();
    assert_eq!(contexts.len(), 3, "one provider call per turn");

    let render = |context: &Context| serde_json::to_string(context).expect("context serializes");

    // A's second turn carries A's prior user and assistant turns.
    let a_second = contexts
        .iter()
        .find(|context| render(context).contains("A2 question"))
        .expect("A turn 2 context recorded");
    let a_second_render = render(a_second);
    assert!(
        a_second_render.contains("A1 question") && a_second_render.contains("A1 answer"),
        "A turn 2 keeps A history: {a_second_render}",
    );

    // B's turn never sees A's content.
    let b_context = contexts
        .iter()
        .find(|context| render(context).contains("B question"))
        .expect("B context recorded");
    let b_render = render(b_context);
    assert!(
        !b_render.contains("A1 question") && !b_render.contains("A1 answer"),
        "B history is isolated from A: {b_render}",
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// TEST-004: cancellation and EOF
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn cancel_interrupts_stream_and_allows_follow_up() {
    let inner = FauxProvider::new();
    inner.set_responses(vec![
        FauxResponse::Text(
            "follow up answer".into(),
            crate::ai::types::StopReason::Stop,
        ),
        FauxResponse::Text(
            "independent answer".into(),
            crate::ai::types::StopReason::Stop,
        ),
    ]);
    let (gated, started_rx, dropped_rx) = GatedProvider::new(inner.clone());
    let (agent_ep, client_ep) = Channel::duplex();
    let agent_task = spawn_agent(agent_ep, make_factory(gated, Vec::new()), None);
    let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx| {
            let _ = updates_tx.send(notification);
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    );
    let prompt = |session, text| {
        PromptRequest::new(session, vec![ContentBlock::Text(TextContent::new(text))])
    };

    tokio::time::timeout(
        TIMEOUT,
        client.connect_with(client_ep, async move |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let a = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;
            let b = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;

            let first = cx.send_request(prompt(a.clone(), "cancelled question"));
            started_rx.await.expect("the first stream is blocked");
            let busy = cx
                .send_request(prompt(a.clone(), "overlapping question"))
                .block_task()
                .await
                .expect_err("overlap must fail");
            assert_eq!(busy.code, ErrorCode::INVALID_REQUEST);
            assert_eq!(busy.data, Some(serde_json::json!("session is busy")));
            let independent = cx
                .send_request(prompt(b.clone(), "independent question"))
                .block_task()
                .await?;
            assert_eq!(independent.stop_reason, StopReason::EndTurn);
            let update = updates_rx
                .try_recv()
                .expect("independent response text precedes response");
            assert_eq!(update.session_id, b);
            assert_eq!(
                chunk_text(&update.update).as_deref(),
                Some("independent answer")
            );

            cx.send_notification(CancelNotification::new(a.clone()))?;
            assert_eq!(first.block_task().await?.stop_reason, StopReason::Cancelled);
            dropped_rx
                .await
                .expect("cancellation drops the first stream");
            assert!(updates_rx.try_recv().is_err());

            let follow_up = cx
                .send_request(prompt(a, "follow up question"))
                .block_task()
                .await?;
            assert_eq!(follow_up.stop_reason, StopReason::EndTurn);
            let update = updates_rx
                .try_recv()
                .expect("follow-up text precedes response");
            assert_eq!(
                chunk_text(&update.update).as_deref(),
                Some("follow up answer")
            );
            assert!(updates_rx.try_recv().is_err());
            Ok(())
        }),
    )
    .await
    .expect("ACP cancellation test exceeded deadline")
    .expect("client connection failed");
    agent_task.abort();

    let contexts = inner.contexts();
    assert_eq!(contexts.len(), 2);
    assert_eq!(
        contexts[1].messages.len(),
        1,
        "cancelled turn must be rolled back"
    );
    assert!(
        serde_json::to_string(&contexts[1].messages)
            .unwrap()
            .contains("follow up question")
    );
}

#[tokio::test]
async fn cancel_immediately_after_prompt() {
    let (provider, _, _) = GatedProvider::new(FauxProvider::new());
    let (agent_ep, client_ep) = Channel::duplex();
    let agent_task = spawn_agent(agent_ep, make_factory(provider, Vec::new()), None);
    tokio::time::timeout(
        TIMEOUT,
        Client.v1().connect_with(client_ep, async move |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;
            let prompt = cx.send_request(PromptRequest::new(
                session.clone(),
                vec![ContentBlock::Text(TextContent::new("cancel immediately"))],
            ));
            cx.send_notification(CancelNotification::new(session))?;
            assert_eq!(
                prompt.block_task().await?.stop_reason,
                StopReason::Cancelled
            );
            Ok(())
        }),
    )
    .await
    .expect("immediate cancel exceeded deadline")
    .expect("client connection failed");
    agent_task.abort();
}

#[tokio::test]
async fn eof_releases_active_turn() {
    let inner = FauxProvider::new();
    let (gated, mut started_rx, dropped_rx) = GatedProvider::new(inner);

    let (agent_ep, client_ep) = Channel::duplex();
    let factory = make_factory(gated.clone(), Vec::new());
    let agent_task = spawn_agent(agent_ep, factory, None);

    let (updates_tx, _updates_rx) = mpsc::unbounded_channel::<SessionUpdate>();
    let (permission_tx, _permission_rx) = mpsc::unbounded_channel();

    let client = Client.v1();
    let client = client.on_receive_notification(
        async move |_notification: SessionNotification, _cx| {
            let _ = updates_tx.send(_notification.update);
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    );
    let client = client.on_receive_request(
        async move |request: RequestPermissionRequest, responder, cx| {
            cx.spawn(handle_permission(request, responder, permission_tx.clone()))
        },
        agent_client_protocol::on_receive_request!(),
    );

    // The client drives the handshake, fires an active prompt, waits until
    // its stream is blocked, then vanishes mid-turn.
    tokio::time::timeout(
        TIMEOUT,
        client.connect_with(client_ep, async move |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;

            let session_id = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;

            // Publish without awaiting a response and without cancelling on
            // drop, so the prompt stays active across the disconnect.
            cx.prepare_request(PromptRequest::new(
                session_id.clone(),
                vec![ContentBlock::Text(TextContent::new(
                    "active question".to_string(),
                ))],
            ))
            .detach()?;

            // Wait until the turn is genuinely blocked on the provider.
            tokio::time::timeout(TIMEOUT, &mut started_rx)
                .await
                .expect("active stream never started")
                .expect("started signal");

            // Return: the connection shuts down and the client endpoint is
            // dropped while the turn is still active.
            Ok(())
        }),
    )
    .await
    .expect("ACP conversation exceeded deadline")
    .expect("client connection failed");

    // EOF cancels the active turn, which drops the provider stream.
    tokio::time::timeout(TIMEOUT, dropped_rx)
        .await
        .expect("EOF did not release the active turn")
        .expect("dropped signal");

    // Both ends of the peer transport are gone. The SDK may report a send
    // error if it tried to deliver the cancelled response during teardown.
    let _connection_result = tokio::time::timeout(TIMEOUT, agent_task)
        .await
        .expect("agent did not exit at EOF")
        .expect("agent task panicked");
}

// ─────────────────────────────────────────────────────────────────────────────
// TEST-005: bad requests and error hygiene
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rejects_bad_requests_without_leaking_provider_errors() {
    let provider = FauxProvider::new();

    // A provider error carrying a secret string that must never surface.
    const SECRET: &str = "secret-provider-detail-xyz";
    provider.set_responses(vec![
        FauxResponse::Text("recovered".into(), crate::ai::types::StopReason::Stop),
        FauxResponse::Error(SECRET.into()),
    ]);
    let calls = Arc::new(AtomicU32::new(0));
    let factory_calls = calls.clone();
    let make_agent = make_factory(provider.clone(), Vec::new());
    let factory = move || {
        factory_calls.fetch_add(1, Ordering::SeqCst);
        make_agent()
    };
    let (agent_ep, client_ep) = Channel::duplex();
    let agent_task = spawn_agent(agent_ep, factory, None);
    let (updates_tx, _updates_rx) = mpsc::unbounded_channel::<SessionUpdate>();
    let (permission_tx, _permission_rx) = mpsc::unbounded_channel();

    let client = Client.v1();
    let client = client.on_receive_notification(
        async move |_notification: SessionNotification, _cx| {
            let _ = updates_tx.send(_notification.update);
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    );
    let client = client.on_receive_request(
        async move |request: RequestPermissionRequest, responder, cx| {
            cx.spawn(handle_permission(request, responder, permission_tx.clone()))
        },
        agent_client_protocol::on_receive_request!(),
    );

    tokio::time::timeout(
        TIMEOUT,
        client.connect_with(client_ep, async move |cx| {
            let early = cx
                .send_request(PromptRequest::new(
                    SessionId::new("uninitialized"),
                    vec![ContentBlock::Text(TextContent::new("early prompt"))],
                ))
                .block_task()
                .await
                .expect_err("prompt must wait for initialization");
            assert_eq!(early.code, ErrorCode::INVALID_REQUEST);

            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;

            for rejected in [
                NewSessionRequest::new("relative"),
                NewSessionRequest::new(std::env::current_exe().unwrap()),
                NewSessionRequest::new(test_cwd()).mcp_servers(vec![McpServer::Stdio(
                    McpServerStdio::new("client-fixture", "unused-fixture-command"),
                )]),
            ] {
                let error = cx
                    .send_request(rejected)
                    .block_task()
                    .await
                    .expect_err("invalid session setup");
                assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    0,
                    "rejection must not invoke the factory"
                );
            }

            let session_id = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;

            assert_eq!(calls.load(Ordering::SeqCst), 1);

            // Empty prompt is rejected before any provider work.
            let error = cx
                .send_request(PromptRequest::new(session_id.clone(), Vec::new()))
                .block_task()
                .await
                .expect_err("empty prompt is rejected");
            assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
            assert!(
                !serde_json::to_string(&error)
                    .expect("error serializes")
                    .contains(SECRET),
                "empty prompt error leaks provider detail",
            );

            // An unsupported content block is rejected.
            let error = cx
                .send_request(PromptRequest::new(
                    session_id.clone(),
                    vec![ContentBlock::Image(ImageContent::new(
                        "Zm9v".to_string(),
                        "image/png".to_string(),
                    ))],
                ))
                .block_task()
                .await
                .expect_err("unsupported block is rejected");
            assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

            // A prompt for an unknown session is rejected.
            let error = cx
                .send_request(PromptRequest::new(
                    SessionId::new("00000000-0000-4000-8000-000000000000"),
                    vec![ContentBlock::Text(TextContent::new("hi".to_string()))],
                ))
                .block_task()
                .await
                .expect_err("unknown session is rejected");
            assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

            // An unregistered method is answered by the SDK, not the agent.
            let error = cx
                .send_request(LoadSessionRequest::new(session_id.clone(), test_cwd()))
                .block_task()
                .await
                .expect_err("session/load is unregistered");
            assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);

            // A provider error becomes a fixed internal error that never
            // carries the provider's message.
            let error = cx
                .send_request(PromptRequest::new(
                    session_id.clone(),
                    vec![ContentBlock::Text(TextContent::new(
                        "trigger provider error".to_string(),
                    ))],
                ))
                .block_task()
                .await
                .expect_err("provider error fails the turn");
            assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);

            let serialized = serde_json::to_string(&error).expect("error serializes");
            assert!(
                !serialized.contains(SECRET),
                "internal error leaks the provider message: {serialized}",
            );

            let response = cx
                .send_request(PromptRequest::new(
                    session_id,
                    vec![ContentBlock::Text(TextContent::new(
                        "follow up after failure",
                    ))],
                ))
                .block_task()
                .await?;
            assert_eq!(response.stop_reason, StopReason::EndTurn);

            Ok(())
        }),
    )
    .await
    .expect("ACP conversation exceeded deadline")
    .expect("client connection failed");

    let contexts = provider.contexts();
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[1].messages.len(), 1);
    assert!(
        !serde_json::to_string(&contexts[1].messages)
            .unwrap()
            .contains("trigger provider error")
    );
    agent_task.abort();
}

/// Queue a tool call with a reused provider ID and a model-only label.
fn echo_call(text: &str) -> FauxResponse {
    FauxResponse::ToolCall(
        "same-provider-id".into(),
        "echo".into(),
        serde_json::json!({"text": text, "__tool_call_label": "internal label"}),
        crate::ai::types::StopReason::ToolUse,
    )
}

/// Assert a terminal or in-progress update for exactly this tool call.
async fn expect_tool_status(
    updates: &mut mpsc::UnboundedReceiver<SessionUpdate>,
    call_id: &str,
    status: ToolCallStatus,
) {
    let update = tokio::time::timeout(TIMEOUT, updates.recv())
        .await
        .unwrap()
        .unwrap();
    let SessionUpdate::ToolCallUpdate(update) = update else {
        panic!("expected a tool status update, got {update:?}");
    };
    assert_eq!(update.tool_call_id.0.as_ref(), call_id);
    assert_eq!(update.fields.status, Some(status));
    assert!(update.fields.raw_input.is_none());
    assert!(update.fields.raw_output.is_none());
}

#[tokio::test]
async fn tools_require_single_use_approval() {
    let cases = [
        (
            "first",
            Some(PermissionReply::AllowOnce),
            true,
            ToolCallStatus::Completed,
        ),
        (
            "second",
            Some(PermissionReply::AllowOnce),
            true,
            ToolCallStatus::Completed,
        ),
        (
            "denied",
            Some(PermissionReply::RejectOnce),
            false,
            ToolCallStatus::Failed,
        ),
        (
            "unknown",
            Some(PermissionReply::Selected("allow_always".into())),
            false,
            ToolCallStatus::Failed,
        ),
        (
            "peer_error",
            Some(PermissionReply::PeerError),
            false,
            ToolCallStatus::Failed,
        ),
        (
            "cancelled",
            Some(PermissionReply::Cancelled),
            false,
            ToolCallStatus::Failed,
        ),
        ("too_late", None, false, ToolCallStatus::Failed),
        (
            "fail",
            Some(PermissionReply::AllowOnce),
            true,
            ToolCallStatus::Failed,
        ),
    ];
    let provider = FauxProvider::new();
    let mut responses = vec![FauxResponse::Text(
        "done".into(),
        crate::ai::types::StopReason::Stop,
    )];
    responses.extend(cases.iter().rev().map(|(text, _, _, _)| echo_call(text)));
    provider.set_responses(responses);

    let tool = Arc::new(EchoTool::default());
    let counter = tool.clone();
    let (agent_ep, client_ep) = Channel::duplex();
    let agent_task = spawn_agent(
        agent_ep,
        make_factory(provider.clone(), vec![tool.clone()]),
        Some(test_cwd().canonicalize().unwrap()),
    );
    let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
    let (permission_tx, mut permission_rx) = mpsc::unbounded_channel();
    let client = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                let _ = updates_tx.send(notification.update);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, cx| {
                cx.spawn(handle_permission(request, responder, permission_tx.clone()))
            },
            agent_client_protocol::on_receive_request!(),
        );

    tokio::time::timeout(
        TIMEOUT,
        client.connect_with(client_ep, async move |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;
            let sent = cx.send_request(PromptRequest::new(
                session.clone(),
                vec![ContentBlock::Text(TextContent::new("exercise approvals"))],
            ));
            let mut call_ids = std::collections::HashSet::new();
            let mut executions = 0;
            for (text, reply, executes, status) in cases {
                let request = permission_rx.recv().await.expect("permission request");
                assert_eq!(request.session_id, session);
                assert_eq!(request.name.as_deref(), Some("echo"));
                assert_eq!(request.option_ids, ["allow_once", "reject_once"]);
                assert_eq!(request.raw_input, Some(serde_json::json!({"text": text})));
                assert!(call_ids.insert(request.tool_call_id.clone()));
                let SessionUpdate::ToolCall(pending) = updates_rx
                    .try_recv()
                    .expect("pending precedes permission request")
                else {
                    panic!("expected pending tool call");
                };
                assert_eq!(pending.status, ToolCallStatus::Pending);
                assert_eq!(pending.tool_call_id.0.as_ref(), request.tool_call_id);
                assert!(pending.raw_input.is_none());
                assert_eq!(counter.executions.load(Ordering::SeqCst), executions);
                let late_decision = if let Some(reply) = reply {
                    request.decision.send(reply).expect("decision delivered");
                    None
                } else {
                    Some(request.decision)
                };
                if executes {
                    expect_tool_status(
                        &mut updates_rx,
                        &request.tool_call_id,
                        ToolCallStatus::InProgress,
                    )
                    .await;
                    executions += 1;
                }
                expect_tool_status(&mut updates_rx, &request.tool_call_id, status).await;
                assert_eq!(counter.executions.load(Ordering::SeqCst), executions);
                if let Some(decision) = late_decision {
                    let _ = decision.send(PermissionReply::AllowOnce);
                }
            }
            assert_eq!(sent.block_task().await?.stop_reason, StopReason::EndTurn);
            assert!(matches!(
                updates_rx.try_recv(),
                Ok(SessionUpdate::AgentMessageChunk(_))
            ));
            assert!(updates_rx.try_recv().is_err());
            Ok(())
        }),
    )
    .await
    .expect("ACP test exceeded deadline")
    .expect("client connection failed");
    agent_task.abort();

    assert_eq!(tool.executions.load(Ordering::SeqCst), 3);
    let contexts = provider.contexts();
    for (context, expected) in contexts.iter().skip(1).zip([
        "native result: first",
        "native result: second",
        "Tool permission denied",
        "Tool permission denied",
        "Tool permission denied",
        "Tool permission denied",
        "Tool permission denied",
        "fixture internal failure",
    ]) {
        let Some(Message::ToolResult(result)) = context.messages.last() else {
            panic!("expected native tool result in the provider context");
        };
        assert_eq!(result.tool_call_id, "same-provider-id");
        assert_eq!(result.content[0].text, expected);
    }
    assert_eq!(contexts.len(), 9);
}

async fn cancel_tool_turn(during_execution: bool) {
    let provider = FauxProvider::new();
    provider.set_responses(vec![echo_call("cancel")]);
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let tool = Arc::new(EchoTool {
        executions: AtomicU32::new(0),
        started: Some(started_tx),
    });
    let (agent_ep, client_ep) = Channel::duplex();
    let agent_task = spawn_agent(
        agent_ep,
        make_factory(provider, vec![tool.clone()]),
        Some(test_cwd().canonicalize().unwrap()),
    );
    let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
    let (permission_tx, mut permission_rx) = mpsc::unbounded_channel();
    let client = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                let _ = updates_tx.send(notification.update);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, cx| {
                cx.spawn(handle_permission(request, responder, permission_tx.clone()))
            },
            agent_client_protocol::on_receive_request!(),
        );

    tokio::time::timeout(
        TIMEOUT,
        client.connect_with(client_ep, async move |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let session_id = cx
                .send_request(NewSessionRequest::new(test_cwd()))
                .block_task()
                .await?
                .session_id;
            let sent = cx.send_request(PromptRequest::new(
                session_id.clone(),
                vec![ContentBlock::Text(TextContent::new("run a tool"))],
            ));

            let request = permission_rx.recv().await.expect("permission request");
            assert_eq!(request.session_id, session_id);
            assert!(matches!(
                updates_rx.try_recv(),
                Ok(SessionUpdate::ToolCall(_))
            ));
            let late_decision = if during_execution {
                request
                    .decision
                    .send(PermissionReply::AllowOnce)
                    .expect("decision delivered");
                started_rx.recv().await.expect("tool started");
                expect_tool_status(
                    &mut updates_rx,
                    &request.tool_call_id,
                    ToolCallStatus::InProgress,
                )
                .await;
                None
            } else {
                Some(request.decision)
            };
            cx.send_notification(CancelNotification::new(session_id))?;
            assert_eq!(sent.block_task().await?.stop_reason, StopReason::Cancelled);
            let SessionUpdate::ToolCallUpdate(update) = updates_rx
                .try_recv()
                .expect("failed update before prompt response")
            else {
                panic!("expected failed tool status");
            };
            assert_eq!(update.tool_call_id.0.as_ref(), request.tool_call_id);
            assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
            assert!(updates_rx.try_recv().is_err());
            if let Some(decision) = late_decision {
                let _ = decision.send(PermissionReply::AllowOnce);
            }
            Ok(())
        }),
    )
    .await
    .expect("ACP cancellation test exceeded deadline")
    .expect("client connection failed");
    assert_eq!(
        tool.executions.load(Ordering::SeqCst),
        u32::from(during_execution)
    );
    agent_task.abort();
}

#[tokio::test]
async fn cancel_during_permission_wait() {
    cancel_tool_turn(false).await;
}

#[tokio::test]
async fn cancel_during_tool_execution() {
    cancel_tool_turn(true).await;
}

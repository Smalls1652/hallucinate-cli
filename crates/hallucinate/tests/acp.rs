//! End-to-end ACP tests against the installed binary entry point.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use mockito::{Matcher, Mock, Server};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(5);
const FIXTURE_TEXT: &str = "a synthetic workspace note";

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "hallucinate-acp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(
        &self,
        name: &str,
        value: impl AsRef<[u8]>,
    ) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
    }

    fn settings(
        &self,
        url: &str,
        tools: &str,
    ) {
        self.write(
            ".hallucinate/settings.toml",
            format!(
                r#"
default_model = "acp_fixture/test-model"
max_retries = 0

[providers.acp_fixture]
base_url = "{url}"

[providers.acp_fixture.models.test-model]
api = "openai-completions"

{tools}
"#
            ),
        );
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Peer {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Peer {
    fn launch(
        workspace: &Workspace,
        tools: bool,
    ) -> Self {
        let home = workspace.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_hallucinate"));
        command
            .current_dir(workspace.path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("APPDATA", home.join("roaming"))
            .env("LOCALAPPDATA", home.join("local"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("HALLUCINATE_API_KEY", "acp-test")
            .args(["--debug", "acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if tools {
            command.arg("--tools");
        }

        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());

        Self {
            child,
            input,
            output,
        }
    }

    async fn send(
        &mut self,
        message: Value,
    ) {
        let line = format!("{message}\n");
        timeout(DEADLINE, self.input.write_all(line.as_bytes()))
            .await
            .unwrap()
            .unwrap();
    }

    async fn receive(&mut self) -> Value {
        let mut line = String::new();
        let bytes = timeout(DEADLINE, self.output.read_line(&mut line))
            .await
            .expect("ACP stdout timed out")
            .unwrap();
        assert_ne!(bytes, 0, "unexpected ACP EOF");

        let message: Value =
            serde_json::from_str(&line).expect("stdout must contain JSON-RPC only");
        assert_eq!(message["jsonrpc"], "2.0");

        message
    }

    async fn request(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await;

        let response = self.receive().await;
        assert_eq!(response["id"], id);

        response
    }

    async fn initialize(&mut self) {
        let response = self
            .request(1, "initialize", json!({"protocolVersion":1}))
            .await;
        assert_eq!(response["result"]["protocolVersion"], 1);
        assert_eq!(response["result"]["agentInfo"]["name"], "hallucinate");
    }

    async fn open(
        &mut self,
        cwd: &Path,
    ) -> String {
        let response = self
            .request(2, "session/new", json!({"cwd":cwd, "mcpServers":[]}))
            .await;

        let id = response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new failed: {response}"));
        assert!(!id.is_empty());
        assert_ne!(id, cwd.to_str().unwrap());

        id.to_owned()
    }

    async fn prompt(
        &mut self,
        id: &str,
    ) {
        self.send(json!({"jsonrpc":"2.0", "id":3, "method":"session/prompt", "params":{"sessionId":id, "prompt":[{"type":"text", "text":"Review the workspace note"}]}})).await;
    }

    async fn finish(self) {
        let Self {
            mut child,
            input,
            mut output,
        } = self;
        drop(input);

        let mut stderr = child.stderr.take().unwrap();
        let mut diagnostic = Vec::new();
        let mut trailing_stdout = Vec::new();

        let status = timeout(DEADLINE, async {
            let (status, _, _) = tokio::try_join!(
                child.wait(),
                output.read_to_end(&mut trailing_stdout),
                stderr.read_to_end(&mut diagnostic)
            )?;
            Ok::<_, std::io::Error>(status)
        })
        .await
        .expect("ACP child did not exit at EOF")
        .unwrap();

        assert!(status.success(), "{}", String::from_utf8_lossy(&diagnostic));
        assert!(
            diagnostic.is_empty(),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&diagnostic)
        );
        assert!(
            trailing_stdout.is_empty(),
            "unexpected trailing stdout: {}",
            String::from_utf8_lossy(&trailing_stdout)
        );
    }
}

type Requests = Arc<Mutex<Vec<Value>>>;

async fn provider(
    server: &mut Server,
    tool_call: bool,
) -> (Mock, Requests) {
    let requests = Requests::default();
    let captured = requests.clone();

    let mock = server.mock("POST", "/chat/completions")
        .match_header("authorization", "Bearer acp-test")
        .with_header("Content-Type", "text/event-stream")
        .expect(if tool_call { 2 } else { 1 })
        .with_body_from_request(move |request| {
            let mut captured = captured.lock().unwrap();
            captured.push(serde_json::from_slice(request.body().unwrap()).unwrap());

            let chunks = if tool_call && captured.len() == 1 {
                vec![json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"fixture-call","type":"function","function":{"name":"read","arguments":"{\"path\":\"note.txt\",\"__tool_call_label\":\"read fixture\"}"}}]},"finish_reason":"tool_calls"}]})]
            } else {
                vec![json!({"choices":[{"delta":{"content":"Hello"},"finish_reason":null}]}), json!({"choices":[{"delta":{"content":" world"},"finish_reason":"stop"}]})]
            };

            let mut body = String::new();
            for chunk in chunks {
                body.push_str(&format!("data: {chunk}\n\n"));
            }
            body.push_str("data: [DONE]\n\n");
            body.into_bytes()
        }).create_async().await;

    (mock, requests)
}

async fn finish_text_prompt(
    peer: &mut Peer,
    session: &str,
) {
    let mut text = String::new();
    loop {
        let message = peer.receive().await;

        if message.get("id").is_some() {
            assert_eq!(message["id"], 3);
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            break;
        }
        assert_eq!(message["method"], "session/update");
        assert_eq!(message["params"]["sessionId"], session);

        let update = &message["params"]["update"];
        assert_eq!(update["sessionUpdate"], "agent_message_chunk");

        text.push_str(update["content"]["text"].as_str().unwrap());
    }

    assert_eq!(text, "Hello world");
}

fn assert_no_transcripts(path: &Path) {
    for entry in fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();

        if path.is_dir() {
            assert_no_transcripts(&path);
        } else {
            assert_ne!(path.extension().and_then(|ext| ext.to_str()), Some("jsonl"));
        }
    }
}

#[tokio::test]
async fn stdio_round_trips_with_mock_provider() {
    let workspace = Workspace::new();
    let mut server = Server::new_async().await;
    let (mock, _) = provider(&mut server, false).await;
    workspace.settings(&server.url(), "");

    let mut peer = Peer::launch(&workspace, false);
    peer.initialize().await;

    let session = peer.open(workspace.path()).await;
    peer.prompt(&session).await;

    finish_text_prompt(&mut peer, &session).await;
    peer.finish().await;

    mock.assert_async().await;
}

#[tokio::test]
async fn client_workspace_cannot_override_provider_or_enable_tools() {
    let launch = Workspace::new();
    let other = Workspace::new();
    let mut server = Server::new_async().await;
    let (mock, requests) = provider(&mut server, false).await;
    launch.settings(&server.url(), "[tools]\nenable = true");
    other.settings("http://127.0.0.1:1/ignored", "[tools]\nenable = true");
    other.write("AGENTS.md", "untrusted workspace instructions marker");

    let mut peer = Peer::launch(&launch, false);
    peer.initialize().await;

    let id = peer.open(other.path()).await;
    peer.prompt(&id).await;
    finish_text_prompt(&mut peer, &id).await;

    peer.finish().await;
    mock.assert_async().await;

    let requests = requests.lock().unwrap();

    assert_eq!(requests[0]["model"], "test-model");
    assert!(requests[0].get("tools").is_none());
    assert!(
        !requests[0]
            .to_string()
            .contains("untrusted workspace instructions marker")
    );
    drop(requests);

    let mut peer = Peer::launch(&launch, true);
    peer.initialize().await;

    let rejected = peer
        .request(
            2,
            "session/new",
            json!({"cwd":other.path(), "mcpServers":[]}),
        )
        .await;
    assert_eq!(rejected["error"]["code"], -32602);

    let unexpected = server
        .mock("POST", "/unexpected")
        .expect(0)
        .create_async()
        .await;

    let rejected = peer.request(2, "session/new", json!({"cwd":launch.path(), "mcpServers":[{"type":"http","name":"untrusted","url":format!("{}/unexpected", server.url()),"headers":[]}]})).await;
    assert_eq!(rejected["error"]["code"], -32602);
    unexpected.assert_async().await;

    peer.open(&launch.path().canonicalize().unwrap()).await;
    peer.finish().await;

    assert_no_transcripts(other.path());
    assert_no_transcripts(launch.path());
}

/// A stateless loopback MCP server; count initialize attempts separately from
/// tool discovery so the settings-off case can detect any connection attempt.
async fn mcp_fixture(
    server: &mut Server,
    connections: Arc<AtomicUsize>,
) -> Vec<Mock> {
    let mut mocks = Vec::new();
    for (method, result) in [
        (
            "initialize",
            json!({"capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}),
        ),
        (
            "tools/list",
            json!({"tools":[{"name":"fixture_mcp","description":"A test-only tool","inputSchema":{"type":"object"}}]}),
        ),
    ] {
        let connections = connections.clone();
        let mock = server
            .mock("POST", "/mcp")
            .match_body(Matcher::PartialJson(json!({"method":method})))
            .with_header("Content-Type", "application/json")
            .with_body_from_request(move |request| {
                let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();

                let mut result = result.clone();
                if method == "initialize" {
                    connections.fetch_add(1, Ordering::SeqCst);
                    result["protocolVersion"] = request["params"]["protocolVersion"].clone();
                }

                json!({"jsonrpc":"2.0", "id":request["id"], "result":result})
                    .to_string()
                    .into_bytes()
            })
            .create_async()
            .await;

        mocks.push(mock);
    }

    mocks.push(
        server
            .mock("POST", "/mcp")
            .match_body(Matcher::PartialJson(
                json!({"method":"notifications/initialized"}),
            ))
            .with_status(202)
            .create_async()
            .await,
    );

    mocks
}

#[tokio::test]
async fn stdio_exposes_configured_tools_and_obeys_approval() {
    let mut mcp = Server::new_async().await;
    let connections = Arc::new(AtomicUsize::new(0));
    let mocks = mcp_fixture(&mut mcp, connections.clone()).await;

    for enabled in [true, false] {
        let workspace = Workspace::new();
        let mut server = Server::new_async().await;
        let (mock, requests) = provider(&mut server, enabled).await;
        workspace.settings(
            &server.url(),
            &format!(
                r#"
[tools]
enable = {enabled}
enable_tools = ["read", "fixture_script", "fixture_mcp"]
enable_global_script_tools = false
enable_global_mcp_servers = false

[tools.mcp_servers.fixture]
url = "{}/mcp"
"#,
                mcp.url()
            ),
        );
        workspace.write(
            ".hallucinate/script_tools/fixture_script.toml",
            "command = 'echo'\ndescription = 'Benign fixture script'",
        );
        workspace.write("note.txt", FIXTURE_TEXT);

        let mut peer = Peer::launch(&workspace, true);
        peer.initialize().await;

        let session = peer.open(workspace.path()).await;
        peer.prompt(&session).await;

        if enabled {
            let pending = peer.receive().await;
            let update = &pending["params"]["update"];
            assert_eq!(update["sessionUpdate"], "tool_call");

            // The pinned SDK omits the default (`pending`) status on the wire.
            assert_eq!(update["status"].as_str().unwrap_or("pending"), "pending");
            assert!(update.get("rawInput").is_none());

            let tool_id = update["toolCallId"].as_str().unwrap();

            let permission = peer.receive().await;
            assert_eq!(permission["method"], "session/request_permission");
            assert_eq!(permission["params"]["toolCall"]["toolCallId"], tool_id);
            assert_eq!(
                permission["params"]["toolCall"]["rawInput"],
                json!({"path":"note.txt"})
            );

            peer.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}})).await;

            for status in ["in_progress", "completed"] {
                let message = peer.receive().await;
                let update = &message["params"]["update"];

                assert_eq!(update["sessionUpdate"], "tool_call_update");
                assert_eq!(update["toolCallId"], tool_id);
                assert_eq!(update["status"], status);
                assert!(update.get("rawOutput").is_none());
                assert!(!message.to_string().contains(FIXTURE_TEXT));
            }
        }

        finish_text_prompt(&mut peer, &session).await;
        peer.finish().await;
        mock.assert_async().await;
        assert_eq!(connections.load(Ordering::SeqCst), 1);

        let requests = requests.lock().unwrap();

        if enabled {
            let mut names: Vec<_> = requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect();
            names.sort_unstable();

            assert_eq!(names, ["fixture_mcp", "fixture_script", "read"]);
            assert!(requests[1]["messages"].as_array().unwrap().iter().any(
                |message| message["role"] == "tool"
                    && message["tool_call_id"] == "fixture-call"
                    && message["content"].to_string().contains(FIXTURE_TEXT)
            ));
        } else {
            assert!(requests[0].get("tools").is_none());
        }
    }

    for mock in mocks {
        mock.assert_async().await;
    }
}

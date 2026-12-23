# CLI Usage Guide

Practical guide to using the `hallucinate` CLI across all run modes.

## Overview

`hallucinate` uses a **subcommand-based** architecture. Running the binary without a subcommand enters interactive TUI mode by default.

```bash
hallucinate              # Interactive TUI (default)
hallucinate prompt <msg> # One-shot prompt
hallucinate acp          # Agent Client Protocol v1 over stdin/stdout
hallucinate rpc          # RPC mode — JSON-RPC over stdin/stdout
hallucinate auth         # Auth management subcommand
```

Options are specified on the relevant command. See `hallucinate prompt --help`, `hallucinate acp --help`, or `hallucinate rpc --help` for subcommand options.

---

## Global Options

These flags configure the default interactive mode; some also have counterparts on subcommands.

| Flag | Description |
| --- | --- |
| `-m, --model <MODEL>` | Model selector — a configured model ID or `provider/model` pair. |
| `--api-key <KEY>` | API key override. Falls back to `HALLUCINATE_API_KEY` or `OPENAI_API_KEY`. |
| `--base-url <URL>` | Base URL for the API (OpenAI-compatible providers). |
| `--shell <PATH>` | Shell executable for the shell tool. Overrides the settings file and `$SHELL`. |
| `--session <ID>` | Resume a persisted session (interactive mode). |
| `--max-tokens <N>` | Maximum number of tokens in the response. |
| `--thinking` | Show model thinking/reasoning output. Overrides the settings file. |
| `--reasoning-effort <none\|low\|medium\|high\|xhigh\|max>` | Set reasoning effort for a supported model. |
| `--temperature <N>` | Sampling temperature (0.0 – 2.0). |
| `--system-prompt <TEXT>` | Custom system prompt to use. |
| `--image <PATH>` | Attach an image (repeatable). |
| `--skill <PATH>` | Load a skill Markdown file or directory (repeatable). |
| `--no-skills` | Disable automatic skill discovery. |
| `--prompt-template <PATH>` | Load a prompt template file or directory (repeatable). |
| `--no-prompt-templates` | Disable automatic template discovery. |
| `--debug` | Write diagnostic logs to the application cache directory. |

---

## Interactive Mode

Running `hallucinate` without a subcommand launches the full terminal UI with:

- Syntax-highlighted markdown rendering
- Multi-line editor with word-level cursor navigation, undo/redo, and Shift+Enter for newlines
- Keyboard-driven session picker and model picker overlays
- Slash-command autocomplete (accept with Enter)
- Session management with fork support

### Starting a Session

```bash
hallucinate
```

The agent loads your configured `default_model` and any project-local instructions from `AGENTS.md`.

### Resuming a Session

```bash
hallucinate --session <session-id>
```

Or use the `/resume` slash command inside the TUI (without arguments it lists saved sessions).

### Slash Commands

All commands are entered in the editor input prefixed with `/`. The first whitespace-delimited token after `/` is the command name; everything after is the argument.

| Command | Usage | Description |
| --- | --- | --- |
| `/help` | — | Show this list of commands. |
| `/auth` | `<list\|set\|remove> [provider] [key]` | Manage API keys. |
| `/new` | `[title]` | Create and switch to a new session. |
| `/resume` | `[id]` | List saved sessions or resume one by ID. |
| `/fork` | — | Fork the current session. |
| `/delete` | `[id]` | Delete a saved session. |
| `/name` | `[name]` | Set or clear the current session name. |
| `/session` | — | Show current session information. |
| `/prompts` | — | List prompt templates. |
| `/skills` | — | Select skill attachments for the next message. |
| `/model` | `[provider/model]` | Open the model picker or switch directly. |
| `/thinking` | `[on\|off]` | Toggle model thinking/reasoning output. |
| `/reasoning-effort` | `<none\|low\|medium\|high\|xhigh\|max>` | Set model reasoning effort. |
| `/compact` | — | Compact the current context. |
| `/reload` | — | Reload prompt templates and system prompt files. |
| `/stop` | — | Cancel the running response. |
| `/quit` | — | Exit the interactive session. |

### Skill Attachments

Use `/skills` with no arguments, or press **Alt+S** to open the picker without changing your draft. It lists every loaded skill, including skills available only by explicit selection. Use **Up/Down**, **Page Up/Page Down**, or **Home/End** to move; type to filter names and descriptions (case-insensitive), and use **Backspace** to edit the filter. **Space** toggles the highlighted skill, **Enter** applies the selection, and **Esc** discards picker changes. Filtering doesn't deselect hidden skills. To clear the selection, uncheck all skills and press **Enter**.

The composer shows pending attachments above the editor. Their current file contents are appended to the next successfully submitted non-empty message, after any prompt-template expansion. A busy response or a read or save error leaves your draft and attachments intact for retry. Commands don't send the attachments. Switching sessions or exiting discards unsent attachments.

The transcript, copy-message view, and saved session include the attached instructions. Editor history keeps the original draft during the current run; when recalling saved messages after resuming, history may include their attached instructions. The former `/skill:<name>` syntax is now treated as ordinary text, not as a skill invocation.

### Keyboard Shortcuts

#### Editor Input

| Shortcut | Action |
| --- | --- |
| **Enter** | Send the message. |
| **Shift+Enter / Alt+Enter** | Insert a newline in the editor (send with Enter). |
| **Ctrl+U** | Undo. |
| **Ctrl+Left / Ctrl+Right** | Move cursor by word. |
| **Esc** | Cancel the editor input (clears it). |

#### Slash-Command Autocomplete

When you type `/` the editor shows matching commands and templates. While the completion popup is active:

| Shortcut | Action |
| --- | --- |
| **Tab / Enter** | Accept the selected completion. |
| **Up / Down** | Navigate the completion list. |

#### Transcript Navigation

| Shortcut | Action |
| --- | --- |
| **Up arrow** | Scroll transcript up (when editor is not multiline). |
| **Down arrow** | Scroll transcript down (when editor is not multiline). |
| **Ctrl+End** | Jump to the bottom of the transcript and follow new messages. |
| **Mouse wheel / trackpad** | Scroll the transcript. |
| **Click + drag** | Select transcript text. |
| **Ctrl+C** (when text is selected) | Copy the selected transcript text to the host clipboard. |

> On macOS, **Cmd+C** copies selected transcript text instead of interrupting the response.

#### Global Shortcuts

| Shortcut | Action |
| --- | --- |
| **Alt+M** | Open the model picker overlay. |
| **Alt+R** | Open the session picker overlay. |
| **Alt+P** | Open the prompt template picker overlay. |
| **Alt+S** | Open the skill attachment picker without changing the draft. |
| **Alt+T** | Toggle model thinking/reasoning output. |
| **Alt+O** | Toggle full / compact tool output display. |
| **Shift+Alt+N** | Create a new empty session. |
| **Alt+K** | Navigate to the previous message in the editor history. |
| **Alt+J** | Navigate to the next message in the editor history. |
| **Ctrl+C** | Cancel the running agent response (does not quit). |
| **Esc** (while response is running) | Cancel the running response, keeping editor contents intact. |

#### Picker Overlays

While any picker (model, session, or prompt) is open, you can start typing to filter items in the picker. To navigate the picker, use these keys:

| Shortcut | Action |
| --- | --- |
| **Up / Down** | Navigate the picker list. |
| **Enter** | Select the highlighted item and close the picker. |
| **Esc** | Close the picker without selecting. |

---

## Prompt Mode

Prompt mode sends a one-shot prompt and prints the response to stdout without saving a session. By default it waits for the complete response and does not use tools or skills.

```bash
hallucinate prompt "Explain Rust ownership"
hallucinate prompt -m openai/gpt-4o --image screenshot.png "What is in this image?"
hallucinate prompt --pretty "Summarize the key points"
```

Use `--stream` to run the full agent loop, including the system prompt, project instructions, and configured built-in, script, and MCP tools. Skills are discovered according to the settings; use `--skill` to add paths or `--no-skills` to disable automatic discovery. Tool enable/disable settings are respected. Tool names, inputs, and success or failure are shown together on stderr after each call completes, with color when stderr is a supported terminal (`NO_COLOR` disables it); tool output and reasoning are not displayed. Tool inputs can contain sensitive information. Assistant text is written to stdout, with Markdown rendered in terminals as complete blocks arrive. When stdout is redirected, raw Markdown is streamed immediately without ANSI codes. No session is saved. `--pretty` cannot be combined with `--stream`.

```bash
hallucinate prompt --stream "What files are in the current directory?"
hallucinate prompt --stream --skill ./skills/git/SKILL.md "Review this diff"
hallucinate prompt --stream --no-skills "Inspect this project"
```

---

## Agent Client Protocol Mode

An editor or another ACP client can launch Hallucinate as a subprocess. A generic launch configuration is:

```json
{"command":"hallucinate","args":["acp"]}
```

Hallucinate reads your normal user settings and the `.hallucinate/settings.toml` in the directory where the process was launched. It uses the usual provider credential resolution (for example, `HALLUCINATE_API_KEY` in the subprocess environment or a key stored via `hallucinate auth`). ACP itself has no authentication and opens no network listener. You can override the launch model or provider URL, for example with `hallucinate acp --model openai/gpt-4o` or `--base-url`.

The client sends `initialize` (protocol version `1`), then `session/new` with an absolute, existing `cwd`, then `session/prompt` with the returned session ID. Prompts support text and resource links; link URIs are treated as text, not fetched automatically. Assistant text arrives via `session/update` before the prompt response. The configured provider receives prompt content and, when tools are used, their results. `--debug` has no effect in ACP mode.

### Opting in to tools

```bash
hallucinate acp --tools
```

Tools are off by default. Both `--tools` and `tools.enable = true` in local settings are required to expose configured built-in, script, and MCP tools, subject to the usual tool allow and deny lists. With tools enabled, `session/new` must name the same directory as the process launch directory after canonicalization. Only that launch directory supplies project `AGENTS.md` instructions and the tool working directory. With tools disabled, the requested directory is validated but does not supply settings, instructions, or tools.

Use a trusted client that shows each tool's effective arguments and gets explicit operator approval. For example, when reviewing a local workspace, approve a `read` of the specific file you want reviewed. Every call starts as `pending`; the client receives `session/request_permission`, and only **Allow once** permits execution. Approval never carries over to another call. Rejection, an unrecognized reply, or no reply within 30 seconds denies the call. Tools run with normal process permissions: the launch-directory check is not a sandbox. Locally configured MCP servers may connect during session setup, before any tool call is approved.

The client can send `session/cancel` during a prompt. Cancellation discards the interrupted turn from conversation history, but cannot undo an action a tool has already taken. Sessions are in-memory only, with up to 64 per connection, and disappear on disconnect. Automatic compaction is disabled; the provider's context limit still applies to long conversations.

This is a subset of ACP v1. It does not support ACP v2, ACP registry/installation packaging, images, audio, embedded resources, persisted sessions or resume/load/list/close operations, or in-session model switching. Client-supplied MCP servers are rejected, including stdio MCP descriptors required for full ACP v1 conformance. Client-supplied additional directories, session configuration, and system prompts are also unsupported. Clients that use Hallucinate's custom JSON-RPC API must continue using `hallucinate rpc`.

## RPC Mode

RPC mode exposes a **JSON-RPC 2.0** interface over newline-delimited JSON on stdin/stdout. Each line is a complete JSON-RPC request; responses are written as a single line per request.

### Starting RPC Mode

```bash
hallucinate rpc
```

### Supported Methods

| Method | Description |
| --- | --- |
| `ping` | Health check — returns `{"pong": true}`. |
| `list_sessions` | List all persisted sessions. |
| `create_session` | Create a new session. |
| `chat` | Send a message and receive the full response. |

### Request Format

Every request follows the JSON-RPC 2.0 structure:

```json
{
  "jsonrpc": "2.0",
  "method": "<method-name>",
  "params": { ... },
  "id": <string | number | null>
}
```

The `id` field is echoed back in the response and may be any string, number, or null.

### Method Details

#### `ping`

```json
{"jsonrpc": "2.0", "method": "ping", "id": 1}
```

Response:

```json
{"jsonrpc": "2.0", "result": {"pong": true}, "id": 1}
```

#### `list_sessions`

```json
{"jsonrpc": "2.0", "method": "list_sessions", "id": 2}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "result": {
    "sessions": [
      {
        "id": "a1b2c3d4",
        "modified": "2025-01-15T10:30:00Z",
        "path": "/path/to/session.jsonl"
      }
    ]
  },
  "id": 2
}
```

#### `create_session`

```json
{
  "jsonrpc": "2.0",
  "method": "create_session",
  "params": {
    "title": "My session",
    "cwd": "/path/to/project"
  },
  "id": 3
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "result": {
    "session_id": "a1b2c3d4",
    "cwd": "/path/to/project"
  },
  "id": 3
}
```

#### `chat`

```json
{
  "jsonrpc": "2.0",
  "method": "chat",
  "params": {
    "message": "Explain how Rust ownership works",
    "session_id": "a1b2c3d4",
    "thinking": true,
    "cwd": "/path/to/project"
  },
  "id": 4
}
```

| Parameter | Type | Description |
| --- | --- | --- |
| `message` | string (required) | The user message to send. |
| `session_id` | string (optional) | Resume an existing session. A new session is created if omitted. |
| `thinking` | boolean (optional) | Include thinking output in the response. Defaults to the settings file value. |
| `cwd` | string (optional) | Working directory for the session. |

Response:

```json
{
  "jsonrpc": "2.0",
  "result": {
    "session_id": "a1b2c3d4",
    "message": "Rust ownership is a set of rules that govern how memory is managed..."
  },
  "id": 4
}
```

The `chat` method is **non-streaming** — the response is written only after the agent reaches a terminal answer. Session and lifecycle events are persisted even though they are not sent as live notifications.

### Error Responses

Errors follow the JSON-RPC 2.0 error format:

```json
{
  "jsonrpc": "2.0",
  "error": {
    "code": -32600,
    "message": "Invalid Request",
    "data": {
      "detail": "jsonrpc must be '2.0' and method is required"
    }
  },
  "id": 1
}
```

| Error Code | Meaning |
| --- | --- |
| `-32700` | Parse error — invalid JSON. |
| `-32600` | Invalid Request — missing `jsonrpc` or `method`. |
| `-32601` | Method not found — unknown method name. |
| `-32602` | Invalid params — missing or malformed parameters. |
| `-32603` | Internal error — provider, session, or tool failure. |

### Example: Chat via Shell

```bash
echo '{"jsonrpc":"2.0","method":"chat","params":{"message":"Hello"},"id":1}' \
  | hallucinate rpc
```

---

## Authentication

### Setting a Key

```bash
# Recommended: use an environment variable so the key isn't in shell history
hallucinate auth set openai
# or explicitly pass the key
hallucinate auth set openai --api-key "sk-..."
```

The `auth set` command falls back to `HALLUCINATE_<PROVIDER>_API_KEY` (e.g., `HALLUCINATE_OPENAI_API_KEY`) when `--api-key` is omitted. If no environment variable is available, the command prompts for a masked key. All keys are stored in the platform-native keyring (macOS keychain, Linux keyutils, Windows keyring) and never written to the settings file.

### Listing and Removing

```bash
hallucinate auth list
hallucinate auth remove openai
```

### Inside the TUI

The same operations are available via the `/auth` slash command:

```text
/auth set openai sk-...
/auth list
/auth remove openai
```

---

## Tips and Best Practices

### Model Selection

- Use a bare model ID if it's configured under the default provider: `--model gpt-4o`
- Use `provider/model` syntax for multi-provider setups: `--model openrouter/meta-llama/llama-3.1-70b`

### Image Attachments

Images are automatically resized when `auto_resize_images` is enabled. Supported formats: bmp, gif, jpeg, png, webp.

```bash
hallucinate prompt --image photo1.jpg --image photo2.png "Compare these two images"
```

### Skills in Streaming Prompt Mode

Skills are auto-discovered from user and project directories by default when enabled. Override with:

```bash
hallucinate prompt --stream --skill ./skills/git/SKILL.md "Review this PR"
hallucinate prompt --stream --no-skills "Inspect this project"
```

### Prompt Templates

Prompt templates are available in interactive mode. Load additional templates with `--prompt-template` or disable automatic discovery with `--no-prompt-templates`.

### Debugging

Enable verbose logging:

```bash
RUST_LOG=debug hallucinate prompt "Hello"
# or use the --debug flag to write logs to the cache directory
hallucinate --debug prompt "Hello"
```

### Shell Configuration

Override the shell used by the shell tool:

```bash
hallucinate prompt --stream --shell /bin/zsh "What shell am I using?"
```

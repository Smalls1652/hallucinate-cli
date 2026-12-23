//! Typed ACP contract conversions for the agent endpoint.
//!
//! Everything here is fixed and non-sensitive: capability metadata, prompt
//! input conversion, and the mapping from runtime turn outcomes to ACP stop
//! reasons. Error data is a fixed string that never includes prompt content,
//! resource URIs, provider details, or raw provider errors.

use agent_client_protocol::{
    Error,
    schema::ProtocolVersion,
    v1::schema::{
        AgentCapabilities,
        ContentBlock,
        Implementation,
        InitializeResponse,
        ResourceLink,
        StopReason,
    },
};

use crate::{agent::runtime::AgentError, ai::types::StopReason as RuntimeStopReason};

/// The agent implementation name reported during `initialize`.
const AGENT_NAME: &str = "hallucinate";

/// Fixed data for an empty or whitespace-only prompt.
const PROMPT_EMPTY: &str = "prompt must contain non-empty text or resource link content";

/// Fixed data for a prompt content block this endpoint does not support.
const PROMPT_UNSUPPORTED: &str = "prompt supports only text and resource_link content blocks";

/// Fixed data for a turn that cannot finish normally.
const INTERNAL_ERROR: &str = "prompt turn failed";

/// The provisional terminal outcome of one prompt turn.
pub(super) enum TurnOutcome {
    /// The turn ended with this ACP stop reason.
    Completed(StopReason),

    /// The turn failed and must report the fixed internal error.
    Failed,
}

impl TurnOutcome {
    /// The terminal response this outcome produces without cancellation
    /// precedence.
    pub(super) fn to_response(self) -> TurnResponse {
        match self {
            TurnOutcome::Completed(stop_reason) => TurnResponse::Stop(stop_reason),
            TurnOutcome::Failed => TurnResponse::InternalError,
        }
    }
}

/// The terminal response of one prompt turn.
pub(super) enum TurnResponse {
    /// A `session/prompt` response with this ACP stop reason.
    Stop(StopReason),

    /// A fixed internal-error JSON-RPC response.
    InternalError,
}

/// Build the `initialize` response advertised by every ACP connection.
///
/// The response negotiates protocol version 1, default capabilities, no
/// authentication methods, the `hallucinate` implementation name, and the
/// workspace package version.
pub(super) fn initialize_response() -> InitializeResponse {
    InitializeResponse::new(ProtocolVersion::V1)
        .agent_capabilities(AgentCapabilities::new())
        .agent_info(Implementation::new(AGENT_NAME, env!("CARGO_PKG_VERSION")))
}

/// Decode prompt content blocks into the text sent to the provider.
///
/// Text blocks contribute their text in input order. A resource link renders
/// as `Resource link: ` followed by a JSON object containing `name` and
/// `uri`; the URI is opaque text that is never read or fetched. Blocks join
/// with two newlines. User input is never echoed back as session updates.
///
/// # Errors
///
/// Returns `invalid_params` with fixed data for an empty block list, an
/// unsupported block, or whitespace-only combined input.
pub(super) fn decode_prompt(blocks: &[ContentBlock]) -> Result<String, Error> {
    if blocks.is_empty() {
        return Err(Error::invalid_params().data(PROMPT_EMPTY));
    }

    let mut parts = Vec::with_capacity(blocks.len());

    for block in blocks {
        let part = match block {
            ContentBlock::Text(text) => text.text.clone(),

            ContentBlock::ResourceLink(link) => render_resource_link(link),

            _ => return Err(Error::invalid_params().data(PROMPT_UNSUPPORTED)),
        };

        parts.push(part);
    }

    let combined = parts.join("\n\n");

    if combined.trim().is_empty() {
        return Err(Error::invalid_params().data(PROMPT_EMPTY));
    }

    Ok(combined)
}

/// Render one resource link as the fixed prefixed JSON object.
///
/// Only `name` and `uri` are included; the URI stays opaque text rather than
/// an instruction to read or fetch anything.
fn render_resource_link(link: &ResourceLink) -> String {
    let object = serde_json::json!({
        "name": link.name,
        "uri": link.uri,
    });

    format!("Resource link: {object}")
}

/// Map a successful runtime stop reason to its ACP stop reason.
///
/// `Stop` maps to `end_turn` and `Length` to `max_tokens`. Every other
/// runtime outcome is unmapped and must be treated as an internal error
/// rather than success.
pub(super) fn map_stop_reason(stop_reason: RuntimeStopReason) -> Option<StopReason> {
    match stop_reason {
        RuntimeStopReason::Stop => Some(StopReason::EndTurn),

        RuntimeStopReason::Length => Some(StopReason::MaxTokens),

        _ => None,
    }
}

/// Map a failed runtime outcome to its ACP stop reason.
///
/// Only max-turn exhaustion maps to a stop reason (`max_turn_requests`);
/// every other failure is unmapped and must be treated as an internal error.
pub(super) fn map_run_error(error: &AgentError) -> Option<StopReason> {
    match error {
        AgentError::MaxTurnsReached(_) => Some(StopReason::MaxTurnRequests),

        _ => None,
    }
}

/// The fixed, non-sensitive error reported when a turn cannot finish or a
/// session cannot be constructed.
pub(super) fn internal_error() -> Error {
    Error::internal_error().data(INTERNAL_ERROR)
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::{
        ErrorCode,
        v1::schema::{ImageContent, TextContent},
    };

    use super::*;

    #[test]
    fn decodes_text_and_resource_links_in_order() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("first")),
            ContentBlock::ResourceLink(ResourceLink::new("design", "file:///tmp/design.png")),
            ContentBlock::Text(TextContent::new("second")),
        ];

        let decoded = decode_prompt(&blocks).expect("supported blocks decode");

        assert_eq!(
            decoded,
            "first\n\nResource link: {\"name\":\"design\",\"uri\":\"file:///tmp/design.png\"}\n\nsecond"
        );
    }

    #[test]
    fn rejects_unsupported_or_empty_prompts() {
        let error = decode_prompt(&[]).expect_err("empty prompt is rejected");
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(error.data, Some(serde_json::json!(PROMPT_EMPTY)));

        let error = decode_prompt(&[ContentBlock::Text(TextContent::new("  \n  "))])
            .expect_err("whitespace-only prompt is rejected");
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(error.data, Some(serde_json::json!(PROMPT_EMPTY)));

        let error = decode_prompt(&[ContentBlock::Image(ImageContent::new(
            "c3VwZXItc2VjcmV0",
            "image/png",
        ))])
        .expect_err("unsupported block is rejected");
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(error.data, Some(serde_json::json!(PROMPT_UNSUPPORTED)));

        let data = error.data.expect("error carries fixed data").to_string();
        assert!(!data.contains("c3VwZXItc2VjcmV0"));
    }

    #[test]
    fn maps_stop_reasons_without_false_success() {
        assert_eq!(
            map_stop_reason(RuntimeStopReason::Stop),
            Some(StopReason::EndTurn)
        );
        assert_eq!(
            map_stop_reason(RuntimeStopReason::Length),
            Some(StopReason::MaxTokens)
        );

        for unmapped in [
            RuntimeStopReason::Pending,
            RuntimeStopReason::ToolUse,
            RuntimeStopReason::Error,
            RuntimeStopReason::Aborted,
            RuntimeStopReason::Deferred,
        ] {
            assert_eq!(map_stop_reason(unmapped), None);
        }

        assert_eq!(
            map_run_error(&AgentError::MaxTurnsReached("reached".into())),
            Some(StopReason::MaxTurnRequests)
        );
        assert_eq!(map_run_error(&AgentError::Cancelled), None);
        assert_eq!(
            map_run_error(&AgentError::SummarizationError("secret".into())),
            None
        );
    }

    #[test]
    fn initialize_response_advertises_version_one_without_auth() {
        let response = initialize_response();

        assert_eq!(response.protocol_version, ProtocolVersion::V1);
        assert!(response.auth_methods.is_empty());

        let info = response.agent_info.expect("agent info is reported");
        assert_eq!(info.name, "hallucinate");
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));

        assert!(!response.agent_capabilities.load_session);
    }
}

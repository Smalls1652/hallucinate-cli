//! Write tool: write file contents atomically.

use std::io::Write;

use serde_json::json;

use super::{
    error::InternalToolError,
    limits::{run_blocking, truncate_utf8},
    paths::{copy_permissions_to_temp_file, resolve_path},
    types::{AsyncToolExecutionResult, Tool, ToolExecutionResult, ToolOutputSink},
};
use crate::config::WriteToolConfig;

/// File writing tool.
///
/// Writes content to a file atomically using a temp file.
#[derive(Debug, Clone)]
pub struct WriteTool {
    /// Config for the tool.
    config: WriteToolConfig,
}

impl Default for WriteTool {
    fn default() -> Self {
        Self {
            config: WriteToolConfig::default(),
        }
    }
}

impl WriteTool {
    /// Create a new [`WriteTool`].
    pub fn new(config: Option<WriteToolConfig>) -> Self {
        let config = match config {
            Some(value) => value,
            None => WriteToolConfig::default(),
        };

        Self { config }
    }
}

impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Creates parent directories if needed. Uses atomic write (temp file + rename) to prevent data corruption."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"]
        })
    }

    fn execute_with_output<'a>(
        &'a self,
        arguments: &'a serde_json::Value,
        cwd: Option<&'a str>,
        output: Option<ToolOutputSink>,
    ) -> AsyncToolExecutionResult<'a> {
        Box::pin(self.execute_inner(arguments, cwd, output))
    }

    fn execute<'a>(
        &'a self,
        arguments: &'a serde_json::Value,
        cwd: Option<&'a str>,
    ) -> AsyncToolExecutionResult<'a> {
        Box::pin(self.execute_inner(arguments, cwd, None))
    }
}

impl WriteTool {
    async fn execute_inner(
        &self,
        arguments: &serde_json::Value,
        cwd: Option<&str>,
        output: Option<ToolOutputSink>,
    ) -> ToolExecutionResult {
        let path_str = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| InternalToolError::MissingRequiredField("path".to_string()))?;

        let content = arguments
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| InternalToolError::MissingRequiredField("content".to_string()))?;

        if content.len() > self.config.max_text_file_bytes {
            return Ok(super::types::ToolResult::error(
                "write",
                "write",
                format!(
                    "Content too large: {} bytes (max: {} bytes)",
                    content.len(),
                    self.config.max_text_file_bytes
                ),
            ));
        }

        if let Some(output) = output {
            output.emit(truncate_utf8(
                content,
                self.config.max_tool_result_bytes,
                "Written content",
            ));
        }

        let path = resolve_path(path_str, cwd);
        let content = content.to_string();
        let result_content = truncate_utf8(
            &content,
            self.config.max_tool_result_bytes,
            "Written content",
        );

        run_blocking("write", move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            let temp_path = path.with_extension(format!(".tmp.{}", std::process::id()));
            {
                let mut file = std::fs::File::create(&temp_path)?;
                file.write_all(content.as_bytes())?;
                file.flush()?;
            }
            copy_permissions_to_temp_file(&path, &temp_path)?;
            std::fs::rename(&temp_path, &path)?;

            Ok(super::types::ToolResult {
                tool_call_id: "write".to_string(),
                tool_name: "write".to_string(),
                content: result_content,
                images: Vec::new(),
                is_error: false,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_write_tool_exists() {
        let tool = WriteTool::default();

        assert_eq!(tool.name(), "write");
        assert!(!tool.description().is_empty());
    }

    #[tokio::test]
    async fn test_write_missing_path() {
        let tool = WriteTool::default();
        let args = json!({ "content": "hello" });
        let result = futures::executor::block_on(tool.execute(&args, None));

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_write_missing_content() {
        let tool = WriteTool::default();
        let args = json!({ "path": "/tmp/test.txt" });
        let result = futures::executor::block_on(tool.execute(&args, None));

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn streams_content_being_written() {
        let path = std::env::temp_dir().join(format!("hallucinate-write-{}", uuid::Uuid::new_v4()));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let output = ToolOutputSink::new(sender, "call-1", "write");
        let args = json!({ "path": path, "content": "written content" });

        let result = WriteTool::default()
            .execute_with_output(&args, None, Some(output))
            .await
            .unwrap();
        let streamed_output = receiver.recv().await.expect("write should emit content");

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "written content");
        assert_eq!(streamed_output.tool_call_id, "call-1");
        assert_eq!(streamed_output.tool_name, "write");
        assert_eq!(streamed_output.output, "written content");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "written content");

        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_write_preserves_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "hallucinate-write-executable-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, "#!/bin/sh\necho hello\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let args =
            json!({ "path": path.to_string_lossy(), "content": "#!/bin/sh\necho universe\n" });
        let result = WriteTool::default().execute(&args, None).await.unwrap();

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/sh\necho universe\n"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );

        std::fs::remove_file(path).unwrap();
    }
}

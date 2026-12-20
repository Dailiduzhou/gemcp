use super::worker::{WorkerClient, WorkerError};
use crate::protocol::truncate_text;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations, object,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::{io, sync::Arc};

#[derive(Clone)]
pub struct GemcpService {
    worker: Option<Arc<WorkerClient>>,
    limit: usize,
}

fn schema(properties: Value, required: &[&str]) -> Value {
    let mut value = json!({"type":"object","properties":properties,"additionalProperties":false});
    if !required.is_empty() {
        value["required"] = json!(required);
    }
    value
}

fn tools() -> Vec<Tool> {
    let tool = |name: &'static str, description: &'static str, input, hints: &ToolAnnotations| {
        Tool::new(name, description, object(input)).with_annotations(hints.clone())
    };
    let read = ToolAnnotations::new()
        .read_only(true)
        .destructive(false)
        .open_world(false);
    let write = ToolAnnotations::new()
        .read_only(false)
        .destructive(true)
        .open_world(false);
    let command = write.clone().open_world(true);
    let nonempty = json!({"type":"string","minLength":1});
    let string = json!({"type":"string"});
    let line = json!({"type":"integer","minimum":1,"maximum":1000000000});
    let file = schema(
        json!({"path":nonempty,"start_line":line,"end_line":line}),
        &["path"],
    );
    let edit = schema(
        json!({"old_text":nonempty,"new_text":string}),
        &["old_text", "new_text"],
    );
    vec![
        tool(
            "ping",
            "Health check: returns the text `pong`. Takes no arguments.",
            schema(json!({}), &[]),
            &read,
        ),
        tool(
            "workspace_snapshot",
            "Show project structure, key file sizes, Git status and tool versions.",
            schema(json!({"path":nonempty}), &[]),
            &read,
        ),
        tool(
            "list_files",
            "List workspace-relative files matching an optional glob.",
            schema(
                json!({"path":nonempty,"glob":string,"limit":{"type":"integer","minimum":1,"maximum":1000,"default":200}}),
                &[],
            ),
            &read,
        ),
        tool(
            "search_code",
            "Search text files for a literal string or regular expression.",
            schema(
                json!({"query":nonempty,"path":nonempty,"regex":{"type":"boolean","default":false},
                "context_lines":{"type":"integer","minimum":0,"maximum":5,"default":0}}),
                &["query"],
            ),
            &read,
        ),
        tool(
            "read_files",
            "Read numbered lines and SHA-256 hashes. Line ranges are inclusive and start at 1.",
            schema(
                json!({"files":{"type":"array","minItems":1,"maxItems":10,"items":file}}),
                &["files"],
            ),
            &read,
        ),
        tool(
            "write_file",
            "Create, overwrite or append to a workspace file.",
            schema(
                json!({"path":nonempty,"content":string,"mode":{"type":"string","enum":["create","overwrite","append"]}}),
                &["path", "content", "mode"],
            ),
            &write,
        ),
        tool(
            "edit_file",
            "Apply unique, non-overlapping replacements to one file and return a unified diff.",
            schema(
                json!({"path":nonempty,"edits":{"type":"array","minItems":1,"maxItems":50,"items":edit},"expected_hash":string}),
                &["path", "edits"],
            ),
            &write,
        ),
        tool(
            "exec_command",
            "Run Bash in a workspace directory. Use job_status to continue reading output or check a running command.",
            schema(
                json!({"command":nonempty,"cwd":nonempty,"background":{"type":"boolean","default":false},
                    "timeout_secs":{"type":"integer","minimum":1,"maximum":1800}}),
                &["command"],
            ),
            &command,
        ),
        tool(
            "job_status",
            "Check a command and read combined output from the previous next_cursor byte offset.",
            schema(
                json!({"job_id":nonempty,"cursor":{"oneOf":[{"type":"string","pattern":"^[0-9]+$"},{"type":"integer","minimum":0}]}}),
                &["job_id"],
            ),
            &read,
        ),
        tool(
            "job_cancel",
            "Stop a running command and its process group, then return its status.",
            schema(json!({"job_id":nonempty}), &["job_id"]),
            &write,
        ),
        tool(
            "web_fetch",
            "Fetch a public HTTP(S) page and return its untrusted text without running scripts.",
            schema(
                json!({"url":{"type":"string","minLength":1,"format":"uri"}}),
                &["url"],
            ),
            &read.clone().open_world(true),
        ),
    ]
}

fn error_result(text: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text)])
}

// Count escaped JSON bytes without allocating another copy of the result.
struct ByteBudget(usize);

impl io::Write for ByteBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::WriteZero)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl GemcpService {
    pub fn new(worker: Option<Arc<WorkerClient>>, limit: usize) -> Self {
        Self { worker, limit }
    }

    pub(crate) async fn invoke(
        &self,
        name: &str,
        mut args: Value,
    ) -> Result<CallToolResult, WorkerError> {
        let Some(worker) = &self.worker else {
            return if name == "ping" {
                Ok(CallToolResult::success(vec![ContentBlock::text("pong")]))
            } else {
                Ok(error_result(
                    "sandbox unavailable: worker not configured".into(),
                ))
            };
        };
        if name == "ping" {
            args = json!({});
        } else if let Some(fields) = args.as_object_mut() {
            fields.insert("max_output_bytes".into(), json!(self.limit));
            if name == "exec_command" {
                // Reserve time for the response and always override client input.
                let budget = worker.timeout.as_millis().saturating_sub(2000).min(60_000);
                fields.insert("wait_budget_ms".into(), json!(budget));
            }
        } else {
            return Ok(error_result("invalid tool arguments".into()));
        }
        let mut result = worker.call(name, args).await?;
        let invalid = || WorkerError::Protocol("invalid tool result".into());
        if name != "ping"
            && let Some(data) = result.get("structured")
        {
            let budget = ByteBudget(self.limit.saturating_mul(2).max(16 * 1024));
            if !data.is_object() || serde_json::to_writer(budget, data).is_err() {
                return Err(invalid());
            }
        }
        if name != "ping" && !result["ok"].as_bool().ok_or_else(invalid)? {
            let failure = &result["error"];
            let code = failure["code"]
                .as_str()
                .filter(|s| {
                    (1..=40).contains(&s.len())
                        && s.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                })
                .unwrap_or("error");
            let message: String = failure["message"]
                .as_str()
                .ok_or_else(invalid)?
                .chars()
                .take(500)
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                .collect();
            let mut text = format!("error ({code}): {message}");
            truncate_text(&mut text, self.limit);
            return Ok(error_result(text));
        }
        let Some(Value::String(mut text)) = result.get_mut("text").map(Value::take) else {
            return Err(invalid());
        };
        truncate_text(&mut text, self.limit);
        let mut response = CallToolResult::success(vec![ContentBlock::text(text)]);
        if name != "ping" {
            response.structured_content = result.get_mut("structured").map(Value::take);
        }
        Ok(response)
    }
}

impl ServerHandler for GemcpService {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("gemcp", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // Do not let an arbitrary client-supplied name inject a path or credential into logs.
        let name = request.name.as_ref();
        if !matches!(
            name,
            "ping"
                | "workspace_snapshot"
                | "list_files"
                | "search_code"
                | "read_files"
                | "write_file"
                | "edit_file"
                | "exec_command"
                | "job_status"
                | "job_cancel"
                | "web_fetch"
        ) {
            tracing::info!(name = "[redacted]", "tool_called");
            // Match rmcp's ToolRouter for an unregistered tool.
            return Err(McpError::invalid_params("tool not found", None));
        }
        tracing::info!(%name, "tool_called");
        let args = Value::Object(request.arguments.unwrap_or_default());
        let result = match self.invoke(name, args).await {
            Ok(result) => result,
            Err(error) => {
                let (code, message) = error.details();
                tracing::warn!(code, "sandbox call failed");
                let text = if code == "unavailable" {
                    format!("sandbox unavailable: {message}")
                } else {
                    format!("sandbox error ({code}): {message}")
                };
                error_result(text)
            }
        };
        Ok(result.into())
    }
}

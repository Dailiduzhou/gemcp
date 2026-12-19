use super::worker::{WorkerClient, WorkerError};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations, object,
    },
    service::RequestContext,
};
use serde_json::json;
use std::sync::Arc;

#[derive(Clone, Default)]
pub struct PingService {
    worker: Option<Arc<WorkerClient>>,
}

impl PingService {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn with_worker(worker: Option<Arc<WorkerClient>>) -> Self {
        Self { worker }
    }

    async fn ping(&self) -> Result<String, WorkerError> {
        let Some(worker) = &self.worker else {
            return Ok("pong".into());
        };
        let result = worker.call("ping", json!({})).await?;
        result["text"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| WorkerError::Protocol("invalid ping result".into()))
    }
}

impl ServerHandler for PingService {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("gemcp", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let ping = Tool::new(
            "ping",
            "Health check: returns the text `pong`. Takes no arguments.",
            object(json!({"type":"object","properties":{},"additionalProperties":false})),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .open_world(false),
        );
        Ok(ListToolsResult::with_all_items(vec![ping]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // Do not let an arbitrary client-supplied name inject a path or credential into logs.
        let name = request.name.as_ref();
        let logged_name = if name.len() <= 32
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            name
        } else {
            "[redacted]"
        };
        tracing::info!(name = %logged_name, "tool_called");
        if name != "ping" {
            // Match rmcp's ToolRouter for an unregistered tool.
            return Err(McpError::invalid_params("tool not found", None));
        }
        let result = match self.ping().await {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(error) => {
                let (code, message) = error.details();
                tracing::warn!(code, "sandbox ping failed");
                let text = if code == "unavailable" {
                    format!("sandbox unavailable: {message}")
                } else {
                    format!("sandbox error ({code}): {message}")
                };
                CallToolResult::error(vec![ContentBlock::text(text)])
            }
        };
        Ok(result.into())
    }
}

//! Serves MCP over stdio for a single database.
//!
//! Stdout carries the JSON-RPC stream, so nothing here may write to it. All
//! diagnostics go to stderr.

use std::sync::Arc;

use anyhow::Result;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::{ErrorData, ServerHandler, ServiceExt as _};
use tokio::signal::unix::{SignalKind, signal};

use crate::audit::Auditor;
use crate::config::{load_config_from_env, warn_stale_global_config};
use crate::connection::Connection;
use crate::tools::{self, ToolState, tool_definitions};

/// The tool list is fixed for the lifetime of this process.
pub struct DbMcpServer {
    state: Arc<ToolState>,
    tools: Vec<Tool>,
}

impl DbMcpServer {
    pub fn new(state: Arc<ToolState>) -> Self {
        let tools = tool_definitions(state.conn().cfg());
        DbMcpServer { state, tools }
    }
}

impl ServerHandler for DbMcpServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools().build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("db-mcp", crate::VERSION))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match tools::call(
            &self.state,
            &request.name,
            request.arguments.as_ref(),
            context.ct,
        )
        .await
        {
            Some(result) => {
                Ok(tool_result(result, self.state.conn().cfg().max_result_bytes).into())
            }
            None => Err(ErrorData::invalid_params(
                format!("Tool {} not found", request.name),
                None,
            )),
        }
    }
}

fn tool_result(result: Result<serde_json::Value>, limit: usize) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::structured(value),
        Err(e) => {
            let mut message = crate::errors::error_message(&e);
            if limit > 0 && message.len() > limit {
                message = format!(
                    "{}…",
                    crate::db::normalize::truncate_utf8(&message, limit.saturating_sub(3))
                );
            }
            CallToolResult::error(vec![ContentBlock::text(message)])
        }
    }
}

/// Serves MCP on stdin and stdout until the client disconnects (stdin
/// ends) or SIGINT or SIGTERM arrives, then closes the connection. Input
/// that ends before initialization is a normal end too.
pub async fn run_server() -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    warn_stale_global_config();

    let cfg = load_config_from_env()?;

    // The connection opens lazily on first use, so startup only fails on bad
    // config, never on a database that happens to be down.
    let conn = Arc::new(Connection::new(cfg));
    let auditor = Auditor::open_from_env()?.map(Arc::new);
    let server = DbMcpServer::new(Arc::new(ToolState::new(conn.clone(), auditor)));

    let shutdown = async {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    };
    tokio::pin!(shutdown);

    let service = tokio::select! {
        started = server.serve(rmcp::transport::stdio()) => match started {
            Ok(service) => Some(service),
            Err(ServerInitializeError::ConnectionClosed(_)) => None,
            Err(e) => return Err(e.into()),
        },
        () = &mut shutdown => None,
    };
    if let Some(service) = service {
        let cancel = service.cancellation_token();
        tokio::select! {
            _ = service.waiting() => {}
            () = &mut shutdown => cancel.cancel(),
        }
    }
    conn.close().await;
    Ok(())
}

/// Runs [`run_server`] on a multi-threaded runtime. The runtime is shut down
/// without waiting for its blocking threads: one may be parked in a read of
/// stdin that only the end of input would finish.
pub fn run_server_blocking() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run_server());
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn success_includes_structured_and_text_content() {
        let value = serde_json::to_value(tool_result(Ok(json!({})), 1024)).unwrap();
        assert_eq!(value["content"], json!([{"type": "text", "text": "{}"}]));
        assert_eq!(value["structuredContent"], json!({}));
        assert_ne!(value["isError"], true);
    }

    #[test]
    fn an_error_result_says_so() {
        let value = serde_json::to_value(tool_result(Err(anyhow::anyhow!("boom")), 1024)).unwrap();
        assert_eq!(value["content"], json!([{"type": "text", "text": "boom"}]));
        assert_eq!(value["isError"], true);
    }
}

//! Serves MCP over stdio for the one database this process is configured
//! for, the port of the TypeScript build's src/server.ts.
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

/// The MCP server: the five tools over the shared connection and audit log.
///
/// It does not implement `get_tool`, so rmcp leaves argument validation to
/// [`tools::call`], which words it as the TypeScript SDK did.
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
        // The TypeScript SDK advertised listChanged for its tools.
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .build();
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
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match tools::call(&self.state, &request.name, request.arguments.as_ref()).await {
            Some((text, is_error)) => Ok(tool_result(text, is_error).into()),
            None => Err(ErrorData::invalid_params(
                format!("Tool {} not found", request.name),
                None,
            )),
        }
    }
}

/// A tool's text as a result. The TypeScript SDK sent `isError` only on
/// errors.
fn tool_result(text: String, is_error: bool) -> CallToolResult {
    let content = vec![ContentBlock::text(text)];
    if is_error {
        return CallToolResult::error(content);
    }
    let mut result = CallToolResult::success(content);
    result.is_error = None;
    result
}

/// Serves MCP on stdin and stdout until the client disconnects (stdin
/// ends) or SIGINT or SIGTERM arrives, then closes the connection. Input
/// that ends before initialization is a normal end too.
pub async fn run_server() -> Result<()> {
    warn_stale_global_config();

    let cfg = load_config_from_env()?;

    // The connection opens lazily on first use, so startup only fails on bad
    // config, never on a database that happens to be down.
    let conn = Arc::new(Connection::new(cfg));
    let auditor = Auditor::open_from_env()?.map(Arc::new);
    let server = DbMcpServer::new(Arc::new(ToolState::new(conn.clone(), auditor)));

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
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
    fn a_success_result_leaves_is_error_out() {
        let value = serde_json::to_value(tool_result("{}".to_owned(), false)).unwrap();
        assert_eq!(value["content"], json!([{"type": "text", "text": "{}"}]));
        assert!(value.get("isError").is_none(), "{value}");
    }

    #[test]
    fn an_error_result_says_so() {
        let value = serde_json::to_value(tool_result("boom".to_owned(), true)).unwrap();
        assert_eq!(value["content"], json!([{"type": "text", "text": "boom"}]));
        assert_eq!(value["isError"], true);
    }
}

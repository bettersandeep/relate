//! Store-info backing shared by the `get_info` tool and the `relate://info`
//! MCP resource.

use relate::PreviewFeature;
use relate_wire::mcp::{self, RpcError};
use serde::Serialize;
use serde_json::{json, Value as Json};

use crate::server::McpServer;
use crate::tools::{object_or_empty, required_string_arg, ToolError};

const STORE_INFO_MIME_TYPE: &str = "application/json";
const STORE_INFO_RESOURCE_NAME: &str = "store_info";

#[derive(Serialize)]
struct McpStoreInfo {
    #[serde(flatten)]
    store: relate::StoreInfoReport,
    preview_features: Vec<&'static str>,
    bounds: McpBounds,
}

#[derive(Serialize)]
struct McpBounds {
    read_only: bool,
    safe_mode: bool,
    max_rows: Option<usize>,
    max_output_bytes: Option<usize>,
    statement_timeout_secs: Option<f64>,
    statement_timeout_max_secs: Option<f64>,
}

pub(super) fn call_get_info(server: &McpServer) -> Result<String, ToolError> {
    let store = server.database().live_store_info()?;
    let preview_features = server
        .database()
        .preview_features()
        .listed_enabled()
        .map(PreviewFeature::kebab_name)
        .collect();
    let cap = server.result_cap();
    let timeout = server.statement_timeout();
    let payload = McpStoreInfo {
        store,
        preview_features,
        bounds: McpBounds {
            read_only: server.read_only(),
            safe_mode: server.database().is_safe_mode(),
            max_rows: cap.max_rows,
            max_output_bytes: cap.max_bytes,
            statement_timeout_secs: timeout.default.map(|d| d.as_secs_f64()),
            statement_timeout_max_secs: timeout.ceiling.map(|d| d.as_secs_f64()),
        },
    };
    serde_json::to_string(&payload).map_err(ToolError::engine)
}

pub(crate) fn resources_list(server: &McpServer) -> Json {
    if !server.store_info_enabled() {
        return json!({ "resources": [] });
    }
    let description = mcp::tool_spec(mcp::GET_INFO)
        .expect("get_info is registered in TOOL_TABLE")
        .description;
    json!({
        "resources": [
            {
                "uri": mcp::RESOURCE_STORE_INFO_URI,
                "name": STORE_INFO_RESOURCE_NAME,
                "description": description,
                "mimeType": STORE_INFO_MIME_TYPE,
            }
        ]
    })
}

pub(crate) fn read_resource(server: &McpServer, params: Option<&Json>) -> Result<Json, RpcError> {
    let params = object_or_empty("params", params).map_err(ToolError::into_rpc)?;
    let uri = required_string_arg(params, mcp::ARG_URI).map_err(ToolError::into_rpc)?;
    if !server.store_info_enabled() || uri != mcp::RESOURCE_STORE_INFO_URI {
        return Err(RpcError {
            code: mcp::RESOURCE_NOT_FOUND,
            message: format!("Resource not found: {uri}"),
        });
    }
    let text = call_get_info(server).map_err(|error| RpcError {
        code: mcp::INTERNAL_ERROR,
        message: super::product_tool_text(&error),
    })?;
    Ok(json!({
        "contents": [
            {
                "uri": mcp::RESOURCE_STORE_INFO_URI,
                "mimeType": STORE_INFO_MIME_TYPE,
                "text": text,
            }
        ]
    }))
}

//! LSP 3.18 + configurable Tabd/Copilot protocol server, Unix socket status IPC,
//! and optional hardened loopback OpenAI HTTP proxy for `tabd`.

pub mod codec;
pub mod http_proxy;
pub mod ipc;
pub mod lsp_handlers;
pub mod messages;
pub mod transport;

pub use codec::{
    byte_offset_to_line_col, byte_range_to_lsp_range, byte_range_to_lsp_text_range,
    line_col_to_byte_offset, line_col_to_lsp_pos, lsp_pos_to_line_col, lsp_range_to_byte_range,
    lsp_text_range_to_line_cols, negotiate_position_encoding, plan_to_wire,
    position_encoding_to_lsp, suggestion_to_inline_completion, suggestion_to_wire,
};
pub use http_proxy::{constant_time_eq, generate_bearer_token, HttpProxyError, HttpProxyServer};
#[cfg(unix)]
pub use ipc::IpcServer;
pub use ipc::{
    ipc_socket_path, query_daemon_status, query_daemon_status_at, workspace_hash, IpcError,
};
pub use lsp_handlers::{LspServer, LspServerError};
pub use messages::{
    ClientOutcomeDto, ConsentParams, InitializeParams, InitializeResult, InlineCompletionItem,
    InlineCompletionList, InlineCompletionParams, JsonRpcError, JsonRpcId, JsonRpcNotification,
    JsonRpcRequest, JsonRpcResponse, LspClientSignal, LspNotification, LspPosition, LspRange,
    LspTextRange, PlanRequestParams, PlanResponseDto, StepPreviewDto, SuggestParams, SuggestReason,
    WirePatch, WirePlan, WirePlanStep, WireSuggestion,
};
pub use transport::{
    format_lsp_frame, read_lsp_message, write_lsp_message, LspWriter, TransportError,
    MAX_LSP_MESSAGE_BYTES,
};

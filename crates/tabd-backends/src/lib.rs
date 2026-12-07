//! Backend adapters, streaming parsers, and deterministic mock backend for `tabd`.

pub mod adapter;
pub mod agent_sdk;
pub mod chat_cached;
pub mod chat_predicted;
mod http;
pub mod mock;
pub mod native_fim;
pub mod native_next_edit;
pub mod ndjson;
pub mod sse;

pub use adapter::{
    build_adapter, BackendAdapter, BackendError, BackendRequest, CacheControl, ChatMessage,
    ChatRole, FimExtraChunk, PromptPayload, StreamBox, StreamEvent, WarmRequest,
};
pub use agent_sdk::{AgentSdkAdapter, AgentSdkKind};
pub use chat_cached::{ChatCachedAdapter, ChatCachedProvider};
pub use chat_predicted::{ChatPredictedAdapter, ChatPredictedProvider};
pub use mock::{MockBackend, MockProfile, MockScriptedResponse};
pub use native_fim::{
    lookup_fim_template, resolve_fim_template, FimTemplate, NativeFimAdapter, NativeFimProvider,
};
pub use native_next_edit::{NativeNextEditAdapter, NativeNextEditProvider};
pub use ndjson::{
    ndjson_stream, ndjson_stream_from_reader, ndjson_stream_from_response, NdjsonDecoder,
    NdjsonMapper,
};
pub use sse::{
    sse_stream, sse_stream_from_reader, sse_stream_from_response, SseDecoder, SseFrame, SseMapper,
};

#![forbid(unsafe_code)]

mod batch;
mod http;
mod stdio;

// Share the existing bounded, duplicate-key-rejecting parser without changing bot-server.
#[path = "../../bot-server/src/strict_json.rs"]
mod strict_json;

pub use batch::{Batch, BatchCall};
pub use http::{prepare_call, verify_reply, BridgeCall, BridgeReply, CALL_PATH};
pub use stdio::{parse_request, tool_reply, RpcError};

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

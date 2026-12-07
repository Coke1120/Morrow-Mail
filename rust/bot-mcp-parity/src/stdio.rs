use crate::strict_json;
use serde_json::{json, Value};

const MAX_INPUT: usize = 64 * 1024;
const MAX_OUTPUT: usize = 1024 * 1024;

#[derive(Debug)]
pub struct RpcError {
    pub code: i32,
    pub message: &'static str,
}

impl RpcError {
    pub fn reply(&self) -> Value {
        json!({"jsonrpc":"2.0","id":null,"error":{"code":self.code,"message":self.message}})
    }
}

/// Parse a single complete stdio frame without its newline delimiter.
pub fn parse_request(line: &[u8]) -> Result<Value, RpcError> {
    if line.len() > MAX_INPUT {
        return Err(RpcError {
            code: -32600,
            message: "MCP input limit exceeded.",
        });
    }
    let mut message = strict_json::parse(line, 16).map_err(|_| RpcError {
        code: -32700,
        message: "Invalid MCP JSON.",
    })?;
    let valid_id = |id: &Value| {
        id.as_str().is_some_and(|s| s.encode_utf16().count() <= 128)
            || id
                .as_f64()
                .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
    };
    if message["jsonrpc"] != "2.0"
        || !message["method"].is_string()
        || !message.as_object().is_some_and(|o| {
            o.keys()
                .all(|k| matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params"))
        })
        || message.get("id").is_some_and(|id| !valid_id(id))
    {
        return Err(RpcError {
            code: -32600,
            message: "Invalid MCP request.",
        });
    }
    // JSON-RPC numeric IDs share one JS identity across integer, exponent and decimal notation.
    if let Some(id) = message["id"].as_f64() {
        message["id"] = json!(id as i64);
    }
    Ok(message)
}

/// Return a complete newline-delimited tool reply within the adapter's output budget.
pub fn tool_reply(protocol: &str, id: &Value, value: &Value, buffered: usize) -> Option<String> {
    let mut result = json!({
        "content": [{"type":"text","text":value.to_string()}],
        "isError": value["ok"] != true,
    });
    if protocol != "2025-03-26" {
        result["structuredContent"] = value.clone();
    }
    let line = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string() + "\n";
    (line.len() <= MAX_OUTPUT.saturating_sub(buffered)).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_output_including_existing_buffer_and_delimiter() {
        let id = json!(1);
        let value = json!({"ok":true,"data":{"text":"é"}});
        let line = tool_reply("2025-11-25", &id, &value, 0).unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(
            tool_reply("2025-11-25", &id, &value, MAX_OUTPUT - line.len()),
            Some(line.clone())
        );
        assert!(tool_reply("2025-11-25", &id, &value, MAX_OUTPUT - line.len() + 1).is_none());
    }
}

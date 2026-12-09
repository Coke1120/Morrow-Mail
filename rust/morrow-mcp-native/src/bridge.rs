use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{client::conn::http1, Method, Request};
use hyper_util::rt::TokioIo;
use morrow_bot_mcp_parity::{
    prepare_call, verify_reply, Batch, BridgeCall, BridgeReply, CALL_PATH,
};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::net::TcpStream;

const BRIDGE_HOST: &str = "127.0.0.1";
const BRIDGE_PORT: u16 = 47831;
const MAX_AUTH_HEADER: usize = 512;
const MAX_RESPONSE_BYTES: usize = 128 * 1024;

#[derive(Clone)]
pub struct Config {
    pub token_file: PathBuf,
    pub installation_id: String,
}

#[derive(Debug, Clone, Copy)]
pub struct BridgeError {
    pub code: &'static str,
    pub message: &'static str,
}

impl BridgeError {
    pub fn to_json(self) -> Value {
        json!({ "code": self.code, "message": self.message })
    }
}

fn error_for_code(code: &'static str, is_write: bool) -> BridgeError {
    match code {
        "PRIVATE_TOKEN_FILE_REQUIRED" => BridgeError {
            code,
            message: "Restrict the token file to its owner (mode 0600) before connecting.",
        },
        "TOKEN_FILE_UNAVAILABLE" => BridgeError {
            code,
            message: "Read one valid secret from an existing private regular token file. Never put it in chat, MCP arguments or the config JSON.",
        },
        "REQUEST_TOO_LARGE" => BridgeError {
            code,
            message: "The request exceeds this operation's existing byte limit.",
        },
        "WRITE_OUTCOME_UNCONFIRMED" => BridgeError {
            code,
            message: "The bridge response was not verified. A write may already have started. Keep the original requestId and exact arguments, inspect Morrow Activity, and never resubmit with a new UUID.",
        },
        "LOCAL_BRIDGE_UNAVAILABLE" => BridgeError {
            code,
            message: "The local bridge did not return a verified response. Keep Morrow open and turn on Agent access / MCP; check its installation ID and credential.",
        },
        _ if is_write => error_for_code("WRITE_OUTCOME_UNCONFIRMED", true),
        _ => error_for_code("LOCAL_BRIDGE_UNAVAILABLE", false),
    }
}

fn trim_js(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

fn valid_token_shape(token: &str) -> bool {
    let Some((key, secret)) = token
        .strip_prefix("mmb_v1_")
        .and_then(|rest| rest.split_once('.'))
    else {
        return false;
    };
    let safe = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    (8..=32).contains(&key.len()) && (40..=80).contains(&secret.len()) && safe(key) && safe(secret)
}

pub fn read_token(path: &Path) -> Result<String, BridgeError> {
    let unavailable = || error_for_code("TOKEN_FILE_UNAVAILABLE", false);
    let before = fs::symlink_metadata(path).map_err(|_| unavailable())?;
    if !before.file_type().is_file() || before.file_type().is_symlink() {
        return Err(unavailable());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.nlink() != 1 {
            return Err(unavailable());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(unavailable());
        }
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut handle = options.open(path).map_err(|_| unavailable())?;
    let stat = handle.metadata().map_err(|_| unavailable())?;
    if !stat.is_file()
        || stat.file_type().is_symlink()
        || stat.len() < 1
        || stat.len() > MAX_AUTH_HEADER as u64
    {
        return Err(unavailable());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if stat.dev() != before.dev() || stat.ino() != before.ino() || stat.nlink() != 1 {
            return Err(unavailable());
        }
        if (stat.mode() & 0o077) != 0 || stat.uid() != rustix::process::getuid().as_raw() {
            return Err(error_for_code("PRIVATE_TOKEN_FILE_REQUIRED", false));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (stat.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || stat.creation_time() != before.creation_time()
            || stat.file_size() != before.file_size()
        {
            return Err(unavailable());
        }
    }

    let mut buf = Vec::with_capacity(MAX_AUTH_HEADER + 1);
    handle
        .by_ref()
        .take((MAX_AUTH_HEADER + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| unavailable())?;
    if buf.len() > MAX_AUTH_HEADER {
        return Err(unavailable());
    }
    let text = std::str::from_utf8(&buf).map_err(|_| unavailable())?;
    let token = trim_js(text);
    if !valid_token_shape(token) {
        return Err(unavailable());
    }
    Ok(token.to_owned())
}

async fn send_http(
    prepared: BridgeCall,
    operation: &str,
    installation_id: &str,
    request_id: &str,
    is_write: bool,
) -> Result<BridgeReply, BridgeError> {
    let transport_err = || {
        error_for_code(
            if is_write {
                "WRITE_OUTCOME_UNCONFIRMED"
            } else {
                "LOCAL_BRIDGE_UNAVAILABLE"
            },
            is_write,
        )
    };
    let timeout = prepared.timeout;
    let addr = SocketAddr::from(([127, 0, 0, 1], BRIDGE_PORT));

    let result = tokio::time::timeout(timeout, async move {
        let stream = TcpStream::connect(addr).await.map_err(|_| ())?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io).await.map_err(|_| ())?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let body_len = prepared.body.len();
        let req = Request::builder()
            .method(Method::POST)
            .uri(CALL_PATH)
            .header("host", format!("{BRIDGE_HOST}:{BRIDGE_PORT}"))
            .header("content-type", prepared.content_type)
            .header("accept", prepared.accept)
            .header("authorization", prepared.authorization)
            .header("tailscale-app-capabilities", prepared.capability_marker)
            .header("content-length", body_len)
            .body(Full::new(Bytes::from(prepared.body)))
            .map_err(|_| ())?;

        let response = sender.send_request(req).await.map_err(|_| ())?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            return Err(());
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|_| ())?;
        let bytes = collected.to_bytes();
        Ok((status, content_type, bytes))
    })
    .await;

    let (status, content_type, bytes) = match result {
        Ok(Ok(tuple)) => tuple,
        _ => return Err(transport_err()),
    };

    verify_reply(
        operation,
        installation_id,
        request_id,
        status,
        &content_type,
        &bytes,
    )
    .map_err(|code| error_for_code(code, is_write))
}

pub async fn call_bridge(
    config: &Config,
    operation: &str,
    params: &Value,
    request_id: &str,
    is_write: bool,
) -> Result<Value, BridgeError> {
    let token = read_token(&config.token_file)?;
    let prepared = prepare_call(
        &token,
        &config.installation_id,
        operation,
        request_id,
        params,
    )
    .map_err(|code| error_for_code(code, is_write))?;
    let reply = send_http(
        prepared,
        operation,
        &config.installation_id,
        request_id,
        is_write,
    )
    .await?;
    Ok(reply.value().clone())
}

pub async fn invoke_batch(config: &Config, operation: &str, args: &Value) -> Value {
    let mut batch = match Batch::new(operation, args) {
        Ok(batch) => batch,
        Err(invalid) => return invalid,
    };

    while let Some(call) = batch.next_call() {
        let request_id = call.request_id.to_owned();
        let outcome = match read_token(&config.token_file) {
            Err(err) => Err(err.code),
            Ok(token) => match batch.prepare_next(&token, &config.installation_id) {
                Err(code) => Err(code),
                Ok(None) => break,
                Ok(Some(prepared)) => send_http(
                    prepared,
                    operation,
                    &config.installation_id,
                    &request_id,
                    true,
                )
                .await
                .map_err(|err| err.code),
            },
        };
        if !batch.record(outcome) {
            break;
        }
    }

    batch
        .finish()
        .expect("complete batch after processing all items")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_symlinks_and_world_readable_token_files() {
        let dir = std::env::temp_dir().join(format!("morrow-mcp-token-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let token_path = dir.join("token");
        let valid_token = format!("mmb_v1_fixture01.{}", "x".repeat(40));
        fs::write(&token_path, &valid_token).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                read_token(&token_path).unwrap_err().code,
                "PRIVATE_TOKEN_FILE_REQUIRED"
            );

            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(read_token(&token_path).unwrap(), valid_token);

            let link_path = dir.join("link");
            symlink(&token_path, &link_path).unwrap();
            assert_eq!(
                read_token(&link_path).unwrap_err().code,
                "TOKEN_FILE_UNAVAILABLE"
            );

            let hardlink_path = dir.join("hardlink");
            fs::hard_link(&token_path, &hardlink_path).unwrap();
            assert_eq!(
                read_token(&hardlink_path).unwrap_err().code,
                "TOKEN_FILE_UNAVAILABLE"
            );
            assert_eq!(
                read_token(&token_path).unwrap_err().code,
                "TOKEN_FILE_UNAVAILABLE"
            );
            fs::remove_file(&hardlink_path).unwrap();
            assert_eq!(read_token(&token_path).unwrap(), valid_token);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}

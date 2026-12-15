#![forbid(unsafe_code)]

use reqwest::{redirect, retry, Client, Url};
use serde_json::json;
use std::{env, fs, process::ExitCode, time::Duration};
use uuid::Uuid;

const API_VERSION: &str = "1.0";
const HOST: &str = "127.0.0.1";
const CALL_PATH: &str = "/api/bot/v1/call";
const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:47831/api/bot/v1/call";
const MARKER: &str = r#"{"com.coke1120.morrow-mail/bot-access":[{"readBridge":true}]}"#;
const MAX_RESPONSE_BYTES: usize = 128 * 1024;
const INVALID_RESPONSE: &str = "The endpoint did not return a bridge response.";

struct Call {
    endpoint: Url,
    token: String,
    installation: String,
    body: String,
    send: bool,
}

impl Call {
    fn from_args(args: &[String]) -> Result<Self, String> {
        if args.iter().any(|arg| arg == "--token") {
            return Err("Pass the secret with --token-file, not --token.".into());
        }
        let flag = |name| {
            args.iter()
                .position(|arg| arg == name)
                .and_then(|index| args.get(index + 1))
                .filter(|value| !value.starts_with("--"))
                .map_or("", String::as_str)
        };
        let token_file = flag("--token-file");
        let installation = flag("--installation");
        let operation = flag("--operation");
        if token_file.is_empty() || installation.is_empty() || operation.is_empty() {
            return Err("Required: --token-file --installation --operation".into());
        }
        let request_id = flag("--request-id");
        let send = operation == "mail.send";
        if matches!(
            operation,
            "mail.send" | "mail.archive" | "mail.mark_read" | "mail.trash"
        ) && (request_id.len() != 36 || Uuid::try_parse(request_id).is_err())
        {
            return Err(format!(
                "{operation} requires --request-id with a UUID. Retry that same id."
            ));
        }

        let endpoint = parse_endpoint(match flag("--endpoint") {
            "" => DEFAULT_ENDPOINT,
            endpoint => endpoint,
        })?;
        let token = fs::read(token_file).map_err(|_| "Could not read the token file.")?;
        let token = String::from_utf8_lossy(&token);
        // Match String.prototype.trim(), including a UTF-8 BOM.
        let token =
            token.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
        if token.is_empty() || token.contains(['\r', '\n']) {
            return Err("The token file must hold one line.".into());
        }

        let params = match flag("--params-file") {
            "" => json!({}),
            path => fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok())
                .ok_or("Could not read the params file.")?,
        };
        let request_id = if request_id.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            request_id.to_owned()
        };
        let body = json!({
            "apiVersion": API_VERSION,
            "requestId": request_id,
            "installationId": installation,
            "operation": operation,
            "params": params,
        })
        .to_string();
        let max_bytes = if send || operation == "draft.proposals.submit" {
            48 * 1024
        } else {
            8 * 1024
        };
        if body.len() > max_bytes {
            return Err("The request is too large.".into());
        }
        Ok(Self {
            endpoint,
            token: token.to_owned(),
            installation: installation.to_owned(),
            body,
            send,
        })
    }

    async fn execute(self) -> Result<bool, &'static str> {
        let deadline_error = if self.send {
            "The bridge did not answer within the send deadline. Retry the same --request-id."
        } else {
            "The bridge did not answer securely within the call deadline."
        };
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .http1_only()
            .timeout(Duration::from_secs(if self.send { 30 } else { 5 }))
            .build()
            .map_err(|_| deadline_error)?;
        let mut response = client
            .post(self.endpoint)
            .header("content-type", "application/json; charset=utf-8")
            .header("accept", "application/json")
            .header("tailscale-app-capabilities", MARKER)
            .bearer_auth(self.token)
            .body(self.body)
            .send()
            .await
            .map_err(|_| deadline_error)?;
        let status = response.status();
        if status.is_redirection() {
            return Err("The bridge endpoint redirected. Check the paired endpoint.");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "The bridge response was interrupted.")?
        {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err("The bridge response is too large.");
            }
            body.extend_from_slice(&chunk);
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&body)).map_err(|_| INVALID_RESPONSE)?;
        let ok = parsed["ok"].as_bool().ok_or(INVALID_RESPONSE)?;
        if parsed["apiVersion"] != API_VERSION {
            return Err(INVALID_RESPONSE);
        }
        if ok
            && (status != 200
                || !parsed["installationId"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&self.installation)))
        {
            return Err("The bridge response does not match the paired installation.");
        }
        println!("{parsed}");
        Ok(ok)
    }
}

fn parse_endpoint(endpoint: &str) -> Result<Url, &'static str> {
    let url = Url::parse(endpoint).map_err(|_| "The endpoint is not a URL.")?;
    if !(url.scheme() == "https" || url.scheme() == "http" && url.host_str() == Some(HOST)) {
        return Err("Use HTTPS for Serve, or HTTP on 127.0.0.1 for a local bridge.");
    }
    if url.path() != CALL_PATH
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Use the exact bridge endpoint without credentials, query, or fragment.");
    }
    Ok(url)
}

fn main() -> ExitCode {
    let args = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let call = match Call::from_args(&args) {
        Ok(call) => call,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        eprintln!("Could not start the bridge HTTP client.");
        return ExitCode::FAILURE;
    };
    match runtime.block_on(call.execute()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    struct TempTokenFile(PathBuf);

    impl TempTokenFile {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "morrow-bot-call-test-{}-{n}.tok",
                std::process::id()
            ));
            let token = format!("mmb_v1_fixture1.{}", "x".repeat(43));
            fs::write(&path, format!("{token}\n")).unwrap();
            Self(path)
        }
    }

    impl Drop for TempTokenFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn execute_with_mock_server(
        cli_installation: &str,
        response_installation: serde_json::Value,
    ) -> Result<bool, &'static str> {
        let token_file = TempTokenFile::new();
        let listener = TcpListener::bind((HOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let request_id = "11111111-2222-4333-8444-555555555555";
        let response_body = json!({
            "apiVersion": API_VERSION,
            "requestId": request_id,
            "installationId": response_installation,
            "ok": true,
            "data": {},
        })
        .to_string();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let header_end = loop {
                let read = stream.read(&mut tmp).unwrap();
                if read == 0 {
                    break None;
                }
                buf.extend_from_slice(&tmp[..read]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
            }
            .unwrap();
            let headers = String::from_utf8_lossy(&buf[..header_end]);
            let content_len = headers
                .lines()
                .find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| val.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let read = stream.read(&mut tmp).unwrap();
                if read == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..read]);
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });

        let endpoint = format!("http://{HOST}:{port}{CALL_PATH}");
        let args = vec![
            "--endpoint".to_owned(),
            endpoint,
            "--token-file".to_owned(),
            token_file.0.to_string_lossy().into_owned(),
            "--installation".to_owned(),
            cli_installation.to_owned(),
            "--operation".to_owned(),
            "mail.send".to_owned(),
            "--request-id".to_owned(),
            request_id.to_owned(),
        ];
        let call = Call::from_args(&args).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(call.execute());
        server.join().unwrap();
        result
    }

    #[test]
    fn endpoint_uses_the_pinned_bridge_path_and_secure_scheme() {
        assert_eq!(
            parse_endpoint(DEFAULT_ENDPOINT).unwrap().port(),
            Some(47831)
        );
        assert!(parse_endpoint("https://morrow.example/api/bot/v1/call").is_ok());
        for endpoint in [
            "http://localhost/api/bot/v1/call",
            "http://127.0.0.2/api/bot/v1/call",
            "https://user:pass@morrow.example/api/bot/v1/call",
            "https://morrow.example/api/bot/v1/call?",
            "https://morrow.example/api/bot/v1/call#",
            "https://morrow.example/api/bot/v1/call/",
        ] {
            assert!(parse_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn uppercase_installation_matches_lowercase_server_response() {
        let upper = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        let lower = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        assert_eq!(execute_with_mock_server(upper, json!(lower)), Ok(true));
        assert_eq!(execute_with_mock_server(lower, json!(upper)), Ok(true));
    }

    #[test]
    fn mismatched_or_non_string_installation_uuid_is_rejected() {
        let upper = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        let wrong = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        assert_eq!(
            execute_with_mock_server(upper, json!(wrong)),
            Err("The bridge response does not match the paired installation.")
        );
        assert_eq!(
            execute_with_mock_server(upper, serde_json::Value::Null),
            Err("The bridge response does not match the paired installation.")
        );
    }
}

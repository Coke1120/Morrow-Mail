use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

use serde_json::Value;

use crate::{
    cancel::CancelToken,
    runtime_seam::{
        DomainMutationSink, HttpClientHandle, HttpProfile, QoSLane, RuntimeHandle, StorageHandle,
    },
    Window,
};

/// Thread-safe callback for pushing asynchronous events from background spoke workers.
pub type AsyncEventSink = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Result of a bounded, no-redirect HTTPS GET transport probe performed by the desktop host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpsProbeTransport {
    Response { status_code: u16, body: String },
    Failed { reason: &'static str },
}

/// Host services exposed by the shared desktop runtime to domain Spoke crates during IPC dispatch.
pub trait SpokeHost {
    fn profile_dir(&self) -> Option<&Path>;
    fn window(&self) -> Window;
    fn reader_seed(&self) -> Option<&Value>;
    /// Whether the native desktop shell explicitly authorized a save destination
    /// (for example via an OS Save dialog) for the current `timeline:export` dispatch.
    fn timeline_export_shell_authorized(&self) -> bool {
        false
    }
    fn emit_event(&mut self, channel: &str, payload: Value);
    fn async_event_sink(&self) -> Option<AsyncEventSink> {
        None
    }
    fn read_secret(&self, account: &str) -> Result<Option<String>, String>;
    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String>;
    fn delete_secret(&mut self, account: &str) -> Result<bool, String>;
    fn diagnostics_note(&mut self, stage: &str, message: &str);

    fn list_accounts(&self) -> Result<Value, String> {
        Err("Account listing unavailable in stub host".to_owned())
    }

    fn active_request_cancellation(&self) -> Option<Arc<AtomicBool>> {
        None
    }

    /// Hierarchical cancellation token for the active IPC dispatch, if wired by the host.
    fn request_cancel_token(&self) -> Option<CancelToken> {
        None
    }

    /// QoS execution lane assigned to this IPC dispatch, if wired by the host.
    fn qos_lane(&self) -> Option<QoSLane> {
        None
    }

    /// Shared host async runtime handle (`AppRuntime`), if wired by the host.
    fn runtime_handle(&self) -> Option<RuntimeHandle> {
        None
    }

    /// Shared storage engine handle (`MailDbEngine`), if wired by the host.
    fn storage_handle(&self) -> Option<StorageHandle> {
        None
    }

    /// Shared segregated HTTP client handle for `profile`, if wired by the host.
    fn http_client_handle(&self, _profile: HttpProfile) -> Option<HttpClientHandle> {
        None
    }

    /// Post-commit `DomainMutation` sink invoked strictly outside DB write locks.
    fn domain_mutation_sink(&self) -> Option<DomainMutationSink> {
        None
    }

    fn load_local_archive_message(
        &self,
        _email_id: &str,
    ) -> Result<Option<Value>, (String, String)> {
        Err((
            "local_archive".to_owned(),
            "Local archive is unavailable in stub host.".to_owned(),
        ))
    }

    fn read_local_archive_attachment(
        &self,
        _email_id: &str,
        _attachment_id: &str,
        _max_bytes: usize,
    ) -> Result<Vec<u8>, (String, String)> {
        Err((
            "local_archive".to_owned(),
            "Local archive is unavailable in stub host.".to_owned(),
        ))
    }

    fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
        Err("External browser unavailable in stub host".to_owned())
    }

    fn probe_https_get(
        &mut self,
        _endpoint: &str,
        _timeout_ms: u64,
        _max_bytes: usize,
    ) -> HttpsProbeTransport {
        HttpsProbeTransport::Failed {
            reason: "unreachable",
        }
    }
}

/// Validates an external URL strictly against control chars, userinfo, and protocol allowlists.
pub fn validate_external_url(url: &str) -> Result<&str, String> {
    if url.is_empty() || url.len() > 4096 || url.trim() != url {
        return Err("External URL must be non-empty without surrounding whitespace".to_owned());
    }
    if url.bytes().any(|b| b <= 0x1f || b == 0x7f)
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("External URL contains forbidden control or whitespace characters".to_owned());
    }
    if url.bytes().any(|b| {
        matches!(
            b,
            b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'|' | b'^' | b'\\'
        )
    }) {
        return Err("External URL contains forbidden characters".to_owned());
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(
            "External URL must use an explicit https:// or loopback http:// scheme".to_owned(),
        );
    };
    if rest.starts_with('/') {
        return Err("External URL host cannot be empty".to_owned());
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err("External URL authority is missing or contains forbidden userinfo".to_owned());
    }
    if scheme.eq_ignore_ascii_case("https") {
        if authority.starts_with('[') {
            let Some(close) = authority.find(']') else {
                return Err("Invalid IPv6 host in external URL".to_owned());
            };
            let host_inner = &authority[1..close];
            let port_part = &authority[close + 1..];
            if !port_part.is_empty() && !valid_port_suffix(port_part) {
                return Err("Invalid port in external URL".to_owned());
            }
            if host_inner.parse::<Ipv6Addr>().is_err() {
                return Err("Invalid IPv6 host in external URL".to_owned());
            }
        } else {
            let host = if let Some((host, port_str)) = authority.split_once(':') {
                if host.contains(':') || !valid_port_number(port_str) {
                    return Err("Invalid port in external URL".to_owned());
                }
                host
            } else {
                authority
            };
            if !valid_https_host(host) {
                return Err("Invalid host in external URL".to_owned());
            }
        }
        return Ok(url);
    }
    if scheme.eq_ignore_ascii_case("http") {
        if let Some(after_host) = rest.strip_prefix("127.0.0.1:") {
            if let Some((port_str, _)) = after_host.split_once('/') {
                if valid_port_number(port_str) {
                    return Ok(url);
                }
            }
        }
        return Err(
            "Only loopback http://127.0.0.1:<port>/... endpoints are allowed over HTTP".to_owned(),
        );
    }
    Err("Unsupported external URL scheme".to_owned())
}

fn valid_https_host(host: &str) -> bool {
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return false;
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let mut label_count = 0usize;
    let mut last_label = "";
    for label in host.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 63
            || !bytes[0].is_ascii_alphanumeric()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
            || !bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
        label_count += 1;
        last_label = label;
    }
    label_count >= 2 && last_label.bytes().any(|b| b.is_ascii_alphabetic())
}

fn valid_port_suffix(port_part: &str) -> bool {
    port_part.strip_prefix(':').is_some_and(valid_port_number)
}

fn valid_port_number(port_str: &str) -> bool {
    !port_str.is_empty()
        && port_str.len() <= 5
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|port| port >= 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MinimalStubHost;

    impl SpokeHost for MinimalStubHost {
        fn profile_dir(&self) -> Option<&Path> {
            None
        }

        fn window(&self) -> Window {
            Window::Main
        }

        fn reader_seed(&self) -> Option<&Value> {
            None
        }

        fn emit_event(&mut self, _channel: &str, _payload: Value) {}

        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }

        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }

        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    #[test]
    fn spoke_host_defaults_fail_closed_for_stub_implementations() {
        let mut host = MinimalStubHost;
        assert!(host.list_accounts().is_err());
        assert!(host.open_external_url("https://example.com").is_err());
        assert_eq!(
            host.probe_https_get("https://example.com/api/bot/v1/call", 5000, 8192),
            HttpsProbeTransport::Failed {
                reason: "unreachable"
            }
        );
        // Phase 1 runtime seam defaults stay backward-compatible (`None`) and object-safe.
        let dyn_host: &dyn SpokeHost = &host;
        assert!(dyn_host.request_cancel_token().is_none());
        assert!(dyn_host.qos_lane().is_none());
        assert!(dyn_host.runtime_handle().is_none());
        assert!(dyn_host.storage_handle().is_none());
        assert!(dyn_host
            .http_client_handle(HttpProfile::StandardNoRedirect)
            .is_none());
        assert!(dyn_host
            .http_client_handle(HttpProfile::UpdaterBoundedRedirect)
            .is_none());
        assert!(dyn_host.domain_mutation_sink().is_none());
    }

    #[test]
    fn validate_external_url_allows_https_and_loopback_oauth_only() {
        assert_eq!(
            validate_external_url("https://accounts.google.com/o/oauth2/v2/auth?client_id=1"),
            Ok("https://accounts.google.com/o/oauth2/v2/auth?client_id=1")
        );
        assert_eq!(
            validate_external_url("https://[2001:db8::1]:8443/path"),
            Ok("https://[2001:db8::1]:8443/path")
        );
        assert_eq!(
            validate_external_url("http://127.0.0.1:4321/callback?code=ok"),
            Ok("http://127.0.0.1:4321/callback?code=ok")
        );
        assert_eq!(
            validate_external_url("http://127.0.0.1:1/"),
            Ok("http://127.0.0.1:1/")
        );

        for rejected in [
            "",
            " https://example.com",
            "https://example.com ",
            "https://example.com/a\nb",
            "https://example.com/a\x7fb",
            "https://example.com/a b",
            "https://",
            "https:///path",
            "https://:443/path",
            "https://[]/path",
            "https://user:pass@example.com/auth",
            "https://user@example.com/auth",
            "https://example.com\\@evil.com",
            "http://example.com/login",
            "http://localhost:4321/callback",
            "http://127.0.0.1/callback",
            "http://127.0.0.1:0/callback",
            "http://127.0.0.1:70000/callback",
            "http://127.0.0.1:4321",
            "http://127.0.0.1:4321?code=1",
            "http://user@127.0.0.1:4321/callback",
            "http://127.0.0.2:4321/callback",
            "http://[::1]:4321/callback",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>",
            "mailto:user@example.com",
            "morrow://local/renderer/index.html",
            "morrow-message://open/v1/abc",
        ] {
            assert!(
                validate_external_url(rejected).is_err(),
                "Expected rejection for {rejected:?}"
            );
        }
        let oversized = format!("https://example.com/{}", "a".repeat(4100));
        assert!(validate_external_url(&oversized).is_err());
    }

    #[test]
    fn w16_rust_2_rejects_unsafe_metacharacters_and_malformed_https_hosts() {
        for allowed in [
            "https://example.com/path?a=1&b=2#frag",
            "https://sub-1.example.co.uk:8443/ok",
            "https://1.1.1.1/dns-query",
            "https://[2001:db8::1]:8443/path",
            "https://[::1]/",
            "http://127.0.0.1:4321/callback?code=ok",
        ] {
            assert_eq!(
                validate_external_url(allowed),
                Ok(allowed),
                "expected allowed URL {allowed:?}"
            );
        }

        for rejected in [
            "https://example.com/a\"b",
            "https://example.com/a<b",
            "https://example.com/a>b",
            "https://example.com/a`b",
            "https://example.com/a{b",
            "https://example.com/a}b",
            "https://example.com/a|b",
            "https://example.com/a^b",
            "https://example.com/a\\b",
            "http://127.0.0.1:4321/callback?x=\"bad\"",
            "https://[not-ipv6]/",
            "https://[::1%25lo0]/",
            "https://[fe80::1%eth0]/",
            "https://./",
            "https://.example.com/",
            "https://example.com./",
            "https://evil..com/",
            "https://-bad.example.com/",
            "https://bad-.example.com/",
            "https://bad_host.example.com/",
            "https://localhost/",
            "https://999.999.999.999/",
        ] {
            assert!(
                validate_external_url(rejected).is_err(),
                "expected rejection for {rejected:?}"
            );
        }
    }
}

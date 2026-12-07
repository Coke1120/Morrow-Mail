use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

const ORIGIN: &str = "morrow://receipt-preview/";
pub const URL: &str = "morrow://receipt-preview/receipt-pdf-preview.html";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowOptions {
    pub show: bool,
    pub title: &'static str,
    pub width: u16,
    pub height: u16,
    pub min_width: u16,
    pub min_height: u16,
    pub web_preferences: Preferences,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    pub sandbox: bool,
    pub context_isolation: bool,
    pub node_integration: bool,
    pub web_security: bool,
    pub webview_tag: bool,
    pub spellcheck: bool,
    pub dev_tools: bool,
    pub background_throttling: bool,
    pub preload: &'static str,
}

pub const WINDOW_OPTIONS: WindowOptions = WindowOptions {
    show: false,
    title: "Message PDF preview",
    width: 860,
    height: 760,
    min_width: 420,
    min_height: 320,
    web_preferences: Preferences {
        sandbox: true,
        context_isolation: true,
        node_integration: false,
        web_security: true,
        webview_tag: false,
        spellcheck: false,
        dev_tools: false,
        background_throttling: false,
        preload: "receipt-pdf-preview-preload.js",
    },
};

pub fn asset(url: &str) -> Option<(&str, &'static str)> {
    static VENDOR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^vendor/pdfjs/(?:cmaps/[a-zA-Z0-9_-]+\.bcmap|standard_fonts/[a-zA-Z0-9_-]+\.(?:pfb|ttf))$").unwrap()
    });
    let relative = url.strip_prefix(ORIGIN)?;
    let content_type = match relative {
        "receipt-pdf-preview.html" => "text/html; charset=utf-8",
        "receipt-pdf-preview.css" => "text/css; charset=utf-8",
        "receipt-pdf-preview.js" | "pdf-preview.bundle.js" => "text/javascript; charset=utf-8",
        _ if VENDOR.is_match(relative) => "application/octet-stream",
        _ => return None,
    };
    Some((relative, content_type))
}

pub fn allows_request(method: &str, url: &str, resource_type: &str, allow_document: bool) -> bool {
    if method != "GET" {
        return false;
    }
    if resource_type == "mainFrame" {
        return allow_document && url == URL;
    }
    resource_type != "subFrame" && url != URL && asset(url).is_some()
}

pub fn trusted_frame(active: bool, same_sender: bool, same_main_frame: bool, url: &str) -> bool {
    active && same_sender && same_main_frame && url == URL
}

pub fn accepts_pdf_size(bytes: usize) -> bool {
    (1..=32 * 1024 * 1024).contains(&bytes)
}

pub fn preload_methods() -> impl Iterator<Item = (&'static str, &'static str)> {
    use morrow_ipc_bridge::{Request, Surface};
    Surface::ReceiptPdf
        .methods()
        .iter()
        .filter_map(|&(method, request)| match request {
            Request::Invoke(channel) => Some((method, channel.as_str())),
            Request::Send(_) => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_active_main_document_can_use_preview_ipc() {
        assert!(trusted_frame(true, true, true, URL));
        assert!(!trusted_frame(true, true, false, URL));
        assert!(!trusted_frame(false, true, true, URL));
        assert!(!allows_request("GET", URL, "mainFrame", false));
        assert!(!allows_request("POST", URL, "mainFrame", true));
    }
}

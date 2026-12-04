#![forbid(unsafe_code)]

#[cfg(windows)]
#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
#[cfg(windows)]
#[path = "../../desktop-fixture/templates.rs"]
mod templates;

#[cfg(windows)]
mod webview;

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    webview::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The native WebView2 fixture requires Windows.");
    std::process::exit(1);
}

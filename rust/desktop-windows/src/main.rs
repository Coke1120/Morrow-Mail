#![deny(unsafe_code)]

#[cfg(any(windows, test))]
mod fixture_ipc;
#[cfg(any(windows, test))]
mod live;
#[cfg(any(windows, test))]
mod native_shell;
#[cfg(windows)]
#[allow(unsafe_code)]
mod os_dialogs_ffi;
#[cfg(any(windows, test))]
mod receipt;
#[cfg(any(windows, test))]
mod single_instance;
#[cfg(any(windows, test))]
mod updater_verify;
#[cfg(any(windows, test))]
mod webview_policy;
#[cfg(any(windows, test))]
mod webview_profile;
#[cfg(any(windows, test))]
mod windows_protocol;

#[cfg(windows)]
#[path = "../../desktop-fixture/compose.rs"]
mod compose;
#[cfg(windows)]
#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
#[cfg(windows)]
#[path = "../../startup-upgrade-fixture/src/run_directory_windows.rs"]
mod run_directory;
#[cfg(windows)]
#[path = "../../desktop-fixture/startup_upgrade.rs"]
mod startup_upgrade;
#[cfg(windows)]
#[path = "../../desktop-fixture/templates.rs"]
mod templates;
#[cfg(windows)]
#[path = "../../desktop-fixture/translate.rs"]
mod translate;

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

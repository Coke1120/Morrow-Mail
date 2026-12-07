use std::{env, path::PathBuf, process::Command};

fn main() {
    let arch = match env::var("TARGET").as_deref() {
        Ok("aarch64-apple-darwin") => "arm64",
        Ok("x86_64-apple-darwin") => "x86_64",
        _ => panic!("The WKWebView desktop host requires macOS"),
    };
    let host = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("morrow-webview");
    let status = Command::new("xcrun")
        .args([
            "clang",
            "-arch",
            arch,
            "-mmacosx-version-min=11.0",
            "-fobjc-arc",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-framework",
            "AppKit",
            "-framework",
            "WebKit",
            "src/webview.m",
            "-o",
        ])
        .arg(&host)
        .status()
        .expect("start Apple clang");
    assert!(status.success(), "compile the WKWebView adapter");
    println!("cargo:rerun-if-changed=src/webview.m");
}

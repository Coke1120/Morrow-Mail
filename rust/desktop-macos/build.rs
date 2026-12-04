use std::{env, path::PathBuf, process::Command};

fn main() {
    let arch = match env::var("TARGET").as_deref() {
        Ok("aarch64-apple-darwin") => "arm64",
        Ok("x86_64-apple-darwin") => "x86_64",
        _ => panic!("The WKWebView desktop host requires macOS"),
    };
    let shim = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("webview.o");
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
            "-c",
            "src/webview.m",
            "-o",
        ])
        .arg(&shim)
        .status()
        .expect("start Apple clang");
    assert!(status.success(), "compile the WKWebView adapter");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=WebKit");
    println!(
        "cargo:rustc-link-arg-bin=morrow-desktop-macos={}",
        shim.display()
    );
    for path in ["src/webview.m", "src/preload.js", "src/smoke.js"] {
        println!("cargo:rerun-if-changed={path}");
    }
}

use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let arch = match env::var("TARGET").as_deref() {
        Ok("aarch64-apple-darwin") => "arm64",
        Ok("x86_64-apple-darwin") => "x86_64",
        _ => panic!("The WKWebView desktop host requires macOS"),
    };
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let host = out_dir.join("morrow-webview");
    // Omit CFBundleIdentifier so unbundled dev runs do not trigger UNUserNotificationCenter exceptions.
    let plist_path = out_dir.join("morrow-webview-Info.plist");
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>Morrow Mail</string>
  <key>CFBundleDisplayName</key>
  <string>Morrow Mail</string>
</dict>
</plist>
"#;
    fs::write(&plist_path, plist).expect("write morrow-webview Info.plist");
    let sectcreate = format!(
        "-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist_path.display()
    );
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
            &sectcreate,
            "src/webview.m",
            "-o",
        ])
        .arg(&host)
        .status()
        .expect("start Apple clang");
    assert!(status.success(), "compile the WKWebView adapter");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/webview.m");
}

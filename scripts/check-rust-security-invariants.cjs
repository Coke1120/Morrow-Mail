"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const ADR_PATH = "docs/adr/ADR-rust-security-review.md";

const readText = (relPath) => fs.readFileSync(path.join(root, relPath), "utf8").replace(/\r\n/g, "\n");
const isRegularFile = (relPath) => Boolean(fs.statSync(path.join(root, relPath), { throwIfNoEntry: false })?.isFile());

// Production Ed25519 SPKI digest pinned in scripts/lib/update-trust.js (legacy host/update-trust.js) and rust/updater-policy/src/manifest.rs.
const EXPECTED_UPDATE_SPKI_BYTES = [
  "0x30", "0x2a", "0x30", "0x05", "0x06", "0x03", "0x2b", "0x65", "0x70", "0x03", "0x21", "0x00",
  "0x9d", "0x09", "0x60", "0xcd", "0x5d", "0xba", "0x2e", "0x47", "0x36", "0x45", "0xec", "0x87",
  "0x3c", "0xc0", "0xd2", "0x6c", "0x23", "0xd8", "0x06", "0x0e", "0xce", "0xbc", "0xc7", "0x1b",
  "0x9c", "0xbc", "0xb6", "0x01", "0x1d", "0xcc", "0x3b", "0xaf",
];

function listTrackedRustTree() {
  return [...new Set(
    execFileSync("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "rust/"], {
      cwd: root,
      encoding: "utf8",
    }).split("\0").filter(Boolean),
  )].sort();
}

const ALLOWED_UNSAFE_FFI_MODULE = "rust/secrets-store/src/os_ffi.rs";
const ALLOWED_DENY_UNSAFE_ENTRYPOINT = "rust/secrets-store/src/lib.rs";
const ALLOWED_WINDOWS_DIALOGS_FFI_MODULE = "rust/desktop-windows/src/os_dialogs_ffi.rs";
const ALLOWED_WINDOWS_ENTRYPOINT = "rust/desktop-windows/src/main.rs";
const MAX_WINDOWS_DIALOGS_FFI_LINES = 280;

/** Verify every Rust crate entrypoint enforces #![forbid(unsafe_code)] (except audited OS FFI boundaries) and contains no unauthorized unsafe blocks. */
function checkNoUnsafeRust(rustFiles, load = readText) {
  const roots = rustFiles.filter((file) => (
    /\/src\/(?:lib|main)\.rs$/.test(file)
    || file === "rust/desktop-macos/src/live.rs"
    || file === "rust/desktop-windows/src/live.rs"
  ));
  assert.ok(roots.length >= 44, `Expected >=44 Rust crate entrypoints, found ${roots.length}`);

  for (const file of roots) {
    const src = load(file);
    if (file === ALLOWED_DENY_UNSAFE_ENTRYPOINT) {
      assert.match(src, /^#!\[deny\(unsafe_code\)\]/m, `Missing #![deny(unsafe_code)] in ${file}`);
      const allowMatches = src.match(/#\[\s*allow\s*\(\s*unsafe_code\s*\)\s*\]/g) || [];
      assert.equal(
        allowMatches.length,
        1,
        `${file} may only allow unsafe_code on its single os_ffi module`,
      );
      assert.match(
        src,
        /^#\[allow\(unsafe_code\)\]\s*\nmod os_ffi;$/m,
        `${file} must restrict #[allow(unsafe_code)] strictly to mod os_ffi;`,
      );
    } else if (file === ALLOWED_WINDOWS_ENTRYPOINT) {
      assert.match(src, /^#!\[deny\(unsafe_code\)\]/m, `Missing #![deny(unsafe_code)] in ${file}`);
      const allowMatches = src.match(/#\[\s*allow\s*\(\s*unsafe_code\s*\)\s*\]/g) || [];
      assert.equal(
        allowMatches.length,
        1,
        `${file} may only allow unsafe_code on its single os_dialogs_ffi module`,
      );
      assert.match(
        src,
        /^#\[cfg\(windows\)\]\s*\n#\[allow\(unsafe_code\)\]\s*\nmod os_dialogs_ffi;$/m,
        `${file} must restrict #[allow(unsafe_code)] strictly to #[cfg(windows)] mod os_dialogs_ffi;`,
      );
    } else {
      assert.match(src, /^#!\[forbid\(unsafe_code\)\]/m, `Missing #![forbid(unsafe_code)] in ${file}`);
    }
  }

  for (const safeWinModule of ["rust/desktop-windows/src/native_shell.rs", "rust/desktop-windows/src/webview.rs"]) {
    assert.match(
      load(safeWinModule),
      /^#!\[forbid\(unsafe_code\)\]/m,
      `Missing #![forbid(unsafe_code)] in ${safeWinModule}`,
    );
  }

  assert.ok(
    rustFiles.includes(ALLOWED_WINDOWS_DIALOGS_FFI_MODULE),
    `Missing audited Windows dialog FFI module ${ALLOWED_WINDOWS_DIALOGS_FFI_MODULE}`,
  );

  for (const file of rustFiles.filter((item) => item.endsWith(".rs"))) {
    const src = load(file);
    if (file === ALLOWED_UNSAFE_FFI_MODULE) {
      assert.match(src, /\bZeroizing\b/, `${file} must zeroize sensitive OS buffers`);
      assert.doesNotMatch(
        src,
        /\b(?:Command::new|NSTask|posix_spawnp?|execve|CreateProcess[AW]?|ShellExecute[AW]?)\b/,
        `Forbidden process spawn in audited OS FFI module ${file}`,
      );
      assert.doesNotMatch(
        src,
        /(?:["']security["']|["']powershell(?:\.exe)?["']|["']PowerShell(?:\.exe)?["']|\b(?:add-generic-password|find-generic-password|delete-generic-password)\b)/,
        `Forbidden CLI secret fallback in audited OS FFI module ${file}`,
      );
      continue;
    }
    if (file === ALLOWED_WINDOWS_DIALOGS_FFI_MODULE) {
      assert.match(src, /^#!\[cfg\(windows\)\]/m, `Missing #![cfg(windows)] in ${file}`);
      const lineCount = src.replace(/\n$/, "").split("\n").length;
      assert.ok(
        lineCount <= MAX_WINDOWS_DIALOGS_FFI_LINES,
        `Audited Windows dialog FFI module ${file} exceeds ${MAX_WINDOWS_DIALOGS_FFI_LINES} lines (found ${lineCount})`,
      );
      assert.doesNotMatch(
        src,
        /\b(?:Command::new|NSTask|posix_spawnp?|execve|CreateProcess[AW]?|ShellExecute[AW]?|WinExec)\b/,
        `Forbidden process spawn in audited Windows dialog FFI module ${file}`,
      );
      assert.doesNotMatch(
        src,
        /["'](?:powershell|pwsh|cmd|sh|bash|security)(?:\.exe)?["']/i,
        `Forbidden shell/CLI reference in audited Windows dialog FFI module ${file}`,
      );
      assert.doesNotMatch(
        src,
        /\b(?:TcpStream|TcpListener|UdpSocket|reqwest|hyper|Uri::CreateUri|LaunchUriAsync|WinHttp|InternetOpen[AW]?|HttpSendRequest[AW]?|URLDownloadToFile[AW]?)\b/,
        `Forbidden network API in audited Windows dialog FFI module ${file}`,
      );
      assert.doesNotMatch(
        src,
        /\b(?:CryptProtectData|CryptUnprotectData|CredRead[AW]?|CredWrite[AW]?|SecItem(?:Add|CopyMatching|Update|Delete)|morrow_secrets_store|SecretKey|add-generic-password|find-generic-password|delete-generic-password)\b/,
        `Forbidden credential access in audited Windows dialog FFI module ${file}`,
      );
      assert.doesNotMatch(
        src,
        /#\[\s*allow\s*\(\s*unsafe_code\s*\)\s*\]/,
        `Forbidden #[allow(unsafe_code)] in ${file}`,
      );
      continue;
    }
    if (file !== ALLOWED_DENY_UNSAFE_ENTRYPOINT && file !== ALLOWED_WINDOWS_ENTRYPOINT) {
      assert.doesNotMatch(
        src,
        /#\[\s*allow\s*\(\s*unsafe_code\s*\)\s*\]/,
        `Forbidden #[allow(unsafe_code)] in ${file}`,
      );
    }
    assert.doesNotMatch(
      src,
      /\bunsafe\s*(?:\{|(?:fn|impl|trait|extern)\b)/,
      `Forbidden unsafe block or item in ${file}`,
    );
  }

  return { crateEntrypoints: roots.length };
}

/** Verify loopback-only binding, O_NOFOLLOW/0600 token guards, constant-time grant verification, and anti-redirect rules. */
function checkLoopbackAndTokenSecurity(load = readText) {
  const botServer = load("rust/bot-server/src/lib.rs");
  assert.match(botServer, /TcpListener::bind\(\(Ipv4Addr::LOCALHOST,\s*port\)\)/, "bot-server must bind Ipv4Addr::LOCALHOST");
  assert.match(botServer, /address\.ip\(\)\s*!=\s*Ipv4Addr::LOCALHOST/, "bot-server must reject non-loopback peer IP");
  assert.match(botServer, /headers\.contains_key\("origin"\)/, "bot-server must reject requests carrying Origin header");
  assert.match(botServer, /use subtle::ConstantTimeEq;/, "bot-server must use subtle::ConstantTimeEq for grant digests");
  assert.match(botServer, /MAX_CONNECTIONS/, "bot-server must bound concurrent connections");

  const mcpBridge = load("rust/morrow-mcp-native/src/bridge.rs");
  assert.match(mcpBridge, /const BRIDGE_HOST:\s*&str\s*=\s*"127\.0\.0\.1";/, "morrow-mcp-native must target 127.0.0.1 only");
  assert.match(mcpBridge, /OFlags::NOFOLLOW/, "morrow-mcp-native must open token file with OFlags::NOFOLLOW");
  assert.match(mcpBridge, /0o077/, "morrow-mcp-native must reject group/other readable token files");
  assert.match(mcpBridge, /getuid\(\)/, "morrow-mcp-native must require token file owner == current UID");

  const mcpMain = load("rust/morrow-mcp-native/src/main.rs");
  assert.match(mcpMain, /Tokens and endpoints are not command arguments/, "morrow-mcp-native must allowlist CLI flags only");
  assert.match(mcpMain, /const MAX_ACTIVE:\s*usize\s*=\s*2;/, "morrow-mcp-native must enforce MAX_ACTIVE = 2");

  const botCall = load("rust/bot-call/src/main.rs");
  assert.match(botCall, /arg == "--token"/, "bot-call must reject --token CLI secret argument");
  assert.match(botCall, /redirect::Policy::none\(\)/, "bot-call must disable HTTP redirects");
  assert.match(botCall, /127\.0\.0\.1/, "bot-call must restrict local HTTP endpoint to 127.0.0.1");
}

/** Verify WebView confinement, strict origin/URL scheme locks, preload hardening, and updater key pinning. */
function checkWebViewAndUpdaterInvariants(rustFiles, load = readText) {
  const winWebview = load("rust/desktop-windows/src/webview.rs");
  for (const required of [
    ".with_https_scheme(true)",
    ".with_devtools(false)",
    ".with_navigation_handler",
    ".with_new_window_req_handler",
    ".with_download_started_handler",
    "X-Content-Type-Options",
    "Content-Security-Policy",
  ]) {
    assert.ok(winWebview.includes(required), `desktop-windows webview.rs missing security lock: ${required}`);
  }

  const macWebview = load("rust/desktop-macos/src/webview.m");
  for (const required of [
    "WKWebsiteDataStore nonPersistentDataStore",
    "forMainFrameOnly:YES",
    "allowsContentJavaScript = NO",
    "decidePolicyForNavigationAction",
    "didReceiveScriptMessage",
    "callAsyncJavaScript:",
    "NSDataWritingAtomic",
  ]) {
    assert.ok(macWebview.includes(required), `desktop-macos webview.m missing security lock: ${required}`);
  }

  const winPreload = load("rust/desktop-windows/src/preload.js");
  const macPreload = load("rust/desktop-macos/src/preload.js");
  assert.match(winPreload, /window\s*===\s*window\.top/, "windows preload must restrict execution to top frame");
  for (const [label, text] of [["windows preload", winPreload], ["macos preload", macPreload]]) {
    assert.match(text, /location\.href/, `${label} must restrict execution by exact entry URL`);
    assert.match(text, /Object\.freeze/, `${label} must freeze exposed bridge globals`);
    assert.doesNotMatch(text, /\b(?:eval\s*\(|new\s+Function)\b/, `${label} must not invoke dynamic JS evaluation`);
  }

  // Verify no Rust preload or live Rust module invokes raw shell interpreters outside known test/dev fixture guards.
  for (const file of rustFiles.filter((item) => item.endsWith(".rs") && !item.includes("/tests/"))) {
    const src = load(file);
    assert.doesNotMatch(
      src,
      /\bCommand::new\s*\(\s*"(?:sh|bash|zsh|cmd|cmd\.exe)"\s*\)/i,
      `Forbidden shell interpreter spawn in ${file}`,
    );
  }

  const updateTrustSrc = load("scripts/lib/update-trust.js");
  const pemMatch = updateTrustSrc.match(/-----BEGIN PUBLIC KEY-----[\s\S]+?-----END PUBLIC KEY-----/);
  assert.ok(pemMatch, "scripts/lib/update-trust.js missing Ed25519 SPKI PEM block");
  const updateTrustSpki = [...crypto.createPublicKey(pemMatch[0]).export({ type: "spki", format: "der" })]
    .map((byte) => `0x${byte.toString(16).padStart(2, "0")}`);
  assert.deepEqual(
    updateTrustSpki,
    EXPECTED_UPDATE_SPKI_BYTES,
    "scripts/lib/update-trust.js SPKI bytes mismatch",
  );

  const manifest = load("rust/updater-policy/src/manifest.rs");
  const productionKeyMatch = manifest.match(
    /pub const PRODUCTION_KEY:\s*TrustedKey\s*=\s*TrustedKey\(\s*\[([\s\S]*?)\]\s*,?\s*\);/,
  );
  assert.ok(productionKeyMatch, "updater-policy missing PRODUCTION_KEY TrustedKey block");
  const actualBytes = (productionKeyMatch[1].match(/\b0x[0-9a-fA-F]{2}\b/g) || [])
    .map((byteHex) => byteHex.toLowerCase());
  assert.deepEqual(
    actualBytes,
    EXPECTED_UPDATE_SPKI_BYTES,
    "updater-policy PRODUCTION_KEY SPKI bytes mismatch",
  );
  assert.match(manifest, /UPDATE_DOWNGRADE/, "updater-policy must reject downgrade manifests");
  assert.match(manifest, /UPDATE_REPLAY/, "updater-policy must reject replay manifests");

  const download = load("rust/updater-policy/src/download.rs");
  assert.match(download, /url\.scheme\(\)\s*!=\s*"https"/, "updater-policy download must require https scheme");
  assert.match(download, /followed < 4/, "updater-policy download must bound redirects");
}

/** Verify ADR-rust-security-review.md records all graded findings and Gate 5 references cleanly. */
function checkSecurityAdrCompleteness(load = readText, fileExists = isRegularFile) {
  assert.ok(fileExists(ADR_PATH), `Missing security review ADR: ${ADR_PATH}`);
  const adr = load(ADR_PATH);
  for (const requiredId of ["SEC-01", "SEC-02", "SEC-03", "SEC-04", "SEC-05", "SEC-06", "SEC-07"]) {
    assert.ok(adr.includes(requiredId), `${ADR_PATH} missing finding ID ${requiredId}`);
  }
  for (const domainRef of [
    "rust/desktop-macos/src/",
    "rust/desktop-windows/src/",
    "rust/desktop-windows/src/os_dialogs_ffi.rs",
    "rust/ipc-dispatcher/",
    "rust/receipt-pdf/",
    "rust/attachment-store/",
    "rust/morrow-mcp-native/",
    "rust/bot-server/",
    "rust/bot-call/",
    "rust/secrets-store/",
    "host/mail/mac-secrets.js",
    "host/mail/win-secrets.js",
    "docs/OAUTH.md",
    "docs/SIGNED_UPDATES.md",
  ]) {
    assert.ok(adr.includes(domainRef), `${ADR_PATH} omits required audit domain reference: ${domainRef}`);
  }
}

/** Negative self-tests confirming every security check fails on simulated regressions. */
function runSelfTests(rustFiles) {
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === "rust/bot-server/src/lib.rs"
        ? readText(rel).replace("#![forbid(unsafe_code)]", "// removed")
        : readText(rel)
    )),
    /Missing #!\[forbid\(unsafe_code\)\]/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === "rust/bot-server/src/lib.rs"
        ? `${readText(rel)}\nfn bad() { unsafe { } }\n`
        : readText(rel)
    )),
    /Forbidden unsafe block/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_DENY_UNSAFE_ENTRYPOINT
        ? readText(rel).replace("#![deny(unsafe_code)]", "// removed")
        : readText(rel)
    )),
    /Missing #!\[deny\(unsafe_code\)\]/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_DENY_UNSAFE_ENTRYPOINT
        ? `${readText(rel)}\n#[allow(unsafe_code)]\nmod extra {}\n`
        : readText(rel)
    )),
    /may only allow unsafe_code on its single os_ffi module/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_DENY_UNSAFE_ENTRYPOINT
        ? `${readText(rel)}\nfn bad() { unsafe { } }\n`
        : readText(rel)
    )),
    /Forbidden unsafe block/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_UNSAFE_FFI_MODULE
        ? `${readText(rel)}\nfn bad() { let _ = Command::new("security"); }\n`
        : readText(rel)
    )),
    /Forbidden process spawn in audited OS FFI module/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_UNSAFE_FFI_MODULE
        ? `${readText(rel)}\nconst CLI: &str = "powershell.exe";\n`
        : readText(rel)
    )),
    /Forbidden CLI secret fallback in audited OS FFI module/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_WINDOWS_ENTRYPOINT
        ? readText(rel).replace("#![deny(unsafe_code)]", "// removed")
        : readText(rel)
    )),
    /Missing #!\[deny\(unsafe_code\)\]/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_WINDOWS_ENTRYPOINT
        ? `${readText(rel)}\n#[allow(unsafe_code)]\nmod extra {}\n`
        : readText(rel)
    )),
    /may only allow unsafe_code on its single os_dialogs_ffi module/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_WINDOWS_ENTRYPOINT
        ? `${readText(rel)}\nfn bad() { unsafe { } }\n`
        : readText(rel)
    )),
    /Forbidden unsafe block/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === "rust/desktop-windows/src/live.rs"
        ? readText(rel).replace("#![forbid(unsafe_code)]", "// removed")
        : readText(rel)
    )),
    /Missing #!\[forbid\(unsafe_code\)\]/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === "rust/desktop-windows/src/webview.rs"
        ? readText(rel).replace("#![forbid(unsafe_code)]", "// removed")
        : readText(rel)
    )),
    /Missing #!\[forbid\(unsafe_code\)\]/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_WINDOWS_DIALOGS_FFI_MODULE
        ? readText(rel).replace("#![cfg(windows)]", "// removed")
        : readText(rel)
    )),
    /Missing #!\[cfg\(windows\)\]/,
  );
  assert.throws(
    () => checkNoUnsafeRust(rustFiles, (rel) => (
      rel === ALLOWED_WINDOWS_DIALOGS_FFI_MODULE
        ? `${readText(rel)}${"\n// extra line".repeat(290)}`
        : readText(rel)
    )),
    /exceeds 280 lines/,
  );
  for (const [snippet, pattern] of [
    [`\nfn bad() { let _ = Command::new("cmd.exe"); }\n`, /Forbidden process spawn in audited Windows dialog FFI module/],
    [`\nfn bad() { unsafe { CreateProcessW(); } }\n`, /Forbidden process spawn in audited Windows dialog FFI module/],
    [`\nfn bad() { unsafe { ShellExecuteW(); } }\n`, /Forbidden process spawn in audited Windows dialog FFI module/],
    [`\nconst SHELL: &str = "powershell.exe";\n`, /Forbidden shell\/CLI reference in audited Windows dialog FFI module/],
    [`\nfn bad() { let _ = std::net::TcpStream::connect("127.0.0.1:80"); }\n`, /Forbidden network API in audited Windows dialog FFI module/],
    [`\nfn bad() { unsafe { CryptUnprotectData(); } }\n`, /Forbidden credential access in audited Windows dialog FFI module/],
    [`\nuse morrow_secrets_store::SecretKey;\n`, /Forbidden credential access in audited Windows dialog FFI module/],
  ]) {
    assert.throws(
      () => checkNoUnsafeRust(rustFiles, (rel) => (
        rel === ALLOWED_WINDOWS_DIALOGS_FFI_MODULE ? `${readText(rel)}${snippet}` : readText(rel)
      )),
      pattern,
    );
  }
  assert.throws(
    () => checkLoopbackAndTokenSecurity((rel) => (
      rel === "rust/bot-server/src/lib.rs"
        ? readText(rel).replace("Ipv4Addr::LOCALHOST, port", "Ipv4Addr::UNSPECIFIED, port")
        : readText(rel)
    )),
    /bot-server must bind Ipv4Addr::LOCALHOST/,
  );
  assert.throws(
    () => checkLoopbackAndTokenSecurity((rel) => (
      rel === "rust/morrow-mcp-native/src/bridge.rs"
        ? readText(rel).replace("OFlags::NOFOLLOW", "OFlags::RDONLY")
        : readText(rel)
    )),
    /must open token file with OFlags::NOFOLLOW/,
  );
  assert.throws(
    () => checkWebViewAndUpdaterInvariants(rustFiles, (rel) => (
      rel === "rust/desktop-windows/src/webview.rs"
        ? readText(rel).replace(".with_devtools(false)", ".with_devtools(true)")
        : readText(rel)
    )),
    /missing security lock: \.with_devtools\(false\)/,
  );
  assert.throws(
    () => checkWebViewAndUpdaterInvariants(rustFiles, (rel) => (
      rel === "rust/updater-policy/src/manifest.rs"
        ? readText(rel).replace("0x9d, 0x09", "0x00, 0x00")
        : readText(rel)
    )),
    /PRODUCTION_KEY SPKI bytes mismatch/,
  );
  assert.throws(
    () => checkWebViewAndUpdaterInvariants(rustFiles, (rel) => (
      rel === "rust/updater-policy/src/manifest.rs"
        ? readText(rel).replace("0x9d, 0x09", "0x09, 0x9d")
        : readText(rel)
    )),
    /PRODUCTION_KEY SPKI bytes mismatch/,
  );
  assert.throws(
    () => checkWebViewAndUpdaterInvariants(rustFiles, (rel) => (
      rel === "scripts/lib/update-trust.js"
        ? readText(rel).replace("nQlgzV26", "AAAAAAAA")
        : readText(rel)
    )),
    /scripts\/lib\/update-trust\.js SPKI bytes mismatch/,
  );
  assert.throws(
    () => checkSecurityAdrCompleteness((rel) => (
      rel === ADR_PATH ? readText(rel).replaceAll("SEC-01", "REMOVED") : readText(rel)
    )),
    /missing finding ID SEC-01/,
  );
}

function main() {
  const rustFiles = listTrackedRustTree();
  const { crateEntrypoints } = checkNoUnsafeRust(rustFiles);
  checkLoopbackAndTokenSecurity();
  checkWebViewAndUpdaterInvariants(rustFiles);
  checkSecurityAdrCompleteness();
  runSelfTests(rustFiles);

  console.log(JSON.stringify({
    ok: true,
    crateEntrypoints,
    adr: ADR_PATH,
    verifiedChecks: [
      "forbid-unsafe-code",
      "loopback-and-token-guards",
      "webview-and-updater-locks",
      "security-adr-completeness",
      "negative-self-tests",
    ],
  }, null, 2));
}

if (require.main === module) {
  main();
}

module.exports = {
  checkLoopbackAndTokenSecurity,
  checkNoUnsafeRust,
  checkSecurityAdrCompleteness,
  checkWebViewAndUpdaterInvariants,
  runSelfTests,
};

"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { copyCrateLicenses } = require("./rust-crate-licenses");
const { API_VERSION, CALL_PATH, HOST, PORT } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");
const { toolsFor, uuid } = require("./fixtures/rust-parity/bot/mcp-catalog");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

const root = path.resolve(__dirname, "..");
const target = "x86_64-pc-windows-msvc";
const INSTALLATION_ID = "11111111-2222-4333-8444-555555555555";
const TOKEN = "mmb_v1_winpkgcheck01." + "x".repeat(40);

function walkFiles(dir) {
  const found = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) found.push(...walkFiles(full));
    else found.push(full);
  }
  return found;
}

function checkPackagingContracts() {
  const stageScript = fs.readFileSync(path.join(root, "rust/desktop-windows/stage-dev-package.cjs"), "utf8");
  const nsis = fs.readFileSync(path.join(root, "rust/desktop-windows/installer/native-dev.nsi"), "utf8");

  for (const needle of [
    "LICENSE",
    "LICENSE-APACHE-2.0",
    "LICENSE-MIT",
    "NOTICE",
    "THIRD_PARTY_NOTICES.md",
    "copyCrateLicenses",
    "copyRustStandardLibraryNotices",
    "morrow-mcp-native.exe",
  ]) {
    assert.ok(stageScript.includes(needle), `stage-dev-package.cjs missing ${needle}`);
  }
  assert.doesNotMatch(
    stageScript,
    /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize|bundle-mcp)\b/,
    "stage-dev-package.cjs must not reference morrow-mcp.cjs, morrow-mcp-initialize, or bundle-mcp",
  );
  assert.ok(nsis.includes('File "${STAGE_DIR}\\morrow-mcp-native.exe"'), "native-dev.nsi missing morrow-mcp-native.exe");
  assert.ok(nsis.includes('File /r "${STAGE_DIR}\\licenses"'), "native-dev.nsi missing licenses staging");
  assert.doesNotMatch(
    nsis,
    /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize)\b/,
    "native-dev.nsi must not install or uninstall morrow-mcp.cjs or morrow-mcp-initialize.exe",
  );

  // Verify copyCrateLicenses rejects unapproved crates missing bundled license files.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-crate-lic-test-"));
  try {
    const crateDir = path.join(tmp, "crate");
    const outDir = path.join(tmp, "out");
    fs.mkdirSync(crateDir, { recursive: true });
    fs.writeFileSync(path.join(crateDir, "Cargo.toml"), '[package]\nname = "unapproved-crate"\nversion = "0.1.0"\n');
    assert.throws(
      () => copyCrateLicenses(
        () => JSON.stringify({
          packages: [{
            id: "unapproved-id",
            name: "unapproved-crate",
            version: "0.1.0",
            source: "registry+https://github.com/rust-lang/crates.io-index",
            manifest_path: path.join(crateDir, "Cargo.toml"),
            license: "MIT",
            license_file: null,
          }],
        }),
        [],
        target,
        [{ package_id: "unapproved-id" }],
        outDir,
      ),
      /Missing license for unapproved-crate/,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

function checkNotices(licensesDir) {
  for (const rootNotice of ["LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"]) {
    const bundled = path.join(licensesDir, rootNotice);
    assert.ok(fs.statSync(bundled, { throwIfNoEntry: false })?.isFile(), `Missing bundled notice: ${bundled}`);
    assert.equal(
      fs.readFileSync(bundled, "utf8"),
      fs.readFileSync(path.join(root, rootNotice), "utf8"),
      `Bundled notice ${rootNotice} drifted from repository root`,
    );
  }

  const readme = fs.readFileSync(path.join(licensesDir, "README.txt"), "utf8");
  assert.ok(readme.includes("morrow-mcp-native"), "licenses/README.txt must reference morrow-mcp-native");
  assert.doesNotMatch(readme, /\bnpm license notices\b/i, "licenses/README.txt should not claim npm MCP notices");

  const stdlibHtml = path.join(licensesDir, "rust-standard-library", "COPYRIGHT-library.html");
  assert.ok(
    fs.statSync(stdlibHtml, { throwIfNoEntry: false })?.isFile() && fs.readFileSync(stdlibHtml, "utf8").length > 0,
    `Missing Rust stdlib COPYRIGHT-library.html: ${stdlibHtml}`,
  );
  const stdlibLicensesDir = path.join(licensesDir, "rust-standard-library", "licenses");
  assert.ok(
    fs.statSync(stdlibLicensesDir, { throwIfNoEntry: false })?.isDirectory() && fs.readdirSync(stdlibLicensesDir).length > 0,
    `Missing Rust stdlib licenses directory: ${stdlibLicensesDir}`,
  );

  const noticeDirs = fs.readdirSync(licensesDir);
  const cargoChecks = [
    ["rust/morrow-mcp-native/Cargo.toml", ["tokio", "hyper", "hyper-util", "http-body-util", "bytes", "serde_json", "uuid"]],
    ["rust/desktop-windows/Cargo.toml", ["rusqlite", "libsqlite3-sys", "windows-sys", "webview2-com", "webview2-com-macros", "webview2-com-sys"]],
  ];
  for (const [manifestRel, expectedCrates] of cargoChecks) {
    const metaRes = spawnCargo([
      "metadata", "--locked", "--manifest-path", path.join(root, manifestRel),
      "--format-version", "1", "--filter-platform", target,
    ], { cwd: root, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });
    assert.ifError(metaRes.error);
    assert.equal(metaRes.status, 0, metaRes.stderr);
    const metadata = JSON.parse(metaRes.stdout);
    for (const pkgName of expectedCrates) {
      const pkg = metadata.packages.find((item) => item.name === pkgName && item.source);
      assert.ok(pkg, `Expected external Cargo dep ${pkgName} in ${manifestRel} (${target})`);
      const dirName = `${pkg.name}-${pkg.version}`;
      assert.ok(noticeDirs.includes(dirName), `Missing bundled Cargo license notice dir for ${dirName}`);
      const pkgNotice = path.join(licensesDir, dirName, "package-license.txt");
      assert.ok(fs.statSync(pkgNotice, { throwIfNoEntry: false })?.isFile(), `Missing ${pkgNotice}`);
      if (pkgName.startsWith("webview2-com")) {
        const lic = path.join(licensesDir, dirName, "LICENSE");
        assert.ok(
          fs.statSync(lic, { throwIfNoEntry: false })?.isFile()
            && fs.readFileSync(lic, "utf8").includes("Copyright (c) 2021 Bill Avery"),
          `Missing MIT license file for ${dirName}`,
        );
      }
      if (pkgName === "libsqlite3-sys") {
        assert.ok(
          fs.readFileSync(pkgNotice, "utf8").includes("Bundled SQLite core: public domain"),
          "Missing SQLite public-domain attribution in libsqlite3-sys notice",
        );
      }
    }
  }
}

function nodeFreeEnv() {
  return process.env.SystemRoot
    ? { PATH: "", SystemRoot: process.env.SystemRoot }
    : { PATH: "" };
}

function spawnStdioMcp(binary, args, cwd) {
  const child = spawn(binary, args, {
    cwd,
    env: nodeFreeEnv(),
    stdio: ["pipe", "pipe", "pipe"],
  });
  const closed = once(child, "close");
  const reader = createInterface({ input: child.stdout });
  const lines = reader[Symbol.asyncIterator]();
  let stderr = "";
  child.stdin.on("error", () => {});
  child.stderr.on("data", (chunk) => { stderr += chunk.toString("utf8"); });
  const deadline = setTimeout(() => child.kill(), 15000);

  async function request(method, params, id) {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method, params, id }) + "\n");
    const { done, value } = await lines.next();
    assert.equal(done, false, `Unexpected EOF from ${binary}; stderr=${stderr}`);
    const response = JSON.parse(value);
    assert.equal(response.id, id, `Mismatched JSON-RPC id for ${method}`);
    return response;
  }

  function notify(method, params) {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method, params }) + "\n");
  }

  async function close() {
    child.stdin.end();
    const status = await closed;
    const tail = await lines.next();
    assert.equal(tail.done, true, "Expected clean EOF with no trailing stdout lines");
    return { status, stderr };
  }

  function cleanup() {
    clearTimeout(deadline);
    if (child.exitCode === null && child.signalCode === null) child.kill();
    reader.close();
  }

  return { request, notify, close, cleanup };
}

async function runZeroNodeMcpCheck(binary, scratch) {
  const tokenFile = path.join(scratch, "mcp-token");
  fs.writeFileSync(tokenFile, TOKEN, { mode: 0o600 });

  const badCli = spawnSync(binary, ["--token", "never-echo"], {
    cwd: scratch,
    env: nodeFreeEnv(),
    encoding: "utf8",
    timeout: 5000,
  });
  assert.ifError(badCli.error);
  assert.equal(badCli.status, 2, `Expected exit 2 for bad CLI args, got ${badCli.status}; stderr=${badCli.stderr}`);
  assert.equal(badCli.stdout, "");

  const bridgeCalls = [];
  const server = http.createServer(async (req, res) => {
    assert.equal(req.url, CALL_PATH);
    assert.equal(req.method, "POST");
    assert.equal(req.headers.authorization, `Bearer ${TOKEN}`);
    assert.equal(req.headers["tailscale-app-capabilities"], catalog.markerJson());

    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const call = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    assert.equal(call.apiVersion, API_VERSION);
    assert.equal(call.installationId, INSTALLATION_ID);
    assert.match(call.requestId, new RegExp(uuid));
    bridgeCalls.push(call.operation);

    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({
      apiVersion: API_VERSION,
      installationId: INSTALLATION_ID,
      requestId: call.requestId,
      ok: true,
      data: { operations: catalog.operations() },
    }));
  });

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(PORT, HOST, resolve);
  });

  const client = spawnStdioMcp(binary, ["--token-file", tokenFile, "--installation", INSTALLATION_ID], scratch);
  try {
    const init = await client.request("initialize", {
      protocolVersion: "2025-11-25",
      capabilities: {},
      clientInfo: { name: "windows-pkg-check", version: "1" },
    }, 1);
    assert.equal(init.result?.protocolVersion, "2025-11-25");
    assert.equal(init.result?.serverInfo?.name, "morrow-mail");
    assert.deepEqual(init.result?.capabilities, { tools: { listChanged: false } });

    const ping = await client.request("ping", {}, 2);
    assert.deepEqual(ping.result, {});

    client.notify("notifications/initialized", {});

    const listed = await client.request("tools/list", {}, 3);
    assert.deepEqual(listed.result?.tools, toolsFor(catalog.operations()));
    assert.deepEqual(bridgeCalls, ["bridge.describe"]);

    const closed = await client.close();
    assert.deepEqual(closed.status, [0, null], `Unexpected exit status: ${closed.stderr}`);
    assert.equal(closed.stderr, "");
  } finally {
    client.cleanup();
    await new Promise((resolve) => server.close(resolve));
  }
}

async function checkWindowsPackage() {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-win-pkg-mcp-"));
  const targetDir = path.join(scratch, "target");
  const stageDir = path.join(scratch, "stage");
  const env = { ...process.env, CARGO_TARGET_DIR: targetDir };

  try {
    execFileSync(process.execPath, [path.join(root, "scripts/check-boot-path/feature-catalog.js")], {
      cwd: root,
      env,
      stdio: "inherit",
    });

    for (const [manifestRel, extraArgs] of [
      ["rust/desktop-windows/Cargo.toml", ["--bins"]],
      ["rust/local-folder-list/Cargo.toml", []],
      ["rust/morrow-mcp-native/Cargo.toml", []],
    ]) {
      execFileSync(
        "cargo",
        ["build", "--locked", "--target", target, "--manifest-path", path.join(root, manifestRel), ...extraArgs],
        { cwd: root, env, stdio: "inherit" },
      );
    }

    const binDir = path.join(targetDir, target, "debug");
    execFileSync(
      process.execPath,
      [path.join(root, "rust/desktop-windows/stage-dev-package.cjs"), binDir, stageDir],
      { cwd: root, env, stdio: "inherit" },
    );

    for (const expectedExe of [
      "morrow-desktop-windows.exe",
      "morrow-template-list.exe",
      "morrow-local-folder-list.exe",
      "morrow-mcp-native.exe",
    ]) {
      const fullPath = path.join(stageDir, expectedExe);
      assert.ok(fs.statSync(fullPath, { throwIfNoEntry: false })?.isFile(), `Missing staged executable: ${fullPath}`);
    }

    const stagedFiles = walkFiles(stageDir);
    for (const forbidden of ["morrow-mcp.cjs", "morrow-mcp-initialize", "morrow-mcp-initialize.exe", "node.exe", "electron.exe", "app.asar"]) {
      assert.equal(
        stagedFiles.some((file) => path.basename(file).toLowerCase() === forbidden.toLowerCase()),
        false,
        `Forbidden Node/legacy artifact present in Windows staged package: ${forbidden}`,
      );
    }

    for (const appRel of [
      "app/renderer/index.html",
      "app/renderer/features-catalog.js",
      "app/shared",
      "app/resources",
      "app/rust/desktop-fixture/profile/settings.json",
    ]) {
      assert.ok(fs.existsSync(path.join(stageDir, appRel)), `Missing staged app asset: ${appRel}`);
    }

    checkNotices(path.join(stageDir, "licenses"));
    await runZeroNodeMcpCheck(path.join(stageDir, "morrow-mcp-native.exe"), scratch);
    console.log('Windows packaged zero-Node MCP & notice check passed (initialize/ping/tools/list OK with PATH="").');
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true, maxRetries: 3 });
  }
}

async function main() {
  checkPackagingContracts();
  if (process.platform === "win32") {
    await checkWindowsPackage();
  } else {
    console.log("Windows packaged zero-Node MCP & notice contract passed (Windows stage/exe check requires Windows).");
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});

"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { API_VERSION, CALL_PATH, HOST, PORT } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");
const { toolsFor, uuid } = require("./fixtures/rust-parity/bot/mcp-catalog");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

assert.equal(process.platform, "darwin", "Run on macOS");
assert.equal(process.arch, "arm64", "Run on macOS ARM64 with native Node.js");

const root = path.resolve(__dirname, "..");
const INSTALLATION_ID = "11111111-2222-4333-8444-555555555555";
const TOKEN = "mmb_v1_pkgcheck01." + "x".repeat(40);

function walkFiles(dir) {
  const found = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) found.push(...walkFiles(full));
    else found.push(full);
  }
  return found;
}

function checkMachODependencies(binary) {
  const output = execFileSync("/usr/bin/otool", ["-L", binary], { encoding: "utf8" });
  const lines = output.trim().split("\n").slice(1).map((line) => line.trim()).filter(Boolean);
  assert.ok(lines.length > 0, `Expected linked system dylibs for ${binary}`);
  for (const line of lines) {
    const lib = line.split(" (", 1)[0];
    assert.ok(
      lib.startsWith("/usr/lib/") || lib.startsWith("/System/Library/"),
      `Unexpected non-system dylib dependency in ${binary}: ${lib}`,
    );
  }
  return lines;
}

function checkCrateNotices(licensesDir) {
  const readme = fs.readFileSync(path.join(licensesDir, "README.txt"), "utf8");
  assert.ok(readme.includes("morrow-mcp-native"), "licenses/README.txt must reference morrow-mcp-native");
  assert.doesNotMatch(readme, /\bnpm license notices\b/i, "licenses/README.txt should not claim npm MCP notices");

  const stdlibHtmlPath = path.join(licensesDir, "rust-standard-library", "COPYRIGHT-library.html");
  assert.ok(fs.statSync(stdlibHtmlPath, { throwIfNoEntry: false })?.isFile(), `Missing ${stdlibHtmlPath}`);
  const stdlibHtml = fs.readFileSync(stdlibHtmlPath, "utf8");
  assert.ok(stdlibHtml.length > 0, `Empty Rust stdlib notice: ${stdlibHtmlPath}`);
  assert.match(stdlibHtml, /Rust Standard Library/i, "COPYRIGHT-library.html must identify The Rust Standard Library");
  assert.match(stdlibHtml, /Apache(?: License, Version)?\s*2\.0/i, "COPYRIGHT-library.html must mention Apache 2.0");
  assert.match(stdlibHtml, /\bMIT\b/, "COPYRIGHT-library.html must mention MIT");
  const stdlibLicensesDir = path.join(licensesDir, "rust-standard-library", "licenses");
  assert.ok(
    fs.statSync(stdlibLicensesDir, { throwIfNoEntry: false })?.isDirectory() && fs.readdirSync(stdlibLicensesDir).length > 0,
    `Missing Rust stdlib licenses directory: ${stdlibLicensesDir}`,
  );

  const metaRes = spawnCargo([
    "metadata", "--locked", "--manifest-path", path.join(root, "rust/morrow-mcp-native/Cargo.toml"),
    "--format-version", "1", "--filter-platform", "aarch64-apple-darwin",
  ], { cwd: root, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });
  assert.ifError(metaRes.error);
  assert.equal(metaRes.status, 0, metaRes.stderr);
  const metadata = JSON.parse(metaRes.stdout);

  const noticeDirs = fs.readdirSync(licensesDir);
  for (const pkgName of ["tokio", "hyper", "hyper-util", "http-body-util", "bytes", "serde_json", "uuid", "rustix"]) {
    const pkg = metadata.packages.find((item) => item.name === pkgName && item.source);
    assert.ok(pkg, `Expected external Cargo dep ${pkgName} in morrow-mcp-native metadata`);
    const dirName = `${pkg.name}-${pkg.version}`;
    assert.ok(noticeDirs.includes(dirName), `Missing bundled Cargo license notice dir for ${dirName}`);
    const pkgNotice = path.join(licensesDir, dirName, "package-license.txt");
    assert.ok(fs.statSync(pkgNotice).isFile(), `Missing ${pkgNotice}`);
  }
}

function spawnStdioMcp(binary, args, cwd) {
  const child = spawn(binary, args, {
    cwd,
    env: { PATH: "" },
    stdio: ["pipe", "pipe", "pipe"],
  });
  const closed = once(child, "close");
  const reader = createInterface({ input: child.stdout });
  const lines = reader[Symbol.asyncIterator]();
  let stderr = "";
  child.stdin.on("error", () => {});
  child.stderr.on("data", (chunk) => { stderr += chunk.toString("utf8"); });
  const deadline = setTimeout(() => child.kill("SIGKILL"), 15000);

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
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    reader.close();
  }

  return { request, notify, close, cleanup };
}

async function runZeroNodeMcpCheck(binary, scratch) {
  const tokenFile = path.join(scratch, "mcp-token");
  fs.writeFileSync(tokenFile, TOKEN, { mode: 0o600 });

  const badCli = spawnSync(binary, ["--token", "never-echo"], {
    cwd: scratch,
    env: { PATH: "" },
    encoding: "utf8",
    timeout: 5000,
  });
  assert.equal(badCli.status, 2, `Expected exit 2 for bad CLI args, got ${badCli.status}`);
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
      clientInfo: { name: "macos-pkg-check", version: "1" },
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

async function main() {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-macos-pkg-mcp-"));
  try {
    const zip = path.join(scratch, "Morrow-Mail-Rust-Dev-macos-arm64.zip");
    const installDir = path.join(scratch, "Applications");
    fs.mkdirSync(installDir, { recursive: true });

    execFileSync(process.execPath, [path.join(root, "rust/desktop-macos/package-dev.js"), zip], {
      cwd: root,
      stdio: "inherit",
    });
    execFileSync("/usr/bin/ditto", ["-x", "-k", "--rsrc", "--extattr", zip, installDir], {
      stdio: "inherit",
    });

    const app = path.join(installDir, "Morrow Mail Rust Dev.app");
    const macosDir = path.join(app, "Contents/MacOS");
    const licensesDir = path.join(app, "Contents/Resources/licenses");
    const mcpBinary = path.join(macosDir, "morrow-mcp-native");

    execFileSync("/usr/bin/codesign", ["--verify", "--deep", "--strict", app], { stdio: "inherit" });
    const stat = fs.statSync(mcpBinary);
    assert.ok(stat.isFile() && (stat.mode & 0o111) !== 0, `Missing executable: ${mcpBinary}`);

    const bundledFiles = walkFiles(app);
    for (const forbidden of ["morrow-mcp.cjs", "morrow-mcp-initialize"]) {
      assert.equal(
        bundledFiles.some((file) => path.basename(file) === forbidden),
        false,
        `Forbidden Node/legacy MCP artifact present in bundle: ${forbidden}`,
      );
    }

    const dylibs = checkMachODependencies(mcpBinary);
    checkCrateNotices(licensesDir);
    await runZeroNodeMcpCheck(mcpBinary, scratch);

    console.log(
      `macOS packaged zero-Node MCP check passed (${dylibs.length} system dylibs, initialize/ping/tools/list OK with PATH="").`,
    );
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});

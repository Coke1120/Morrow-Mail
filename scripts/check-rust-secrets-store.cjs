const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { EventEmitter } = require("node:events");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { createReader } = require("../host/mail/keychain-reader");
const oauth = require("../host/mail/oauth");

const repo = path.join(__dirname, "..");
const sentinel = "synthetic-vault-value";
const normalizedRead = async read => {
  try {
    return (await read()) === null ? "missing" : "present";
  } catch (error) {
    if (String(error.message).includes(sentinel)) throw new Error("Storage diagnostics leaked fixture data");
    return error.code;
  }
};

function backend(name, spawnOverride, reader = createReader) {
  const file = path.join(repo, "host/mail", name + "-secrets.js");
  const module = { exports: {} };
  vm.runInNewContext(readFileSync(file, "utf8"), {
    module,
    Buffer,
    require(id) {
      if (id === "child_process") return { spawnSync: spawnOverride };
      if (id === "./keychain-reader") return { createReader: reader };
      return require(path.resolve(path.dirname(file), id));
    },
  });
  return module.exports;
}

async function reads(name) {
  const cases = [0, 44, 2, null, "spawn", "timeout", "output", "cancel"];
  return Promise.all(cases.map(outcome => {
    const controller = new AbortController();
    const store = backend(name, undefined, options => createReader({
      ...options,
      timeoutMs: 25,
      maxOutput: 8,
      launch() {
        if (outcome === "spawn") throw new Error(sentinel);
        const child = new EventEmitter();
        child.stdout = new EventEmitter();
        child.kill = () => queueMicrotask(() => child.emit("close", null));
        queueMicrotask(() => {
          if (outcome === "timeout") return;
          if (outcome === "cancel") return controller.abort();
          if (outcome === "output") child.stdout.emit("data", sentinel);
          child.emit("close", outcome);
        });
        return child;
      },
    }));
    return normalizedRead(() => store.getPasswordAsync("fixture", { signal: controller.signal }));
  }));
}

async function access() {
  const savedNow = Date.now;
  const savedFetch = global.fetch;
  const scope = oauth.SCOPES.microsoft;
  const graphToken = "a." + Buffer.from(JSON.stringify({ aud: "https://graph.microsoft.com" })).toString("base64url") + ".c";
  Date.now = () => 100_000;
  global.fetch = async () => ({ ok: true, status: 200, json: async () => ({ access_token: "renewed-fixture" }) });
  try {
    const cases = [
      [160_001, sentinel], [160_000, sentinel], [99_999, sentinel], [null, sentinel],
      [160_001, ""], [160_001, sentinel, true], [160_001, graphToken], [160_001, sentinel, false, ""],
    ];
    return await Promise.all(cases.map(async ([expiry, token, forceRefresh = false, refreshToken = sentinel]) => {
      const blob = JSON.stringify({ provider: "microsoft", accessToken: token, refreshToken, expiresAt: expiry,
        grantedScopes: scope, requestedScopes: scope });
      try {
        const value = await oauth.accessTokenFor({ profile: "outlook" }, blob, "imap", { forceRefresh });
        if (value === token) return "cached";
        return value?.token === "renewed-fixture" && JSON.parse(value.store).refreshToken === refreshToken
          ? "refresh" : "unexpected-result";
      } catch (error) {
        if (error.message === "Missing refresh token. Connect the account again.") return "missing-refresh-token";
        throw new Error("Unexpected OAuth access outcome");
      }
    }));
  } finally {
    Date.now = savedNow;
    global.fetch = savedFetch;
  }
}

async function failures() {
  const scope = oauth.SCOPES.microsoft;
  const cases = [[null, null], [429, "invalid_grant"], [502, "invalid_grant"], [400, "invalid_grant"],
    [401, "invalid_client"], [200, "invalid_grant"], [400, sentinel]];
  return Promise.all(cases.map(async ([status, providerError]) => {
    try {
      await oauth.refresh("microsoft", { clientId: "fixture" }, sentinel, scope, scope, async () => {
        if (status === null) throw new Error(sentinel);
        return { ok: status >= 200 && status < 300, status, headers: {},
          json: async () => ({ error: providerError, error_description: sentinel }) };
      });
      return null;
    } catch (error) {
      if (String(error.message).includes(sentinel)) throw new Error("OAuth diagnostics leaked fixture data");
      return [error.code, error.retryable];
    }
  }));
}

function redactOutput(text) {
  return String(text ?? "")
    .replaceAll(sentinel, "[redacted]")
    .replaceAll("synthetic-sec02", "[redacted]");
}

function assertChildSuccess(label, result) {
  if (result.error || result.status !== 0) {
    if (result.error) console.error(`[${label}] error: ${redactOutput(result.error.message)}`);
    if (result.stdout) console.error(`[${label}] stdout:\n${redactOutput(result.stdout)}`);
    if (result.stderr) console.error(`[${label}] stderr:\n${redactOutput(result.stderr)}`);
    assert.ifError(result.error);
    assert.equal(result.status, 0, label);
  }
}

async function main() {
  const fixture = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path",
    path.join(repo, "rust/secrets-store/Cargo.toml"), "--example", "contract"], { encoding: "utf8" });
  if (fixture.stdout?.includes(sentinel) || fixture.stderr?.includes(sentinel)) {
    throw new Error("Rust process emitted fixture secret");
  }
  assertChildSuccess("Rust contract fixture exited unsuccessfully", fixture);
  const rust = JSON.parse(fixture.stdout);
  const mac = backend("mac", (_command, args) => {
    assert.equal(args[2], "morrow-mail");
    // Node validates argv before spawning. A NUL input never runs this executable.
    return spawnSync(process.execPath, ["--check", ...args.slice(1)]);
  });
  assert.throws(() => mac.getPassword("bad\0key"), { code: "ERR_INVALID_ARG_VALUE" });
  assert.equal(rust.invalidKey, true);
  const expressions = [];
  const filenames = [];
  const win = backend("win", (_command, args) => {
    const pathExpression = args.at(-1).match(/\('((?:''|[^'])*)' -replace '([^']+)','_'\)/);
    assert.ok(pathExpression, "Missing legacy DPAPI path expression");
    const [expression, target, disallowed] = pathExpression;
    expressions.push(expression);
    filenames.push(/^[\x00-\x7f]*$/.test(target)
      ? target.replace(/''/g, "'").replace(new RegExp(disallowed, "g"), "_")
      : null);
    return { status: 2 };
  });
  for (const id of ["", "fixture:calendar", "a/b'", "a/b'😀", "İ"]) {
    assert.equal(win.getPassword(id), null);
  }
  assert.deepEqual(rust.filenames, filenames, "DPAPI ASCII mapping and non-ASCII host delegation");
  if (process.platform === "win32") {
    // Evaluate only the expressions built from fixture IDs, without touching DPAPI or files.
    const script = [
      "$ErrorActionPreference = 'Stop'",
      "[Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::GetCultureInfo('en-US')",
      "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)",
      ...expressions.map(expression => `[Console]::WriteLine(${expression})`),
    ].join("\n");
    const actual = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-EncodedCommand",
      Buffer.from(script, "utf16le").toString("base64")], { encoding: "utf8", timeout: 30000 });
    assertChildSuccess("Windows PowerShell filename check", actual);
    assert.deepEqual(actual.stdout.replace(/^\uFEFF/, "").trimEnd().split(/\r?\n/),
      [...rust.filenames.slice(0, 3), "morrow-mail_a_b____", "morrow-mail_İ"], "Windows PowerShell filename check");
  }

  process.env.MORROW_MAIL_SECRETS = "memory";
  const secrets = require("../host/mail/secrets");
  const key = "fixture:calendar";
  const missing = secrets.getPassword(key) === null;
  secrets.setPassword(key, "");
  const empty = await secrets.getPasswordAsync(key) === "";
  const blob = JSON.stringify({ refreshToken: sentinel, futureField: [null] });
  secrets.setPassword(key, blob);
  const roundTrip = await secrets.getPasswordAsync(key) === blob;
  secrets.deletePassword(key);
  assert.deepEqual(rust.services, [mac.SERVICE, secrets.SERVICE]);
  assert.deepEqual(rust.memory, [missing, empty, roundTrip, true, await secrets.getPasswordAsync(key) === null]);
  assert.deepEqual(rust.reads, await Promise.all([reads("mac"), reads("win")]), "Storage read outcomes");
  assert.deepEqual(rust.access, await access(), "OAuth access decisions");
  assert.deepEqual(rust.failures, await failures(), "OAuth failure classification");

  // Verify SEC-02 collision-free DPAPI naming and native FFI adapter invariants.
  assert.equal(rust.dpapiFilenames.length, 7);
  assert.equal(new Set(rust.dpapiFilenames).size, rust.dpapiFilenames.length, "Collision-free DPAPI filenames");
  for (const name of rust.dpapiFilenames) {
    assert.match(name, /^v2-[0-9a-f]{64}\.dpapi$/, "Collision-free DPAPI filename format");
  }

  const libSrc = readFileSync(path.join(repo, "rust/secrets-store/src/lib.rs"), "utf8");
  const ffiSrc = readFileSync(path.join(repo, "rust/secrets-store/src/os_ffi.rs"), "utf8");
  for (const src of [libSrc, ffiSrc]) {
    assert.doesNotMatch(src, /\bCommand\s*::\s*new\b/, "Native secrets-store must not spawn CLI processes");
    assert.doesNotMatch(src, /\b(?:add-generic-password|find-generic-password|powershell\.exe)\b/,
      "Native secrets-store must not pass secrets via CLI");
  }
  for (const required of [
    "SecItemAdd", "SecItemCopyMatching", "SecItemUpdate", "SecItemDelete",
    "CryptProtectData", "CryptUnprotectData", "CRYPTPROTECT_UI_FORBIDDEN", "LocalFree", "Zeroizing",
  ]) {
    assert.ok(ffiSrc.includes(required), `Missing native OS FFI symbol/guard: ${required}`);
  }

  const unit = spawnSync("cargo", [
    "test", "--locked", "--manifest-path", path.join(repo, "rust/secrets-store/Cargo.toml"),
  ], { encoding: "utf8" });
  if (unit.stdout?.includes("synthetic-sec02") || unit.stderr?.includes("synthetic-sec02")) {
    throw new Error("Rust test process emitted synthetic secret");
  }
  assertChildSuccess("Rust secrets-store unit and native OS tests", unit);

  console.log("rust-secrets-store-ok: namespace, records, storage reads, OAuth expiry and failures, redaction, native OS adapters");
}

main().catch(error => {
  // Redact fixture sentinels while preserving real compiler/test diagnostics.
  const msg = redactOutput(error?.message || error);
  const phase = ["Storage read outcomes", "OAuth access decisions", "OAuth failure classification",
    "Rust contract fixture exited unsuccessfully", "DPAPI ASCII mapping and non-ASCII host delegation",
    "Windows PowerShell filename check", "Collision-free DPAPI filenames",
    "Rust secrets-store unit and native OS tests"].find(label => msg.includes(label));
  console.error("rust-secrets-store: parity check failed" + (phase ? " (" + phase + ")" : ""));
  if (msg) console.error(msg);
  process.exitCode = 1;
});

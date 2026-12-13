"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { readFileSync } = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { requests, expected } = require("./fixtures/rust-parity/mail-engine.json");

async function sec07LoopbackCase(manifest) {
  let tokenCalls = 0;
  let apiCalls = 0;
  const tokenServer = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      tokenCalls += 1;
      const form = new URLSearchParams(Buffer.concat(chunks).toString("utf8"));
      assert.equal(form.get("grant_type"), "refresh_token");
      assert.equal(form.get("refresh_token"), "rt-1");
      res.setHeader("Content-Type", "application/json");
      res.end(JSON.stringify({ access_token: "access-refreshed", expires_in: 3600 }));
    });
  });
  const apiServer = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      apiCalls += 1;
      res.setHeader("Content-Type", "application/json");
      if (apiCalls === 1) {
        assert.equal(req.method, "GET");
        assert.equal(req.headers.authorization, "Bearer access-stale");
        res.statusCode = 401;
        res.end(JSON.stringify({ error: "expired" }));
        return;
      }
      if (apiCalls === 2) {
        assert.equal(req.method, "GET");
        assert.equal(req.headers.authorization, "Bearer access-refreshed");
        res.end(JSON.stringify({ ok: true }));
        return;
      }
      if (apiCalls === 3) {
        assert.equal(req.method, "POST");
        assert.equal(req.headers.authorization, "Bearer access-refreshed");
        res.statusCode = 401;
        res.end(JSON.stringify({ error: "insufficient_scope" }));
        return;
      }
      assert.equal(req.method, "POST");
      res.statusCode = 503;
      res.end(JSON.stringify({ error: "unavailable" }));
    });
  });
  await new Promise(resolve => tokenServer.listen(0, "127.0.0.1", resolve));
  await new Promise(resolve => apiServer.listen(0, "127.0.0.1", resolve));
  try {
    const child = spawn("cargo", ["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity", "--", "--sec07-loopback"], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    child.stdin.end(JSON.stringify({ tokenPort: tokenServer.address().port, apiPort: apiServer.address().port }));
    const stdout = await new Promise((resolve, reject) => {
      let out = "";
      let err = "";
      child.stdout.on("data", chunk => { out += chunk; });
      child.stderr.on("data", chunk => { err += chunk; });
      child.on("error", reject);
      child.on("close", code => (code === 0 ? resolve(out) : reject(new Error(err || `exit ${code}`))));
    });
    const result = JSON.parse(stdout);
    assert.equal(result.compensatedOk, true);
    assert.equal(result.uncertainOk, true);
    assert.equal(result.getStatus, 200);
    assert.equal(result.getBody, "{\"ok\":true}");
    assert.equal(result.persistedAccessToken, "access-refreshed");
    assert.equal(result.post401Code, "scope_missing");
    assert.equal(result.post503Code, "unknown_mutation");
    assert.equal(result.staleIncarnationCode, "account_removed");
    assert.equal(tokenCalls, 1);
    assert.equal(apiCalls, 4);
  } finally {
    await new Promise(resolve => tokenServer.close(resolve));
    await new Promise(resolve => apiServer.close(resolve));
  }
}

async function main() {
  const manifest = path.join(__dirname, "../rust/mail-engine/Cargo.toml");
  const rust = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path",
    manifest, "--example", "parity"], {
    input: JSON.stringify(requests), encoding: "utf8",
  });
  if (rust.error) throw rust.error;
  assert.equal(rust.status, 0, rust.stderr);
  const results = JSON.parse(rust.stdout);
  assert.equal(results.length, expected.length);
  for (const [i, exp] of expected.entries()) {
    assert.deepEqual(results[i], exp, `${requests[i].op} fixture ${i + 1}`);
  }
  await sec07LoopbackCase(manifest);
  const formatOutput = res => [res.stdout, res.stderr].filter(Boolean).join("\n");
  const storageTests = spawnCargo([
    "test", "--locked", "--manifest-path", manifest, "--lib", "storage::tests",
  ], { encoding: "utf8" });
  if (storageTests.error) throw storageTests.error;
  assert.equal(storageTests.status, 0, formatOutput(storageTests));
  const ipcTests = spawnCargo([
    "test", "--locked", "--manifest-path", manifest, "--lib", "ipc::tests",
  ], { encoding: "utf8" });
  if (ipcTests.error) throw ipcTests.error;
  assert.equal(ipcTests.status, 0, formatOutput(ipcTests));
  const transportTests = spawnCargo([
    "test", "--locked", "--manifest-path", manifest, "--lib", "transport::tests",
  ], { encoding: "utf8" });
  if (transportTests.error) throw transportTests.error;
  assert.equal(transportTests.status, 0, formatOutput(transportTests));
  const ipcSource = readFileSync(path.join(__dirname, "../rust/mail-engine/src/ipc.rs"), "utf8");
  for (const ch of [
    "mail:discoverMail", "mail:connectImapSmtp", "mail:addAccount", "mail:migrateGmail",
    "mail:cancelOAuth", "mail:oauthStatus", "mail:googleOauthStatus", "mail:importGoogleOauth",
    "mail:clearGoogleOauth", "mail:removeAccount", "mail:setAccountLabel", "mail:setOnline",
    "mail:listFromNetwork", "mail:moveFolder", "mail:folderManagement", "mail:send",
    "mail:grantOrganize", "mail:grantVacation", "mail:grantRules",
  ]) {
    assert.ok(ipcSource.includes(`"${ch}"`), `mail-engine ipc.rs missing channel ${ch}`);
  }
  const storageSource = readFileSync(path.join(__dirname, "../rust/mail-engine/src/storage.rs"), "utf8");
  assert.ok(storageSource.includes("ON CONFLICT(id) DO UPDATE SET"), "storage.rs must use ON CONFLICT(id) DO UPDATE SET instead of INSERT OR REPLACE");
  assert.ok(!storageSource.includes("INSERT OR REPLACE INTO messages"), "storage.rs must not use destructive INSERT OR REPLACE INTO messages");
  for (const idx of [
    "idx_messages_account_folder_sort",
    "idx_messages_folder_nocase_sort",
    "idx_messages_global_sort",
    "idx_messages_account_unread_sort",
    "idx_messages_account_gmail",
    "idx_messages_account_folder_uid",
  ]) {
    assert.ok(storageSource.includes(idx), `storage.rs missing composite index ${idx}`);
  }
  const transportProd = readFileSync(path.join(__dirname, "../rust/mail-engine/src/transport.rs"), "utf8").split("\nmod tests {")[0];
  assert.ok(transportProd.includes("COALESCE(draft_pending, 0) = 0"), "transport.rs must gate remote body persist on draft_pending = 0");
  assert.ok(!transportProd.includes("image/svg+xml"), "transport.rs production code must never whitelist image/svg+xml");
  console.log(`rust-mail-engine parity ok (${requests.length} fixtures + SEC-07 127.0.0.1:0 loopback + 19 mail-engine IPC channels + RF-S2 invariants)`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

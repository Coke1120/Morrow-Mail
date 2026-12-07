"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const httpLib = require("node:http");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("mail-client.json.gz");

async function sec07LoopbackCase(manifest) {
  let tokenCalls = 0;
  const server = httpLib.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      const form = new URLSearchParams(Buffer.concat(chunks).toString("utf8"));
      tokenCalls += 1;
      res.setHeader("Content-Type", "application/json");
      if (tokenCalls === 1) {
        assert.equal(form.get("grant_type"), "authorization_code");
        assert.equal(form.get("code"), "code-ok-99");
        assert.equal(form.get("code_verifier"), "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        res.end(JSON.stringify({ access_token: "access-1", refresh_token: "refresh-keep-me", expires_in: 3600 }));
        return;
      }
      if (tokenCalls === 2) {
        assert.equal(form.get("grant_type"), "refresh_token");
        assert.equal(form.get("refresh_token"), "refresh-keep-me");
        res.end(JSON.stringify({ access_token: "access-2", expires_in: 3600 }));
        return;
      }
      res.statusCode = 400;
      res.end(JSON.stringify({
        error: "invalid_grant",
        error_description: "Bearer ya29.fake-secret-leak client_secret=secret-xyz",
      }));
    });
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const tokenPort = server.address().port;
  try {
    const child = spawn(process.env.CARGO || "cargo", ["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity", "--", "--sec07-loopback"], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    child.stdin.end(JSON.stringify({ tokenPort }));
    let stdout = "";
    let stderr = "";
    let triggered = false;
    child.stderr.on("data", chunk => { stderr += chunk; });
    const hitCallback = pathAndQuery => new Promise((resolve, reject) => {
      const req = httpLib.get(`http://127.0.0.1:${triggered}${pathAndQuery}`, res => {
        res.resume();
        res.on("end", resolve);
      });
      req.on("error", reject);
    });
    const output = await new Promise((resolve, reject) => {
      child.stdout.on("data", async chunk => {
        stdout += chunk;
        const match = stdout.match(/^READY (\d+)\r?\n/);
        if (match && !triggered) {
          triggered = Number(match[1]);
          try {
            await hitCallback("/favicon.ico");
            await hitCallback("/api/oauth/google/callback?state=wrong-state&code=bad");
            await hitCallback("/api/oauth/google/callback?state=noise-2&code=bad2");
            await hitCallback("/api/oauth/google/callback?state=expected-state-42-sec07-valid-state&code=code-ok-99");
          } catch (err) {
            reject(err);
          }
        }
      });
      child.on("error", reject);
      child.on("close", code => {
        if (code !== 0) reject(new Error(stderr || `exit ${code}`));
        else resolve(stdout.replace(/^READY \d+\r?\n/, ""));
      });
    });
    const result = JSON.parse(output);
    assert.equal(result.callbackCode, "code-ok-99");
    assert.equal(result.ignoredNoiseCount, 2);
    assert.equal(result.exchangedAccess, "access-1");
    assert.equal(result.exchangedRefresh, "refresh-keep-me");
    assert.equal(result.retainedRefresh, "refresh-keep-me");
    assert.equal(result.refreshedAccess, "access-2");
    assert.equal(result.needsRefreshEarly, true);
    assert.equal(result.needsRefreshFresh, false);
    assert.equal(result.redactedErrCode, "needs_auth");
    assert.equal(result.redactedProviderCode, "invalid_grant");
    assert.equal(result.redactedHasSecret, false);
    assert.deepEqual(result.imapRetrySequence, [true, false]);
  } finally {
    await new Promise(resolve => server.close(resolve));
  }
}

async function main() {
  const manifest = path.join(__dirname, "../rust/mail-client/Cargo.toml");
  const rust = spawnCargo(["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(requests),
    encoding: "utf8", timeout: 120_000,
  });
  assert.ifError(rust.error);
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, expected.length);
  expected.forEach((exp, i) => assert.deepEqual(actual[i], exp, `mail-client case ${i + 1} (${requests[i].kind})`));
  await sec07LoopbackCase(manifest);
  console.log(`Mail client Rust parity passed (${requests.length} synthetic cases + SEC-07 127.0.0.1:0 loopback).`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

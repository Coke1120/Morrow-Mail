"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { CALL_PATH, API_VERSION, MAX_RESPONSE_BYTES } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const root = path.join(__dirname, "..");
const manifest = path.join(root, "rust", "bot-call", "Cargo.toml");
const requestId = "12345678-1234-ABCD-1234-1234567890ab";
const installation = "fixture-installation";
const success = { apiVersion: API_VERSION, ok: true, installationId: installation };
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function invoke(command, prefix, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, [...prefix, ...args], { timeout: 35000 });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (part) => { stdout += part; });
    child.stderr.setEncoding("utf8").on("data", (part) => { stderr += part; });
    child.on("error", reject);
    child.on("close", (code, signal) => {
      try {
        if (signal) throw new Error(`CLI exited with ${signal}`);
        resolve({ code, stderr, stdout: stdout ? JSON.parse(stdout) : null });
      } catch (error) {
        reject(error);
      }
    });
  });
}

async function main() {
  const target = resolveTargetDir(root, "rust/bot-call");
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-bot-call-parity-"));
  const binary = path.join(target, "debug", process.platform === "win32" ? "morrow-bot-call.exe" : "morrow-bot-call");
  const cli = [process.execPath, [path.join(__dirname, "morrow-bot-call.js")]];
  const received = [];
  let respond;
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks);
    received.push({ method: req.method, url: req.url, headers: req.headers, body });
    respond(res, body);
  });
  try {
    const build = spawnSync("cargo", ["build", "--locked", "--manifest-path", manifest, "--target-dir", target], { stdio: "inherit" });
    assert.ifError(build.error);
    assert.equal(build.status, 0);
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const endpoint = `http://127.0.0.1:${server.address().port}${CALL_PATH}`;
    const tokenFile = path.join(scratch, "token");
    const paramsFile = path.join(scratch, "params");
    fs.writeFileSync(tokenFile, "\uFEFF fixture-token\r\n", { mode: 0o600 });
    fs.writeFileSync(paramsFile, JSON.stringify({ folder: "inbox", query: "測試", nested: [true, null, 0.25] }));
    const args = (operation = "mail.list_cached", id = requestId, url = endpoint) => [
      "--endpoint", url, "--token-file", tokenFile, "--installation", installation,
      "--operation", operation, ...(id ? ["--request-id", id] : []),
    ];
    const reply = (value, status = 200, headers = { "content-type": "application/json; charset=utf-8" }) => (res, body) => {
      let out = value;
      if (out && typeof out === "object" && !("requestId" in out)) {
        const reqId = JSON.parse(body).requestId;
        out = { ...out, requestId: reqId };
      }
      res.writeHead(status, headers);
      res.end(JSON.stringify(out));
    };

    async function compare(label, flags, result, expectedBody, response = reply(success), nodeStderr = result.stderr) {
      respond = response;
      const before = received.length;
      const [node, rust] = await Promise.all([invoke(...cli, flags), invoke(binary, [], flags)]);
      const expected = { stdout: null, stderr: "", ...result };
      if (expected.stdout && typeof expected.stdout === "object" && !("requestId" in expected.stdout)) {
        const { requestId: nodeId, ...nodeOut } = node.stdout || {};
        const { requestId: rustId, ...rustOut } = rust.stdout || {};
        if (expectedBody?.requestId) {
          assert.equal(nodeId, expectedBody.requestId, label + " node requestId");
          assert.equal(rustId, expectedBody.requestId, label + " rust requestId");
        } else {
          assert.match(nodeId || "", uuid, label + " node requestId");
          assert.match(rustId || "", uuid, label + " rust requestId");
        }
        assert.deepEqual({ ...node, stdout: nodeOut }, { ...rust, stdout: rustOut, stderr: nodeStderr ?? "" }, label);
        assert.deepEqual({ ...rust, stdout: rustOut }, expected, label);
      } else {
        assert.deepEqual(node, { ...rust, stderr: nodeStderr ?? "" }, label);
        assert.deepEqual(rust, expected, label);
      }
      const calls = received.slice(before);
      assert.equal(calls.length, expectedBody ? 2 : 0, label);
      for (const { method, url, headers, body } of calls) {
        assert.equal(method, "POST", label);
        assert.equal(url, CALL_PATH, label);
        assert.equal(headers.accept, "application/json", label);
        assert.equal(headers["content-type"], "application/json; charset=utf-8", label);
        assert.equal(headers.authorization, "Bearer fixture-token", label);
        assert.equal(headers["tailscale-app-capabilities"], catalog.markerJson(), label);
        assert.equal(Number(headers["content-length"]), body.length, label);
        const parsed = JSON.parse(body);
        if (!expectedBody.requestId) {
          assert.match(parsed.requestId, uuid, label);
          delete parsed.requestId;
        }
        assert.deepEqual(parsed, { apiVersion: API_VERSION, installationId: installation, ...expectedBody }, label);
      }
    }

    await compare("missing flags", [], { code: 2, stderr: "Required: --token-file --installation --operation\n" });
    await compare("inline token guard", [...args(), "--token", "fixture-secret"], {
      code: 2, stderr: "Pass the secret with --token-file, not --token.\n",
    });
    for (const url of ["http://localhost" + CALL_PATH, endpoint + "/extra", endpoint + "?q=1", endpoint + "#fragment", endpoint.replace("://", "://user:password@")]) {
      const stderr = url.includes("localhost")
        ? "Use HTTPS for Serve, or HTTP on 127.0.0.1 for a local bridge."
        : "Use the exact bridge endpoint without credentials, query, or fragment.";
      await compare("invalid endpoint", args(undefined, requestId, url), { code: 2, stderr: stderr + "\n" });
    }
    fs.writeFileSync(tokenFile, "first\nsecond\n");
    await compare("multiline token", args(), { code: 2, stderr: "The token file must hold one line.\n" });
    fs.writeFileSync(tokenFile, "\uFEFF fixture-token\r\n");

    for (const operation of catalog.operations()) {
      const required = catalog.operation(operation).requestId === "required-uuid";
      if (required) {
        await compare(operation + " UUID required", args(operation, "invalid"), {
          code: 2, stderr: operation + " requires --request-id with a UUID. Retry that same id.\n",
        });
      }
      await compare(operation, args(operation, required ? requestId : ""), { code: 0, stdout: success },
        { operation, params: {}, ...(required ? { requestId } : {}) });
    }
    await compare("params JSON and explicit echo id", [...args(), "--params-file", paramsFile], { code: 0, stdout: success },
      { operation: "mail.list_cached", requestId, params: JSON.parse(fs.readFileSync(paramsFile)) });
    fs.writeFileSync(paramsFile, "{");
    await compare("invalid params", [...args(), "--params-file", paramsFile], {
      code: 2, stderr: "Could not read the params file.\n",
    });

    for (const operation of ["unknown.operation", "draft.proposals.submit", "mail.send"]) {
      const envelope = { apiVersion: API_VERSION, requestId, installationId: installation, operation, params: "" };
      const params = "x".repeat(catalog.requestBytes(operation) - Buffer.byteLength(JSON.stringify(envelope)));
      fs.writeFileSync(paramsFile, JSON.stringify(params));
      const flags = [...args(operation), "--params-file", paramsFile];
      await compare(operation + " exact request cap", flags, { code: 0, stdout: success }, { requestId, operation, params });
      fs.writeFileSync(paramsFile, JSON.stringify(params + "x"));
      await compare(operation + " above request cap", flags, { code: 2, stderr: "The request is too large.\n" });
    }

    const body = { operation: "mail.list_cached", requestId, params: {} };
    const failure = { apiVersion: API_VERSION, requestId: null, ok: false, error: { code: "FORBIDDEN" } };
    await compare("structured bridge error", args(), { code: 1, stdout: failure }, body, reply(failure, 403));
    await compare("wrong response content type", args(), {
      code: 1, stderr: "The endpoint did not return a bridge response.\n",
    }, body, reply(success, 200, { "content-type": "text/plain" }));
    await compare("mismatched response requestId", args(), {
      code: 1, stderr: "The endpoint did not return a bridge response.\n",
    }, body, reply({ ...success, requestId: "99999999-9999-4999-8999-999999999999" }));
    await compare("wrong installation", args(), {
      code: 1, stderr: "The bridge response does not match the paired installation.\n",
    }, body, reply({ ...success, installationId: "other" }));
    await compare("wrong success HTTP status", args(), {
      code: 1, stderr: "The bridge response does not match the paired installation.\n",
    }, body, reply(success, 201));
    await compare("HTML proxy error", args(), {
      code: 1, stderr: "The endpoint did not return a bridge response.\n",
    }, body, (res) => { res.writeHead(502).end("<html>private proxy page</html>"); });
    await compare("redirect is never followed", args(), {
      code: 1, stderr: "The bridge endpoint redirected. Check the paired endpoint.\n",
    }, body, (res) => { res.writeHead(302, { location: endpoint }).end(); });
    const successWithId = { ...success, requestId };
    const successJson = JSON.stringify(successWithId);
    await compare("exact response cap", args(), { code: 0, stdout: successWithId }, body,
      (res) => {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(successJson.padEnd(MAX_RESPONSE_BYTES));
      });
    // Node can emit aborted synchronously during destroy() before its size diagnostic.
    await compare("above response cap", args(), {
      code: 1, stderr: "The bridge response is too large.\n",
    }, body, (res) => { res.end("x".repeat(MAX_RESPONSE_BYTES + 1)); }, "The bridge response was interrupted.\n");
    await compare("interrupted response", args(), {
      code: 1, stderr: "The bridge response was interrupted.\n",
    }, body, (res) => {
      res.writeHead(200, { "content-length": 100 });
      res.write("{}");
      setTimeout(() => res.destroy(), 100);
    });
    await compare("ordinary call deadline", args(), {
      code: 1, stderr: "The bridge did not answer securely within the call deadline.\n",
    }, body, () => {});
    await compare("send transport error keeps retry guidance", args("mail.send"), {
      code: 1, stderr: "The bridge did not answer within the send deadline. Retry the same --request-id.\n",
    }, { ...body, operation: "mail.send" }, (res) => { res.destroy(); });
    console.log("Rust and Node bot-call loopback parity passed.");
  } finally {
    server.closeAllConnections();
    server.close();
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});

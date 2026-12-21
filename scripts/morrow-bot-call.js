#!/usr/bin/env node
"use strict";

const fs = require("fs");
const http = require("http");
const https = require("https");
const crypto = require("crypto");
const { API_VERSION, CALL_PATH, HOST, PORT, MAX_RESPONSE_BYTES } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");

function fail(message, code) {
  process.stderr.write(`${message}\n`);
  process.exit(code);
}

const args = process.argv.slice(2);
if (args.includes("--token")) fail("Pass the secret with --token-file, not --token.", 2);

function flag(name) {
  const index = args.indexOf(name);
  if (index < 0) return "";
  const value = args[index + 1];
  if (!value || value.startsWith("--")) return "";
  return value;
}

const endpoint = flag("--endpoint") || `http://${HOST}:${PORT}${CALL_PATH}`;
const tokenFile = flag("--token-file");
const installation = flag("--installation");
const operation = flag("--operation");
const paramsFile = flag("--params-file");
const requestFlag = flag("--request-id");
if (!tokenFile || !installation || !operation) {
  fail("Required: --token-file --installation --operation", 2);
}
const requiresId = catalog.operation(operation)?.requestId === "required-uuid";
if (requiresId && !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(requestFlag)) {
  fail(operation + " requires --request-id with a UUID. Retry that same id.", 2);
}

let url;
try {
  url = new URL(endpoint);
} catch {
  fail("The endpoint is not a URL.", 2);
}
if (url.protocol !== "https:" && !(url.protocol === "http:" && url.hostname === HOST)) {
  fail("Use HTTPS for Serve, or HTTP on 127.0.0.1 for a local bridge.", 2);
}
if (url.username || url.password || url.hash || url.pathname !== CALL_PATH || url.search) {
  fail("Use the exact bridge endpoint without credentials, query, or fragment.", 2);
}

const MAX_TOKEN_BYTES = 512;
const MAX_PARAMS_FILE_BYTES = 48 * 1024;

let token = "";
let tokenFd = null;
try {
  const before = fs.lstatSync(tokenFile);
  if (!before.isFile() || before.isSymbolicLink()) throw new Error("not-file");
  if (process.platform !== "win32" && before.nlink !== 1) throw new Error("hardlink");
  const flags = fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW || 0);
  tokenFd = fs.openSync(tokenFile, flags);
  const stat = fs.fstatSync(tokenFd);
  if (!stat.isFile() || stat.size < 1 || stat.size > MAX_TOKEN_BYTES) throw new Error("size");
  if (process.platform !== "win32") {
    if (stat.dev !== before.dev || stat.ino !== before.ino || stat.nlink !== 1) throw new Error("changed");
    if ((stat.mode & 0o077) !== 0) throw new Error("mode");
    if (typeof process.getuid === "function" && stat.uid !== process.getuid()) throw new Error("uid");
  }
  const buf = Buffer.alloc(MAX_TOKEN_BYTES + 1);
  let total = 0;
  while (total < buf.length) {
    const read = fs.readSync(tokenFd, buf, total, buf.length - total, null);
    if (read === 0) break;
    total += read;
  }
  if (total > MAX_TOKEN_BYTES) throw new Error("size");
  token = new TextDecoder("utf-8", { fatal: true }).decode(buf.subarray(0, total)).trim();
} catch {
  fail("Could not read the token file.", 2);
} finally {
  if (tokenFd !== null) {
    try { fs.closeSync(tokenFd); } catch {}
  }
}
if (!token || token.includes("\n") || token.includes("\r")) fail("The token file must hold one line.", 2);

let params = {};
if (paramsFile) {
  let paramsFd = null;
  let bytes;
  try {
    paramsFd = fs.openSync(paramsFile, fs.constants.O_RDONLY);
    const buf = Buffer.alloc(MAX_PARAMS_FILE_BYTES + 1);
    let total = 0;
    while (total < buf.length) {
      const read = fs.readSync(paramsFd, buf, total, buf.length - total, null);
      if (read === 0) break;
      total += read;
    }
    bytes = buf.subarray(0, total);
  } catch {
    fail("Could not read the params file.", 2);
  } finally {
    if (paramsFd !== null) {
      try { fs.closeSync(paramsFd); } catch {}
    }
  }
  if (bytes.length > MAX_PARAMS_FILE_BYTES) fail("The request is too large.", 2);
  try {
    params = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  } catch {
    fail("Could not read the params file.", 2);
  }
}

const requestId = requiresId ? requestFlag : (requestFlag || crypto.randomUUID());
const body = JSON.stringify({
  apiVersion: API_VERSION,
  requestId,
  installationId: installation,
  operation,
  params,
});
if (Buffer.byteLength(body) > catalog.requestBytes(operation)) fail("The request is too large.", 2);
const marker = catalog.markerJson();
const transport = url.protocol === "https:" ? https : http;
const req = transport.request({
  hostname: url.hostname,
  port: url.port || (url.protocol === "https:" ? 443 : 80),
  path: url.pathname,
  method: "POST",
  headers: {
    "content-type": "application/json; charset=utf-8",
    accept: "application/json",
    authorization: `Bearer ${token}`,
    "tailscale-app-capabilities": marker,
    "content-length": Buffer.byteLength(body),
  },
}, (res) => {
  // Node's HTTPS defaults verify the certificate and hostname. Do not follow
  // redirects with a bearer credential, or print arbitrary proxy error pages.
  if (res.statusCode >= 300 && res.statusCode < 400) fail("The bridge endpoint redirected. Check the paired endpoint.", 1);
  const chunks = [];
  let bytes = 0;
  res.on("data", (chunk) => {
    bytes += chunk.length;
    if (bytes > MAX_RESPONSE_BYTES) {
      res.destroy();
      fail("The bridge response is too large.", 1);
    }
    chunks.push(chunk);
  });
  res.on("error", () => fail("The bridge response was interrupted.", 1));
  res.on("aborted", () => fail("The bridge response was interrupted.", 1));
  res.on("end", () => {
    clearTimeout(deadline);
    const contentType = String(res.headers["content-type"] || "");
    const mediaType = contentType.split(";")[0].trim().toLowerCase();
    if (mediaType !== "application/json") {
      fail("The endpoint did not return a bridge response.", 1);
    }
    const text = Buffer.concat(chunks).toString("utf8");
    let parsed = null;
    try { parsed = JSON.parse(text); } catch { fail("The endpoint did not return a bridge response.", 1); }
    const requestMatches = parsed && (
      parsed.requestId === requestId || (parsed.ok === false && parsed.requestId === null)
    );
    if (!parsed || parsed.apiVersion !== API_VERSION || typeof parsed.ok !== "boolean" || !requestMatches) {
      fail("The endpoint did not return a bridge response.", 1);
    }
    if (parsed.ok && (res.statusCode !== 200 || parsed.installationId !== installation)) {
      fail("The bridge response does not match the paired installation.", 1);
    }
    process.stdout.write(`${JSON.stringify(parsed)}\n`);
    process.exit(parsed.ok ? 0 : 1);
  });
});
const deadline = setTimeout(() => req.destroy(new Error("deadline")), catalog.responseTimeoutMs(operation));
req.on("error", () => {
  clearTimeout(deadline);
  if (operation === "mail.send") fail("The bridge did not answer within the send deadline. Retry the same --request-id.", 1);
  fail("The bridge did not answer securely within the call deadline.", 1);
});
req.end(body);

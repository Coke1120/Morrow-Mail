"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const path = require("node:path");
const libmime = require("libmime");
const mime = require("../host/mail/mime-decoding");
const { decodeBytes } = require("../host/mail/mime-decode-rust");

const setting = "MORROW_RUST_MIME_DECODE";
const executable = process.env[setting] || path.resolve(__dirname, "../rust/mime-decode/target/release",
  process.platform === "win32" ? "morrow-mime-decode.exe" : "morrow-mime-decode");
const limit = 256 * 1024;

function invoke(args, input) {
  return spawnSync(executable, args, { input, env: {}, timeout: 2000, maxBuffer: 3 * limit + 5 });
}

function native(args, input, expected) {
  const child = invoke(args, input);
  assert.ifError(child.error);
  assert.equal(child.status, 0, args.join(" "));
  assert.deepEqual(child.stdout, Buffer.from("MD1:" + expected));
}

async function main() {
  delete process.env[setting];
  const allBytes = Buffer.from(Array.from({ length: 256 }, (_, index) => index));
  const bodies = [
    [Buffer.alloc(0), "utf-8"],
    [Buffer.from("香港 Café 😀"), "utf8"],
    [Buffer.from("\uFEFF\uFEFFtext �"), "UTF-8"],
    [Buffer.from([0xe2, 0x82, 0x41, 0xed, 0xa0, 0x80, 0xf0, 0x9f]), "utf-8"],
    [allBytes, "iso-8859-1"],
    [allBytes, "windows-1252"],
    [Buffer.alloc(limit, 0xff), "utf-8"],
  ].map(([bytes, charset]) => ({ bytes, charset, expected: mime.decode(bytes, charset) }));
  const headers = [
    "Invoice =?iso-8859-1?q?Caf=E9_=80?= due",
    "=?UTF-8?B?5Lk=?=\r\n =?utf8?b?iw==?=",
    "=?utf-8?q?=C?= =?UTF-8?Q?3=A9?=",
    "=?utf-8?B?4piD?= \t=?windows-1252?Q?_=80?=",
    "=?utf-8?B?8J-YgA?= literal =?cp1252?Q?=81_and_=XZ?=",
    "=?utf-8?B?77u/77+9?= =?utf-8?B?8J8=?=",
    "=?utf-8?B?YQ===Yg==?= =?utf-8?B??=",
  ];
  const fallbackHeaders = [
    "=?UTF-8?Q?unfinished",
    "=?utf-8?Q?= C3=A9?=",
    "=?big5?Q?=A4=A4?=",
    "=?x-unknown?B?YWJj?=",
    "=?utf-8*en?Q?Caf=C3=A9?=",
    "香港 =?UTF-8?Q?Caf=C3=A9?=",
  ];
  const fallbackBodies = [
    [Buffer.from([0xa4, 0xa4]), "big5"],
    [Buffer.from([0xef, 0xbb, 0xbf, 0xff]), "x-unknown"],
    [Buffer.alloc(limit + 1, 0xe9), "iso-8859-1"],
  ].map(([bytes, charset]) => ({ bytes, charset, expected: mime.decode(bytes, charset) }));
  const source = Buffer.from("Content-Type: text/plain; charset=ISO-8859-1\r\n"
    + "Content-Transfer-Encoding: base64\r\n\r\nY4CB6Q==\r\n");
  const quality = await mime.inspectSource(source);
  assert.equal(quality.textLossy, true);

  process.env[setting] = executable;
  for (const { bytes, charset, expected } of bodies) {
    const normalized = libmime.normalizeCharset(charset);
    native(["body", normalized], bytes, Number(expected.lossy) + expected.text);
    assert.deepEqual(decodeBytes(bytes, normalized), expected, charset);
    assert.deepEqual(mime.decode(bytes, charset), expected, charset);
  }
  for (const value of headers) {
    const expected = libmime.decodeWords(value);
    native(["header"], value, "0" + expected);
    assert.equal(mime.decodeHeader(value), expected, value);
  }
  for (const value of fallbackHeaders) {
    const result = invoke(["header"], value);
    assert.ifError(result.error);
    assert.equal(result.status, 1);
    assert.equal(result.stdout.length, 0);
    assert.equal(mime.decodeHeader(value), libmime.decodeWords(value), value);
  }
  const oversized = invoke(["body", "utf-8"], Buffer.alloc(limit + 1));
  assert.ifError(oversized.error);
  assert.equal(oversized.status, 1);
  assert.equal(oversized.stdout.length, 0);
  for (const { bytes, charset, expected } of fallbackBodies) {
    assert.equal(decodeBytes(bytes, libmime.normalizeCharset(charset)), undefined, charset);
    assert.deepEqual(mime.decode(bytes, charset), expected, charset);
  }
  assert.deepEqual(await mime.inspectSource(source), quality);

  for (const override of [undefined, "relative-helper", path.join(executable, "missing"), process.execPath]) {
    if (override === undefined) delete process.env[setting];
    else process.env[setting] = override;
    assert.deepEqual(mime.decode(bodies[3].bytes, bodies[3].charset), bodies[3].expected);
    assert.equal(mime.decodeHeader(headers[0]), libmime.decodeWords(headers[0]));
  }
  console.log("Rust MIME parity passed (7 byte cases, 7 headers, MIME stream, and fallback checks).");
}

function exercisePackaged(bundle) {
  const requireFromApp = process.getBuiltinModule("module").createRequire(bundle + "/Contents/Resources/app.asar/package.json");
  const assert = requireFromApp("node:assert/strict");
  const { app } = requireFromApp("electron");
  const { join } = requireFromApp("node:path");
  const fs = requireFromApp("node:fs");
  const key = "MORROW_RUST_MIME_DECODE";
  assert.ok(app.isPackaged);
  assert.equal(process.platform, "darwin");
  assert.equal(process.arch, "arm64");
  assert.equal(process.env[key], undefined);
  const helper = join(process.resourcesPath, "morrow-rust", "morrow-mime-decode");
  fs.accessSync(helper, fs.constants.X_OK);
  const { decodeBytes } = requireFromApp("./host/mail/mime-decode-rust");
  const mime = requireFromApp("./host/mail/mime-decoding");
  const messages = [
    ["=?UTF-8?Q?Caf=C3=A9?=", Buffer.from("香港 Café 😀 ".repeat(80)), "UTF-8"],
    ["=?windows-1252?Q?Total_=80?=", Buffer.alloc(4096, 0xe9), "windows-1252"],
    ["=?big5?Q?=A4=A4?=", Buffer.from([0xa4, 0xa4]), "big5"],
    ["=?UTF-8?Q?unfinished", Buffer.from([0xe2, 0x82, 0x41]), "UTF-8"],
  ];
  const decode = ([header, bytes, charset]) => [mime.decodeHeader(header), mime.decode(bytes, charset)];
  const modes = [undefined, "", helper, join(process.resourcesPath, "missing-helper"), "/usr/bin/true"];
  const results = modes.map(mode => {
    if (mode === undefined) delete process.env[key];
    else process.env[key] = mode;
    const native = decodeBytes(messages[0][1], "UTF-8");
    assert.equal(Boolean(native), mode === undefined || mode === helper, String(mode));
    return messages.map(decode);
  });
  for (const result of results) assert.deepEqual(result, results[1]);

  const timing = [20, 100, 250].map(count => {
    function median(mode) {
      if (mode === "Rust") delete process.env[key];
      else process.env[key] = "";
      const samples = Array.from({ length: 3 }, () => {
        const start = performance.now();
        for (let index = 0; index < count; index++) decode(messages[index % messages.length]);
        return performance.now() - start;
      });
      return Number(samples.sort((a, b) => a - b)[1].toFixed(2));
    }
    const rustMs = median("Rust");
    const jsMs = median("JS");
    return { messages: count, rustMs, jsMs, overheadMs: Number((rustMs - jsMs).toFixed(2)) };
  });
  return { cases: modes.length, timing };
}

async function packaged(bundle) {
  const fs = require("node:fs/promises");
  const profile = await fs.mkdtemp(path.join(require("node:os").tmpdir(), "morrow-mime-"));
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([name]) => !/^(MORROW_|ELECTRON_|NODE_OPTIONS$)/.test(name)));
  Object.assign(env, { HOME: profile, MORROW_USER_DATA: profile, MORROW_MAIL_DIR: profile, MORROW_MAIL_SECRETS: "memory" });
  const app = path.resolve(bundle);
  const child = spawn(path.join(app, "Contents/MacOS/Morrow Mail"),
    ["--inspect=127.0.0.1:0", `--user-data-dir=${profile}`], { env, stdio: ["ignore", "ignore", "pipe"] });
  let diagnostics = "";
  let socket;
  const closed = new Promise(resolve => child.once("close", resolve));
  child.stderr.setEncoding("utf8").on("data", chunk => { diagnostics += chunk; });
  const delay = require("node:timers/promises").setTimeout;
  try {
    const url = await Promise.race([
      (async () => {
        for (let attempt = 0; attempt < 100; attempt++) {
          const url = diagnostics.match(/Debugger listening on (ws:\/\/127\.0\.0\.1:\d+\/\S+)/)?.[1];
          if (url) return url;
          await delay(50);
        }
        throw new Error(`Packaged Electron inspector did not start: ${diagnostics}`);
      })(),
      new Promise((_, reject) => child.once("error", reject)),
    ]);
    socket = new WebSocket(url);
    await new Promise((resolve, reject) => {
      socket.addEventListener("open", resolve, { once: true });
      socket.addEventListener("error", reject, { once: true });
    });
    let request = 0;
    function evaluate(expression) {
      const id = ++request;
      return new Promise((resolve, reject) => {
        const timeout = setTimeout(() => {
          socket.removeEventListener("message", receive);
          reject(new Error(`Packaged MIME check timed out: ${diagnostics}`));
        }, 30_000);
        function receive(event) {
          const reply = JSON.parse(event.data);
          if (reply.id !== id) return;
          clearTimeout(timeout);
          socket.removeEventListener("message", receive);
          const failure = reply.error?.message || reply.result.exceptionDetails?.exception?.description;
          if (failure) reject(new Error(failure));
          else resolve(reply.result.result.value);
        }
        socket.addEventListener("message", receive);
        socket.send(JSON.stringify({ id, method: "Runtime.evaluate", params: { expression, returnByValue: true } }));
      });
    }
    for (let attempt = 0; attempt < 100; attempt++) {
      if (await evaluate("typeof process !== 'undefined' && Boolean(process.versions.electron)")) break;
      await delay(50);
    }
    const result = await evaluate(`(${exercisePackaged})(${JSON.stringify(app)})`);
    assert.equal(result.cases, 5);
    console.log(JSON.stringify(result, null, 2));
  } finally {
    socket?.close();
    child.kill();
    await closed;
    await fs.rm(profile, { recursive: true, force: true });
  }
}

const check = process.argv[2] ? packaged(process.argv[2]) : main();
check.catch(error => {
  console.error(error);
  process.exitCode = 1;
});

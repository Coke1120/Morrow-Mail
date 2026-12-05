"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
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

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});

"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { resolveTargetDir } = require("./lib/cargo-target-dir");
const { bodies } = loadParityFixture("mime-decode.json.gz");

const normalizeCharset = (charset) => {
  const lower = String(charset || "").trim().toLowerCase();
  if (lower === "utf8" || lower === "utf-8") return "UTF-8";
  if (lower === "iso-8859-1" || lower === "latin1") return "ISO-8859-1";
  if (lower === "windows-1252" || lower === "cp1252") return "WINDOWS-1252";
  return String(charset || "").trim().toUpperCase();
};

const root = path.resolve(__dirname, "..");
const targetDir = resolveTargetDir(root, "rust/mime-decode");
const executable = process.env.MORROW_RUST_MIME_DECODE || path.resolve(
  targetDir,
  "release",
  process.platform === "win32" ? "morrow-mime-decode.exe" : "morrow-mime-decode",
);
const limit = 256 * 1024;

function ensureBuilt() {
  if (process.env.MORROW_RUST_MIME_DECODE) return;
  const build = spawnSync("cargo", [
    "build", "--release", "--locked", "--manifest-path", path.join(root, "rust/mime-decode/Cargo.toml"),
    "--target-dir", targetDir,
  ], { cwd: root, encoding: "utf8", timeout: 120_000 });
  assert.ifError(build.error);
  assert.equal(build.status, 0, build.stderr);
}

function invoke(args, input) {
  return spawnSync(executable, args, { input, env: {}, encoding: null, timeout: 2000, maxBuffer: 3 * limit + 5 });
}

function native(args, input, expected) {
  const child = invoke(args, input);
  assert.ifError(child.error);
  assert.equal(child.status, 0, `${args.join(" ")}: ${child.stderr?.toString()}`);
  assert.deepEqual(child.stdout, Buffer.from("MD1:" + expected));
}

async function main() {
  ensureBuilt();

  for (const { b64, charset, expected } of bodies) {
    const bytes = Buffer.from(b64, "base64");
    const normalized = normalizeCharset(charset);
    native(["body", normalized], bytes, Number(expected.lossy) + expected.text);
  }

  const headers = [
    ["Invoice =?iso-8859-1?q?Caf=E9_=80?= due", "Invoice Caf\u00e9 \u20ac due"],
    ["=?UTF-8?B?5Lk=?=\r\n =?utf8?b?iw==?=", "\u4e4b"],
    ["=?utf-8?q?=C?= =?UTF-8?Q?3=A9?=", "\u00e9"],
    ["=?utf-8?B?4piD?= \t=?windows-1252?Q?_=80?=", "\u2603 \u20ac"],
    ["=?utf-8?B?8J-YgA?= literal =?cp1252?Q?=81_and_=XZ?=", "\ud83d\ude00 literal \ufffd and =XZ"],
    ["=?utf-8?B?77u/77+9?= =?utf-8?B?8J8=?=", "\ufeff\ufffd\ufffd"],
    ["=?utf-8?B?YQ===Yg==?= =?utf-8?B??=", "ab"],
  ];
  for (const [value, expected] of headers) {
    native(["header"], value, "0" + expected);
  }

  const fallbackHeaders = [
    "=?UTF-8?Q?unfinished",
    "=?utf-8?Q?= C3=A9?=",
    "=?big5?Q?=A4=A4?=",
    "=?x-unknown?B?YWJj?=",
    "=?utf-8*en?Q?Caf=C3=A9?=",
    "香港 =?UTF-8?Q?Caf=C3=A9?=",
  ];
  for (const value of fallbackHeaders) {
    const result = invoke(["header"], value);
    assert.ifError(result.error);
    assert.equal(result.status, 1);
    assert.equal(result.stdout.length, 0);
  }

  const oversized = invoke(["body", "utf-8"], Buffer.alloc(limit + 1));
  assert.ifError(oversized.error);
  assert.equal(oversized.status, 1);
  assert.equal(oversized.stdout.length, 0);

  for (const [bytes, charset] of [
    [Buffer.from([0xa4, 0xa4]), "big5"],
    [Buffer.from([0xef, 0xbb, 0xbf, 0xff]), "x-unknown"],
  ]) {
    const res = invoke(["body", normalizeCharset(charset)], bytes);
    assert.ifError(res.error);
    assert.equal(res.status, 1);
  }

  console.log("Rust MIME parity passed (7 byte cases, 7 headers, fallback & size limits).");
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});

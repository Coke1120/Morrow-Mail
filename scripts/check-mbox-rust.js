"use strict";

const assert = require("node:assert/strict");
const { mkdtemp, open, rm, writeFile } = require("node:fs/promises");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");
const { test } = require("node:test");
const { entries } = require("../host/mail/mbox-reader");
const { MAX_CHUNK, startScanner } = require("../host/mail/mbox-rust");

const binary = resolve(process.argv[2] || "rust/mbox-scan/target/release/morrow-mbox-scan");
const delimiter = "From fixtures Thu Nov  5 10:00:00 2026\r\n";
const first = Buffer.concat([
  Buffer.from(delimiter + "Subject: one\r\n\r\n>From body\r\n>>From quoted\n"),
  Buffer.from([0, 255, 13, 10]),
]);
const second = Buffer.from(delimiter + "Subject: two\n\nFinal line without LF");
const fixture = Buffer.concat([first, second]);

async function read(path, executable, options = {}, start = 0) {
  if (executable) process.env.MORROW_MBOX_SCAN = executable;
  else delete process.env.MORROW_MBOX_SCAN;
  const file = await open(path, "r");
  const output = [];
  try {
    for await (const entry of entries(file, start, { variant: "mboxrd", ...options })) output.push(entry);
    return { output };
  } catch (error) {
    return { output, error: [error.code, error.message] };
  } finally {
    await file.close();
  }
}

test("the built scanner handles binary input and consecutive requests", async () => {
  const scanner = startScanner(binary);
  try {
    assert.deepEqual(await scanner.newlines(Buffer.from([0, 10, 255, 10]), 12), [13, 15]);
    assert.deepEqual(await scanner.newlines(Buffer.from("EOF"), 0), []);
    const window = Buffer.alloc(MAX_CHUNK, 65);
    window[MAX_CHUNK - 1] = 10;
    assert.deepEqual(await scanner.newlines(window, 0), [MAX_CHUNK - 1]);
  } finally {
    scanner.close();
  }
});

test("Rust and JS return the same entries, raw bytes, offsets and failures", async t => {
  const dir = await mkdtemp(join(tmpdir(), "morrow-mbox-rust-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const file = join(dir, "mailbox");
  const cases = [
    { input: fixture, count: 2 },
    { input: Buffer.concat([first, Buffer.from(("A".repeat(197) + "\n").repeat(1500)), second]), count: 2 },
    { input: fixture, count: 2, options: { variant: "mboxo", limits: { chunk: 1 } } },
    { input: fixture, count: 1, start: first.length },
    { input: Buffer.concat([first, Buffer.alloc(65, 65)]), count: 0,
      options: { limits: { line: 64, chunk: 7 } }, error: "mbox_line" },
    { input: fixture, count: 2, options: { limits: { message: 25 } } },
    { input: Buffer.concat([first, Buffer.from(delimiter + "broken")]), count: 0, error: "mbox_ambiguous" },
    { input: Buffer.from(delimiter + "Content-Length: 0\n\n"), count: 0, error: "mbox_variant" },
    { input: Buffer.from("Subject: no envelope\n\n"), count: 0, error: "mbox_format" },
    { input: Buffer.alloc(0), count: 0 },
  ];
  for (const { input, count, options, start, error } of cases) {
    await writeFile(file, input);
    const legacy = await read(file, undefined, options, start);
    assert.equal(legacy.output.length, count);
    assert.equal(legacy.error?.[0], error);
    assert.deepEqual(await read(file, binary, options, start), legacy);
  }

  await writeFile(file, fixture);
  const legacy = await read(file);
  assert.deepEqual(await read(file, join(dir, "missing-binary")), legacy);
  assert.deepEqual(await read(file, process.execPath), legacy);
  const canceled = await read(file, binary, {
    check() { throw Object.assign(new Error("Canceled fixture"), { code: "cancel" }); },
  });
  assert.deepEqual(canceled, { output: [], error: ["cancel", "Canceled fixture"] });

  for (const executable of [undefined, binary]) {
    const progress = [];
    const result = await read(file, executable, {
      limits: { chunk: 23 },
      progress(position) { progress.push(position); },
      check() {
        if (progress.length === 2) throw Object.assign(new Error("Canceled fixture"), { code: "cancel" });
      },
    });
    assert.deepEqual(result, canceled);
    assert.deepEqual(progress, [23, 46]);
  }
});

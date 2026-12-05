"use strict";

// macOS arm64. Run npm ci with Node 24+, then run this file with Node.
// --smoke uses small fixtures and skips the graphical desktop launches.
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { performance } = require("node:perf_hooks");

const root = path.resolve(__dirname, "..");
const digest = bytes => createHash("sha256").update(bytes).digest("hex");
const binary = (crate, name = "morrow-" + crate) => path.join(root, "rust", crate, "target/release", name);
const json = data => Buffer.from(JSON.stringify(data));
const u32 = value => {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32LE(value);
  return bytes;
};

function run(label, command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: root, timeout: 120_000, killSignal: "SIGKILL", maxBuffer: 32 * 1024 ** 2, ...options,
  });
  if (result.error || result.status !== 0) {
    // Child diagnostics and fixture payloads stay out of benchmark logs.
    throw new Error(`${label} failed (${result.error?.code || result.signal || result.status})`);
  }
  return result;
}

async function nodeWork(name, dir, mode) {
  const file = path.join(dir, name);
  if (name === "mbox-scan" || name === "mbox-archive") {
    const { entries } = require("../host/mail/mbox-reader");
    const handle = await fs.promises.open(path.join(dir, "mbox-scan"), "r");
    try {
      const rows = [];
      for await (const entry of entries(handle, 0, { variant: "mboxrd" })) {
        assert.ok(entry.raw && !entry.failure, "MBOX fixture did not parse");
        rows.push([entry.start, entry.end, digest(entry.raw)]);
      }
      return json(rows);
    } finally {
      await handle.close();
    }
  }
  if (name === "eml") {
    const { readEml } = require("../host/mail/eml-source");
    const { LIMITS } = require("../host/mail/mbox-reader");
    const { stamp } = require("../host/mail/mbox-import");
    const stat = fs.statSync(file);
    const result = await readEml({ source: file, size: stat.size, sourceStamp: stamp(stat) }, LIMITS, stamp, () => {});
    assert.ok(result.raw && !result.failure, "EML fixture did not parse");
    return json(digest(result.raw));
  }
  if (name === "sqlite-fts") {
    const { DatabaseSync } = require("node:sqlite");
    const db = new DatabaseSync(path.join(dir, "mail.sqlite"), { readOnly: true });
    try {
      const { sql, bindings } = JSON.parse(fs.readFileSync(file));
      return json(db.prepare(sql).all(...bindings).map(({ rowid }) => [rowid]));
    } finally {
      db.close();
    }
  }
  if (name === "ipc") {
    const context = vm.createContext({ require: () => ({ contextBridge: { exposeInMainWorld() {} }, ipcRenderer: {} }) });
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/preload.js"), "utf8"), context, { timeout: 1000 });
    return json(vm.runInContext("({ invoke: Array.from(INVOKE), events: Array.from(EVENTS) })", context));
  }

  const bytes = fs.readFileSync(file);
  if (name === "mbox-frame") return Buffer.from("MFR1" + bytes.toString("latin1").replace(/(^|\n)(>*From )/g, "$1>$2"), "latin1");
  if (name === "mime") {
    const { decode } = require("../host/mail/mime-decoding");
    const { text, lossy, unsupported, uncertain } = decode(bytes, "windows-1252");
    assert.ok(!unsupported && !uncertain, "Unexpected MIME fallback");
    return Buffer.from(`MD1:${Number(lossy)}${text}`);
  }
  if (name === "timeline") {
    const { splitText } = require("../host/timeline/extract");
    return json(JSON.parse(bytes).map(({ text, limit }) => splitText(text, limit)));
  }
  assert.equal(name, "zip-crc32");
  const { crc32 } = require("../host/mail/zip-bytes");
  const length = Number(mode);
  return Buffer.concat(Array.from({ length: bytes.length / length }, (_, index) =>
    u32(crc32(bytes.subarray(index * length, (index + 1) * length)))));
}

function build(crate, example) {
  const target = path.join(root, "rust", crate);
  run(crate + " build", "cargo", ["build", "--locked", "--release", "--manifest-path", path.join(target, "Cargo.toml"),
    "--target-dir", path.join(target, "target"), ...(example ? ["--example", example] : ["--bins"])]);
}

function sample(label, command, args, options) {
  const start = performance.now();
  const { stdout, stderr } = run(label, "/usr/bin/time", ["-lp", command, ...args], options);
  const elapsedMs = Math.round((performance.now() - start) * 10) / 10;
  const diagnostics = stderr.toString();
  const rssBytes = Number(diagnostics.match(/^\s*(\d+)\s+maximum resident set size$/m)?.[1]);
  assert.ok(rssBytes > 0, "Missing macOS RSS receipt");
  return { elapsedMs, rssBytes, stdout, diagnostics };
}

function desktop(dir, env) {
  const electronPath = require("electron");
  run("Electron SQLite ABI (run electron-builder install-app-deps if this fails)", electronPath,
    ["-e", 'new (require("better-sqlite3"))(":memory:").close()'], { env: { ...env, ELECTRON_RUN_AS_NODE: "1" } });
  const staged = path.join(dir, "native");
  for (const file of ["renderer", "rust/desktop-fixture", "rust/desktop-macos/src/preload.js"]) {
    const destination = path.join(staged, file);
    fs.mkdirSync(path.dirname(destination), { recursive: true });
    fs.cpSync(path.join(root, file), destination, { recursive: true });
  }
  const script = path.join(staged, "rust/desktop-fixture/smoke.js");
  const source = fs.readFileSync(script, "utf8");
  assert.ok(source.includes("rail.click();") && source.includes("assert(rows.map") &&
    source.includes('return "Saved theme applied'), "Native smoke markers changed");
  fs.writeFileSync(script, source.replace("rail.click();", "const templatesStarted = performance.now();\nrail.click();")
    .replace("assert(rows.map", "const templatesMs = performance.now() - templatesStarted;\nassert(rows.map")
    .replace('return "Saved theme applied', 'return `BENCH ${JSON.stringify({ didFinishEpochMs, templatesMs })}` + "; Saved theme applied')
    .replace(/^/, "const didFinishEpochMs = performance.timeOrigin + performance.now();\n"));
  const electron = run("Electron startup", process.execPath, ["scripts/check-electron-startup.cjs"], {
    env: { ...env, MORROW_BASELINE: "1" },
  }).stdout.toString().trim().split("\n").filter(line => line.startsWith("{")).map(line => JSON.parse(line));
  assert.deepEqual(electron.map(row => row.profile), ["fresh", "restart"]);
  const launchEpochMs = Date.now();
  const { elapsedMs, rssBytes, diagnostics, stdout } = sample("WKWebView smoke", binary("desktop-macos"), [staged, "--smoke"], { env });
  const metrics = JSON.parse(diagnostics.match(/^WKWebView BENCH (\{[^\n]+?\}); Saved theme applied/m)?.[1] || "null");
  assert.ok(metrics?.didFinishEpochMs > launchEpochMs && metrics.templatesMs > 0, "Missing native renderer timings");
  assert.match(stdout.toString(), /Rust Templates replies=4/);
  return { electron, native: { loadMs: Math.round(metrics.didFinishEpochMs - launchEpochMs),
    templatesMs: Math.round(metrics.templatesMs * 10) / 10, elapsedMs, rssBytes } };
}

function bench(smoke) {
  assert.equal(`${process.platform}/${process.arch}`, "darwin/arm64", "Requires macOS arm64 for comparable RSS");
  const { DatabaseSync } = require("node:sqlite");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-bench-"));
  const env = { PATH: process.env.PATH, TMPDIR: os.tmpdir(), HOME: dir, TZ: "UTC" };
  try {
    const count = smoke ? 10 : 10_000;
    const zipCount = smoke ? 2 : 16;
    const zipSize = smoke ? 4096 : 2 ** 20;
    const message = "From: fixture@example.invalid\r\nSubject: Synthetic mail\r\n";
    const body = "\r\n>>From fixture\r\n";
    const eml = Buffer.from(message + "X-Fixture: synthetic\r\n".repeat(smoke ? 1 : 5000) + body);
    const envelope = Buffer.from("From fixture Thu Jan  1 00:00:00 1970\r\n");
    const mbox = Buffer.concat(Array(count).fill(Buffer.concat([envelope, Buffer.from(message + body)])));
    const offsets = [];
    for (let index = mbox.indexOf(10); index !== -1; index = mbox.indexOf(10, index + 1)) offsets.push(index);
    const archive = json({ op: "entries", raw: [...mbox], offsets, start: 0, variant: "mboxrd" });
    const frame = Buffer.from("From fixture\r\n>>From quoted\nSynthetic body\r\n".repeat(smoke ? 10 : 100_000));
    const mime = Buffer.alloc(smoke ? 64 : 256 * 1024, 0xe9);
    const zip = Buffer.alloc(zipCount * zipSize, 0x5a);
    const timeline = json(Array.from({ length: smoke ? 2 : 128 }, () =>
      ({ op: "split", text: "字 🌱 synthetic \\ \"\n".repeat(smoke ? 4 : 512), limit: 512 })));
    const fts = json({ sql: "SELECT rowid FROM fixture WHERE fixture MATCH ? ORDER BY rowid LIMIT ?", bindings: ["keyword", 512] });
    const dbFile = path.join(dir, "mail.sqlite");
    const db = new DatabaseSync(dbFile);
    try {
      db.exec("CREATE VIRTUAL TABLE fixture USING fts5(subject, tokenize='unicode61'); BEGIN");
      const insert = db.prepare("INSERT INTO fixture VALUES (?)");
      for (let index = 0; index < count; index++) insert.run(index % 4 ? "Synthetic ordinary" : "Synthetic keyword 東京");
      db.exec("COMMIT");
    } finally {
      db.close();
    }
    const source = { "mbox-scan": mbox, "mbox-frame": frame, eml, mime, "zip-crc32": zip, timeline, "sqlite-fts": fts };
    for (const [name, bytes] of Object.entries(source)) fs.writeFileSync(path.join(dir, name), bytes);

    for (const crate of ["mbox-scan", "mboxrd-frame", "eml-header", "mime-decode", "zip-crc32", "cached-mail-page"]) build(crate);
    build("mbox-archive", "parity");
    build("timeline-ai-core", "parity");
    build("ipc-bridge", "inventory");
    if (!smoke) build("desktop-macos");
    const asNode = (name, mode = "") => [process.execPath, [__filename, "--worker", name, dir, mode]];
    const cases = [
      ["mbox-scan", asNode("mbox-scan"), { MORROW_MBOX_SCAN: binary("mbox-scan") }],
      ["mbox-archive", [binary("mbox-archive", "examples/parity"), [binary("mboxrd-frame"), binary("eml-header")], archive]],
      ["mbox-frame", [binary("mboxrd-frame"), [], frame]],
      ["eml", asNode("eml"), { MORROW_RUST_EML_HEADER: binary("eml-header") }],
      ["mime", [binary("mime-decode"), ["body", "windows-1252"], mime]],
      ["zip-crc32", [binary("zip-crc32"), [], Buffer.concat([u32(zipCount),
        ...Array.from({ length: zipCount }, (_, i) => Buffer.concat([u32(zipSize), zip.subarray(i * zipSize, (i + 1) * zipSize)]))])]],
      ["sqlite-fts", [binary("cached-mail-page"), [dbFile], fts]],
      ["timeline", [binary("timeline-ai-core", "examples/parity"), [], timeline]],
      ["ipc", [binary("ipc-bridge", "examples/inventory"), []]],
    ];
    const [[rustSqlite]] = JSON.parse(run("Rust SQLite version", binary("cached-mail-page"), [dbFile],
      { input: json({ sql: "SELECT sqlite_version()", bindings: [] }), env }).stdout);
    console.log(JSON.stringify({ mode: smoke ? "smoke" : "full", revision: run("Git revision", "git", ["rev-parse", "HEAD"]).stdout.toString().trim(),
      host: { os: run("macOS version", "/usr/bin/sw_vers", ["-productVersion"]).stdout.toString().trim(),
        osBuild: run("macOS build", "/usr/bin/sw_vers", ["-buildVersion"]).stdout.toString().trim(), cpu: os.cpus()[0].model, arch: process.arch, node: process.version, nodeSqlite: process.versions.sqlite, rustSqlite,
        rustc: run("Rust version", "rustc", ["--version"]).stdout.toString().trim() },
      fixture: { mboxMessages: count, sqliteRows: count, sqliteBytes: fs.statSync(dbFile).size, zipEntries: zipCount, zipEntryBytes: zipSize,
        timelineRequests: smoke ? 2 : 128, archiveRequestBytes: archive.length, bytes: Object.fromEntries(Object.entries(source).map(([name, bytes]) => [name, bytes.length])) } }));
    for (const [name, [exe, args, input], extraEnv] of cases) {
      const iterations = smoke ? 1 : 3;
      const node = [], rust = [];
      let hash;
      for (let index = 0; index < iterations; index++) {
        const [nodeExe, nodeArgs] = asNode(name, zipSize);
        const left = sample(name + " Node", nodeExe, nodeArgs, { env });
        const right = sample(name + " Rust", exe, args, { input, env: { ...env, ...extraEnv } });
        let comparable = right.stdout;
        if (name === "ipc") {
          const { invoke, events } = JSON.parse(right.stdout);
          comparable = json({ invoke, events });
        }
        if (name === "mbox-archive") {
          const result = JSON.parse(right.stdout);
          assert.equal(result.error, null, "Rust archive fixture did not parse");
          comparable = json(result.entries.map(entry => {
            assert.ok(entry.raw && !entry.failure, "Rust archive entry did not parse");
            return [entry.start, entry.end, digest(Buffer.from(entry.raw))];
          }));
        }
        hash ??= digest(left.stdout);
        assert.equal(digest(left.stdout), hash, `${name} Node output drift`);
        assert.equal(digest(comparable), hash, `${name} Rust output differs`);
        node.push([left.elapsedMs, left.rssBytes]);
        rust.push([right.elapsedMs, right.rssBytes]);
      }
      console.log(JSON.stringify({ name, sha256: hash, node, rust }));
    }
    if (!smoke) console.log(JSON.stringify({ desktop: desktop(dir, env) }));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
  }
}

async function main() {
  const [option, ...args] = process.argv.slice(2);
  if (option === "--worker") {
    process.stdout.write(await nodeWork(...args));
  } else {
    assert.ok(!args.length && (option === undefined || option === "--smoke"), "Usage: node scripts/bench-rust-baseline.cjs [--smoke]");
    bench(option === "--smoke");
  }
}

main().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});

const assert = require("node:assert/strict");
const { once } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawn, spawnSync } = require("node:child_process");
const Database = require("./fixtures/rust-parity/sqlite-db");
const { Persistence } = require("./fixtures/rust-parity/morrowj1");

const crate = path.resolve(__dirname, "../rust/mail-storage");
const rows = 10_000;
const sql = "INSERT INTO fixture VALUES (?, ?, ?, ?, ?, ?)";
const generation = "synthetic-morrow-journal-fixture";

function child(command, args) {
  const result = spawnSync(command, args, { encoding: "utf8", timeout: 120_000 });
  assert.equal(result.error, undefined);
  return result;
}

function rustBinary() {
  // Cargo reports the actual executable even when CARGO_TARGET_DIR is set.
  const build = child("cargo", [
    "build", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
    "--example", "parity", "--message-format=json",
  ]);
  assert.equal(build.status, 0, build.stderr);
  const binary = build.stdout.trim().split("\n").map((line) => JSON.parse(line))
    .find((event) => event.reason === "compiler-artifact" && event.target.name === "parity" && event.executable);
  assert.ok(binary, "Cargo did not report the parity executable");
  return binary.executable;
}

function binding(id, text = "�") {
  return [id, `主旨 ${id} 📬 \\uD800 ${text}`, Buffer.from([0, id % 256, 255]), Buffer.alloc(0), id + 0.125, null];
}

function checkpoint(root, label) {
  const profile = path.join(root, label);
  fs.mkdirSync(profile);
  const file = path.join(profile, "mail.sqlite");
  const database = new Database(file);
  try {
    database.exec(`
      CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY CHECK (id = 1), generation TEXT NOT NULL, sequence INTEGER NOT NULL);
      CREATE TABLE fixture (id INTEGER PRIMARY KEY, subject TEXT, payload BLOB, empty BLOB, rating, optional TEXT);
    `);
    database.prepare("INSERT INTO morrow_storage VALUES (1, ?, 0)").run(generation);
  } finally {
    database.close();
  }
  return file;
}

async function useJs(file, run) {
  const store = new Persistence(file, { startup: true });
  let database;
  try {
    database = await store.open();
    return run(store, database);
  } finally {
    database?.close();
    await store.close();
  }
}

async function writeJs(file, from, to) {
  await useJs(file, (store, database) => {
    const statement = database.prepare(sql);
    for (let start = from; start <= to; start += 100) {
      // Include an unpaired JS code unit, as can occur in strings from older clients.
      const bindings = Array.from({ length: 100 }, (_, offset) => binding(start + offset, "\uD800"));
      database.run("BEGIN");
      for (const params of bindings) statement.run(params);
      database.run("UPDATE morrow_storage SET sequence = ? WHERE id = 1", [store.sequence + 1]);
      store.append([{ sql, bindings }]);
      database.run("COMMIT");
      store.committed();
    }
  });
}

async function writerLock(binary, file) {
  const worker = spawn(binary, ["hold", file], { stdio: ["pipe", "pipe", "inherit"] });
  const exited = once(worker, "exit");
  try {
    const ready = await Promise.race([
      once(worker.stdout, "data", { signal: AbortSignal.timeout(15_000) }).then(([chunk]) => chunk.toString().trim()),
      exited.then(([code]) => { throw new Error(`lock fixture exited before acquiring its lock (${code})`); }),
    ]);
    assert.equal(ready, "locked");
    const busy = child(binary, ["hold", file]);
    assert.notEqual(busy.status, 0);
    assert.match(busy.stderr, /WouldBlock|lock/i);
  } finally {
    worker.stdin.end("x");
    const [code] = await exited;
    assert.equal(code, 0);
  }
}

async function main() {
  const start = performance.now();
  const binary = rustBinary();
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-storage-"));
  try {
    const js = checkpoint(root, "js");
    const fromJs = `${js}.journal`;
    const sealed = `${fromJs}.pending`;
    const checkpointBytes = fs.readFileSync(js);
    await writeJs(js, 1, rows / 2);
    fs.renameSync(fromJs, sealed);
    await writeJs(js, rows / 2 + 1, rows);
    const intact = fs.readFileSync(fromJs);
    fs.appendFileSync(fromJs, intact.subarray(0, 83));
    const recovered = child(binary, ["verify", js]);
    assert.equal(recovered.status, 0, recovered.stderr);
    assert.deepEqual(fs.readFileSync(fromJs), intact);
    assert.deepEqual(fs.readFileSync(js), checkpointBytes);

    const pending = fs.readFileSync(sealed);
    fs.truncateSync(sealed, pending.length - 1);
    const refused = child(binary, ["verify", js]);
    assert.notEqual(refused.status, 0);
    assert.match(refused.stderr, /incomplete sealed mail journal/);
    assert.deepEqual(fs.readFileSync(sealed), pending.subarray(0, -1));
    assert.deepEqual(fs.readFileSync(fromJs), intact);

    const rust = checkpoint(root, "rust");
    const rustCheckpoint = fs.readFileSync(rust);
    await writerLock(binary, rust);
    const wrote = child(binary, ["write", rust]);
    assert.equal(wrote.status, 0, wrote.stderr);
    assert.ok(fs.existsSync(path.join(path.dirname(rust), ".morrow-storage-live", "mail.sqlite")));
    await useJs(rust, (store, database) => {
      assert.equal(store.sequence, 100);
      const actual = database.raw.prepare("SELECT * FROM fixture ORDER BY id").raw().all();
      assert.equal(actual.length, rows);
      for (const [index, row] of actual.entries()) assert.deepEqual(row, binding(index + 1));
      assert.deepEqual(database.raw.prepare("SELECT DISTINCT typeof(rating) AS type FROM fixture").all(), [{ type: "real" }]);
    });
    const restarted = child(binary, ["verify", rust]);
    assert.equal(restarted.status, 0, restarted.stderr);
    assert.ok(!fs.existsSync(path.join(path.dirname(rust), ".morrow-storage-live")));
    assert.deepEqual(fs.readFileSync(rust), rustCheckpoint);
    console.log(`rust-mail-storage-ok: ${rows} rows per direction, sealed/active recovery, process crash, writer lock (${Math.round(performance.now() - start)} ms)`);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});

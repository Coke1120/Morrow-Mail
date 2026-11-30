// The published checkpoint stays a normal SQLite file. Opening it used to read
// the whole file into sql.js (a WASM heap plus a JavaScript Uint8Array). At
// about 1.8 GiB that allocation throws RangeError before any window exists.
// better-sqlite3 reads pages from a working copy instead. Small commits still
// append the journal and do not rewrite the checkpoint.
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");
const { Worker, isMainThread, parentPort, workerData } = require("node:worker_threads");
const Database = require("better-sqlite3");
const perf = require("../performance-diagnostics");
const { performance } = require("node:perf_hooks");
const { checkpointDelay, checkpointHeadroom, checkpointRetry } = require("./checkpoint-policy");

const MAGIC = Buffer.from("MORROWJ1");
const HEADER_SIZE = 80;
const CHECKPOINT_TIMEOUT_MS = 60000;
const REPLAY_STATEMENT_LIMIT = 64;

// shortcut: checkpoint wait is 60s plus 30s per 256 MiB, raise it when a healthy copy of a large mailbox is still killed
function checkpointTimeout(file) {
  let size = 0;
  try { size = fs.statSync(file).size; } catch { size = 0; }
  return CHECKPOINT_TIMEOUT_MS + Math.ceil(size / (256 * 1024 * 1024)) * 30000;
}

function syncDirectory(file) {
  // Node cannot open directory handles for FlushFileBuffers on Windows. File
  // fsync + same-directory rename is still used there (as with the old store).
  if (process.platform === "win32") return;
  const fd = fs.openSync(path.dirname(file), "r");
  try { fs.fsyncSync(fd); } finally { fs.closeSync(fd); }
}

function writeAll(fd, data, position = null) {
  let offset = 0;
  let at = position;
  while (offset < data.length) {
    const written = at == null
      ? fs.writeSync(fd, data, offset, data.length - offset)
      : fs.writeSync(fd, data, offset, data.length - offset, at);
    if (!written) throw new Error("Mail journal write made no progress.");
    offset += written;
    if (at != null) at += written;
  }
}

function bindValue(value) {
  if (value instanceof Uint8Array && !Buffer.isBuffer(value)) return Buffer.from(value);
  return value;
}

function jsValue(value) {
  if (Buffer.isBuffer(value)) return new Uint8Array(value);
  return value;
}

function removeWorkingCopy(file) {
  const live = `${file}.live`;
  for (const suffix of ["", "-journal", "-wal", "-shm"]) {
    try { fs.rmSync(live + suffix, { force: true }); } catch { /* still open or absent */ }
  }
}

function dropSidecars(file) {
  for (const suffix of ["-journal", "-wal", "-shm"]) {
    try { fs.rmSync(file + suffix, { force: true }); } catch { /* absent */ }
  }
}

function removeCheckpointCopy(file) {
  const tmp = `${file}.tmp`;
  try { fs.rmSync(tmp, { force: true }); } catch {}
  dropSidecars(tmp);
}

function fileBytes(file) {
  try { return fs.statSync(file).size; } catch { return 0; }
}

function availableBytes(file) {
  try {
    const space = fs.statfsSync(path.dirname(file));
    return space.bavail * space.bsize;
  } catch { return null; }
}

function adapt(raw, file) {
  const database = {
    raw,
    file,
    closed: false,
    lastChanges: 0,
    exec(sql) {
      const stmt = raw.prepare(sql);
      if (!stmt.reader) {
        database.lastChanges = stmt.run().changes || 0;
        return [];
      }
      const columns = stmt.columns().map((column) => column.name);
      const values = stmt.all().map((row) => columns.map((name) => jsValue(row[name])));
      return values.length ? [{ columns, values }] : [];
    },
    run(sql, params) {
      const stmt = raw.prepare(sql);
      const info = params && params.length ? stmt.run(params.map(bindValue)) : stmt.run();
      database.lastChanges = info.changes || 0;
      return database;
    },
    prepare(sql) {
      const stmt = raw.prepare(sql);
      let params = [];
      let rows = null;
      let index = 0;
      return {
        bind(next) { params = next || []; rows = null; index = 0; },
        step() {
          if (!rows) rows = stmt.all(params.map(bindValue)).map((row) => {
            const out = {};
            for (const key of Object.keys(row)) out[key] = jsValue(row[key]);
            return out;
          });
          if (index >= rows.length) return false;
          this.current = rows[index];
          index += 1;
          return true;
        },
        getAsObject() { return this.current; },
        run(next) {
          const bound = next && next.length ? next.map(bindValue) : [];
          database.lastChanges = (bound.length ? stmt.run(bound) : stmt.run()).changes || 0;
        },
        free() { rows = null; },
      };
    },
    getRowsModified() { return database.lastChanges; },
    close() {
      if (database.closed) return;
      database.closed = true;
      raw.close();
    },
  };
  return database;
}

function openAdapted(file) {
  const raw = new Database(file);
  raw.pragma("journal_mode = DELETE");
  try { fs.chmodSync(file, 0o600); } catch { /* Windows may ignore mode */ }
  return adapt(raw, file);
}

function publishCopy(database, file) {
  const tmp = `${file}.tmp`;
  const probe = fs.openSync(tmp, "w", 0o600);
  fs.closeSync(probe);
  fs.unlinkSync(tmp);
  dropSidecars(tmp);
  database.raw.exec(`VACUUM INTO '${tmp.replace(/'/g, "''")}'`);
  const fd = fs.openSync(tmp, "r+");
  try {
    try { fs.fchmodSync(fd, 0o600); } catch { /* Windows may ignore mode */ }
    fs.fsyncSync(fd);
  } finally { fs.closeSync(fd); }
  fs.renameSync(tmp, file);
  syncDirectory(file);
  try { fs.chmodSync(file, 0o600); } catch { /* Windows may ignore mode */ }
  return fs.statSync(file).size;
}

function snapshot(database, file) {
  const tmp = `${file}.tmp`;
  if (database.file !== tmp) return publishCopy(database, file);
  database.close();
  const fd = fs.openSync(tmp, "r+");
  try {
    try { fs.fchmodSync(fd, 0o600); } catch { /* Windows may ignore mode */ }
    fs.fsyncSync(fd);
  } finally { fs.closeSync(fd); }
  fs.renameSync(tmp, file);
  syncDirectory(file);
  try { fs.chmodSync(file, 0o600); } catch { /* Windows may ignore mode */ }
  return fs.statSync(file).size;
}

// Working copy only. Recovery is still the checkpoint plus the journals.
async function loadDatabase(file) {
  removeWorkingCopy(file);
  const live = `${file}.live`;
  try {
    if (fs.existsSync(file) && fs.statSync(file).size > 0) await fs.promises.copyFile(file, live);
    return openAdapted(live);
  } catch (error) {
    removeWorkingCopy(file);
    throw error;
  }
}

// Independent copy so a checkpoint cannot mutate the published file or the open mailbox.
function loadCheckpointCopy(file) {
  const tmp = `${file}.tmp`;
  const probe = fs.openSync(tmp, "w", 0o600);
  fs.closeSync(probe);
  fs.unlinkSync(tmp);
  dropSidecars(tmp);
  if (fs.existsSync(file) && fs.statSync(file).size > 0) fs.copyFileSync(file, tmp);
  return openAdapted(tmp);
}

function state(database) {
  const table = database.exec("SELECT name FROM sqlite_master WHERE name = 'morrow_storage'");
  if (!table.length) return null;
  const result = database.exec("SELECT generation, sequence FROM morrow_storage WHERE id = 1");
  if (!result.length) throw new Error("Mail storage checkpoint state is missing.");
  const [generation, sequence] = result[0].values[0];
  return { generation, sequence };
}

function encode(generation, sequence, commands) {
  const blobs = [];
  const json = Buffer.from(JSON.stringify({ generation, sequence, commands: commands.map(({ sql, bindings }) => ({
    sql,
    bindings: bindings.map((params) => params.map((value) => {
      if (!(value instanceof Uint8Array)) return value;
      const blob = Buffer.from(value.buffer, value.byteOffset, value.byteLength);
      blobs.push(blob);
      return { bytes: blob.length };
    })),
  })) }));
  const length = json.length + blobs.reduce((sum, blob) => sum + blob.length, 0);
  const header = Buffer.alloc(HEADER_SIZE);
  MAGIC.copy(header);
  header.writeUInt32BE(length, 8);
  header.writeUInt32BE(json.length, 12);
  const hash = crypto.createHash("sha256").update(json);
  for (const blob of blobs) hash.update(blob);
  hash.digest().copy(header, 48);
  crypto.createHash("sha256").update(header.subarray(0, 16)).update(header.subarray(48)).digest().copy(header, 16);
  return [header, json, ...blobs];
}

function readAll(fd, length, position) {
  const data = Buffer.alloc(length);
  let read = 0;
  while (read < length) {
    const n = fs.readSync(fd, data, read, length - read, position + read);
    if (!n) throw new Error("Mail journal ended unexpectedly.");
    read += n;
  }
  return data;
}

// A short final frame is an interrupted append. A complete but invalid frame,
// wrong database generation, or sequence gap is corruption: fail closed.
function replay(database, file, options = {}) {
  return perf.sync("storage.replay", () => replayJournal(database, file, options));
}

function replayJournal(database, file, { repairTail = false, onProgress } = {}) {
  if (!fs.existsSync(file)) return;
  const current = state(database);
  if (!current) throw new Error("Mail journal has no matching SQLite checkpoint.");
  // Interleaved writes often repeat the same SQL thousands of times. Cache
  // only DML for this replay so other SQL is still prepared each time.
  const statements = new Map();
  const fd = fs.openSync(file, repairTail ? "r+" : "r");
  try {
    const size = fs.fstatSync(fd).size;
    let offset = 0;
    let previous = null;
    while (offset < size) {
      if (size - offset < HEADER_SIZE) break;
      const header = readAll(fd, HEADER_SIZE, offset);
      if (!header.subarray(0, 8).equals(MAGIC)) throw new Error("Invalid mail journal header.");
      const headerHash = crypto.createHash("sha256").update(header.subarray(0, 16)).update(header.subarray(48)).digest();
      if (!headerHash.equals(header.subarray(16, 48))) throw new Error("Mail journal header checksum mismatch.");
      const length = header.readUInt32BE(8);
      const jsonLength = header.readUInt32BE(12);
      if (!jsonLength || jsonLength > length) throw new Error("Invalid mail journal length.");
      if (length > size - offset - HEADER_SIZE) break;
      const payload = readAll(fd, length, offset + HEADER_SIZE);
      const hash = crypto.createHash("sha256").update(payload).digest();
      if (!hash.equals(header.subarray(48))) throw new Error("Mail journal checksum mismatch.");
      const record = JSON.parse(payload.subarray(0, jsonLength).toString());
      if (record.generation !== current.generation || !Number.isSafeInteger(record.sequence)
          || record.sequence < 1 || (previous != null && record.sequence !== previous + 1)) {
        throw new Error("Mail journal generation or sequence mismatch.");
      }
      previous = record.sequence;
      if (record.sequence > current.sequence) {
        if (record.sequence !== current.sequence + 1) throw new Error("Mail journal has a transaction gap.");
        let blobOffset = jsonLength;
        database.run("BEGIN");
        try {
          for (const { sql, bindings } of record.commands) {
            let stmt = statements.get(sql);
            if (!stmt) {
              stmt = database.prepare(sql);
              if (/^\s*(?:INSERT|UPDATE|DELETE|REPLACE)\b/i.test(sql)) {
                if (statements.size === REPLAY_STATEMENT_LIMIT) statements.delete(statements.keys().next().value);
                statements.set(sql, stmt);
              }
            }
            try {
              for (const params of bindings) stmt.run(params.map((value) => {
                if (value === null || typeof value !== "object") return value;
                if (!Number.isSafeInteger(value.bytes) || value.bytes < 0 || blobOffset + value.bytes > payload.length) {
                  throw new Error("Invalid mail journal blob.");
                }
                const blob = payload.subarray(blobOffset, blobOffset + value.bytes);
                blobOffset += value.bytes;
                return blob;
              }));
            } finally { stmt.free(); }
          }
          if (blobOffset !== payload.length) throw new Error("Unexpected mail journal data.");
          database.run("UPDATE morrow_storage SET sequence = ? WHERE id = 1", [record.sequence]);
          database.run("COMMIT");
          current.sequence = record.sequence;
        } catch (error) {
          database.run("ROLLBACK");
          throw error;
        }
      }
      offset += HEADER_SIZE + length;
      onProgress?.(offset);
    }
    if (offset !== size) {
      if (!repairTail) throw new Error("Incomplete sealed mail journal.");
      fs.ftruncateSync(fd, offset);
      fs.fsyncSync(fd);
    }
  } finally { fs.closeSync(fd); }
}

class Persistence {
  constructor(file, { startup = false, onProgress } = {}) {
    this.file = file;
    this.journal = `${file}.journal`;
    this.pending = `${file}.journal.pending`;
    this.fd = null;
    this.bytes = 0;
    this.transactions = 0;
    this.timer = null;
    this.running = null;
    this.worker = null;
    this.job = null;
    this.closed = false;
    this.initialized = false;
    this.startup = startup;
    this.onProgress = onProgress;
    this.databaseBytes = fileBytes(file);
    this.pendingBytes = fileBytes(this.pending);
    this.dirtySince = null;
    this.pendingDirtySince = null;
    this.lastCheckpointAt = -Infinity;
    this.checkpointMs = 0;
    this.failures = 0;
    this.retryAt = 0;
    this.timerAt = 0;
  }

  progress(value) {
    try { this.onProgress?.(value); } catch {}
  }

  finishStartup() {
    this.startup = false;
    this.schedule();
  }

  async open() {
    fs.mkdirSync(path.dirname(this.file), { recursive: true });
    this.progress({ phase: "copy", sourceBytes: this.databaseBytes });
    let database = await perf.measure("startup.copy", () => {
      removeCheckpointCopy(this.file);
      return loadDatabase(this.file);
    });
    try {
      const saved = state(database);
      if (saved) {
        database.close();
        database = null;
        this.progress({ phase: "journal", completedBytes: 0, totalBytes: this.pendingBytes + fileBytes(this.journal) });
        await perf.measure("startup.journal", () => this.startupWork("replay"));
        if (this.closed) throw new Error("Mail storage opening cancelled.");
        database = openAdapted(`${this.file}.live`);
        Object.assign(this, state(database));
        this.transactions = this.sequence - saved.sequence;
        this.initialized = true;
        this.openJournal();
        this.schedule();
      } else if (fs.existsSync(this.journal) || fs.existsSync(this.pending)) {
        throw new Error("Mail journal has no matching SQLite checkpoint.");
      }
      return database;
    } catch (error) {
      if (database) database.close();
      throw error;
    }
  }

  async initialize(database) {
    this.generation = crypto.randomUUID();
    this.sequence = 0;
    database.run("CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY CHECK (id = 1), generation TEXT NOT NULL, sequence INTEGER NOT NULL)");
    database.run("INSERT INTO morrow_storage VALUES (1, ?, 0)", [this.generation]);
    await this.startupWork("initialize");
    if (this.closed) throw new Error("Mail storage opening cancelled.");
    this.initialized = true;
    this.openJournal();
  }

  startupWork(kind) {
    const worker = new Worker(__filename, { workerData: { morrowStartupWorker: kind, file: this.file } });
    const pending = new Promise((resolve, reject) => {
      let failure = null, settled = false;
      const timer = setTimeout(() => {
        failure = new Error("Mail storage opening timed out; durable data retained.");
        worker.terminate();
      }, checkpointTimeout(this.file));
      const finish = (error, report) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        worker.unref();
        if (failure || error) reject(failure || error); else resolve(report);
      };
      worker.on("message", message => {
        if (message.progress) { this.progress(message.progress); return; }
        if (message.report) {
          perf.record("storage.replay", message.report.replayMs);
          perf.record("storage.checkpoint.publish", message.report.publishMs);
        }
        finish(message.error ? Object.assign(new Error(message.error.message), { code: message.error.code }) : null, message.report);
      });
      worker.once("error", error => finish(error));
      worker.once("exit", code => finish(new Error(`Mail storage worker stopped (${code}).`)));
    });
    this.running = pending.finally(() => { this.running = null; });
    return this.running;
  }

  openJournal() {
    if (this.fd != null) return;
    // Use r+ so rewind/ftruncate works on Windows. Append-only (a+) handles do not
    // reliably support SetEndOfFile there, which made partial journal writes mark
    // storage uncertain and close the live DB during check-mail-persistence.
    if (!fs.existsSync(this.journal)) fs.writeFileSync(this.journal, Buffer.alloc(0), { mode: 0o600 });
    this.fd = fs.openSync(this.journal, "r+", 0o600);
    try {
      try { fs.fchmodSync(this.fd, 0o600); } catch { /* Windows may ignore mode */ }
      this.bytes = fs.fstatSync(this.fd).size;
      fs.fsyncSync(this.fd);
      syncDirectory(this.journal);
    } catch (error) {
      fs.closeSync(this.fd);
      this.fd = null;
      throw error;
    }
  }

  append(commands) {
    return perf.sync("storage.journal", () => this.appendJournal(commands));
  }

  appendJournal(commands) {
    this.openJournal();
    const offset = this.bytes;
    const parts = encode(this.generation, this.sequence + 1, commands);
    try {
      let at = offset;
      for (const part of parts) {
        writeAll(this.fd, part, at);
        at += part.length;
      }
      fs.fsyncSync(this.fd);
      this.bytes = at;
    } catch (error) {
      // Never append behind a partial/uncertain write, even after ENOSPC.
      try { this.rewind(offset); } catch { error.storageUncertain = true; }
      throw error;
    }
    return offset;
  }

  rewind(offset) {
    fs.ftruncateSync(this.fd, offset);
    fs.fsyncSync(this.fd);
    this.bytes = offset;
  }

  committed() {
    this.sequence += 1;
    this.transactions += 1;
    if (this.dirtySince == null) this.dirtySince = performance.now();
    this.schedule();
  }

  schedule(delay = 1000) {
    if (this.closed || this.running) return;
    const now = performance.now();
    const pending = fs.existsSync(this.pending);
    if (this.dirtySince == null && this.bytes) this.dirtySince = now;
    if (this.pendingDirtySince == null && pending) this.pendingDirtySince = now;
    const oldest = Math.min(this.dirtySince ?? Infinity, this.pendingDirtySince ?? Infinity);
    const wait = checkpointDelay({ databaseBytes: this.databaseBytes, journalBytes: this.bytes + this.pendingBytes,
      transactions: this.transactions, pending, startup: this.startup,
      ageMs: Number.isFinite(oldest) ? now - oldest : 0,
      sinceCheckpointMs: now - this.lastCheckpointAt, checkpointMs: this.checkpointMs });
    if (wait == null) return;
    const timerAt = now + Math.max(delay, wait, this.retryAt - now);
    if (this.timer && this.timerAt <= timerAt && this.timerAt >= this.retryAt) return;
    if (this.timer) clearTimeout(this.timer);
    this.timerAt = timerAt;
    this.timer = setTimeout(() => {
      this.timer = null;
      this.checkpoint({ automatic: true }).catch((error) => {
        console.warn("[mail] Checkpoint deferred; durable journal retained:", error.code || error.name);
      });
    }, Math.max(0, timerAt - now));
    this.timer.unref();
  }

  async checkpoint(options = {}) {
    const target = this.sequence;
    let report;
    try {
      do { report = await this.checkpointOnce(options); }
      while (!options.automatic && !this.closed && report && report.sequence < target);
      return report;
    } catch (error) {
      this.failures++;
      const lowSpace = ["ENOSPC", "SQLITE_FULL", "mail_checkpoint_low_space"].includes(error.code);
      this.retryAt = performance.now() + checkpointRetry(this.failures, lowSpace);
      this.schedule(0);
      throw error;
    }
  }

  checkpointOnce({ automatic = false } = {}) {
    if (this.running) return this.running;
    if (this.closed) return;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    removeCheckpointCopy(this.file);
    this.databaseBytes = Math.max(fileBytes(this.file), fileBytes(`${this.file}.live`));
    if (automatic && !checkpointHeadroom(this.databaseBytes, availableBytes(this.file))) {
      throw Object.assign(new Error("Automatic mail checkpoint deferred for disk headroom; durable journal retained."), { code: "mail_checkpoint_low_space" });
    }
    this.openJournal();
    if (!fs.existsSync(this.pending)) {
      if (!this.bytes) return;
      fs.closeSync(this.fd);
      this.fd = null;
      fs.renameSync(this.journal, this.pending);
      this.pendingBytes = this.bytes;
      this.pendingDirtySince = this.dirtySince;
      this.dirtySince = null;
      this.bytes = 0;
      this.transactions = 0;
      syncDirectory(this.pending);
      this.openJournal();
    }
    let succeeded = false;
    const began = performance.now();
    this.running = this.dispatchCheckpoint().then((report) => {
      if (!report || !Number.isSafeInteger(report.sequence)) throw new Error("Invalid mail checkpoint result.");
      fs.unlinkSync(this.pending);
      syncDirectory(this.pending);
      this.pendingBytes = 0;
      this.pendingDirtySince = null;
      this.databaseBytes = Number.isSafeInteger(report.bytes) && report.bytes >= 0 ? report.bytes : fileBytes(this.file);
      this.failures = 0;
      this.retryAt = 0;
      succeeded = true;
      return report;
    }).finally(() => {
      this.running = null;
      this.checkpointMs = performance.now() - began;
      this.lastCheckpointAt = performance.now();
      perf.record("storage.checkpoint", this.checkpointMs);
      if (succeeded) this.schedule();
    });
    return this.running;
  }

  dispatchCheckpoint() {
    if (!this.worker) {
      const worker = new Worker(__filename, { workerData: { morrowCheckpointWorker: true } });
      this.worker = worker;
      const finish = (error, report) => {
        if (this.worker !== worker || !this.job) return;
        const job = this.job;
        this.job = null;
        clearTimeout(job.timeout);
        worker.unref();
        if (error) job.reject(error);
        else job.resolve(report);
      };
      worker.on("message", ({ error, report }) => {
        if (error) finish(Object.assign(new Error(error.message), { code: error.code }));
        else {
          perf.record("storage.checkpoint.copy", report?.copyMs);
          perf.record("storage.checkpoint.replay", report?.replayMs);
          perf.record("storage.checkpoint.publish", report?.publishMs);
          finish(null, report);
        }
      });
      worker.on("error", (error) => {
        if (this.worker === worker && this.job) this.job.failure = error;
        worker.unref();
      });
      worker.on("exit", () => {
        if (this.worker !== worker) return;
        removeCheckpointCopy(this.file);
        finish((this.job && this.job.failure) || new Error("Mail checkpoint worker stopped."));
        this.worker = null;
      });
    }
    const worker = this.worker;
    return new Promise((resolve, reject) => {
      this.job = { resolve, reject, timeout: setTimeout(() => {
        this.job.failure = new Error("Mail checkpoint timed out; durable journal retained.");
        worker.terminate();
      }, checkpointTimeout(this.file)) };
      worker.ref();
      try {
        worker.postMessage({ file: this.file, pending: this.pending });
      } catch (error) {
        clearTimeout(this.job.timeout);
        this.job = null;
        this.worker = null;
        worker.terminate();
        worker.unref();
        reject(error);
      }
    });
  }

  close() {
    this.closed = true;
    if (this.timer) clearTimeout(this.timer);
    if (this.fd != null) fs.closeSync(this.fd);
    this.fd = null;
    // Every acknowledged transaction is already fsynced. No exit-time export.
    // A subsequent open waits for disk work to finish, not worker teardown.
    // Electron can stall tearing down a worker even after its completion reply.
    const done = this.running ? this.running.catch(() => {}) : Promise.resolve();
    return done.finally(() => {
      if (this.worker) {
        this.worker.terminate();
        this.worker.unref();
        this.worker = null;
      }
      removeWorkingCopy(this.file);
    });
  }
}

if (!isMainThread && workerData?.morrowStartupWorker) {
  let database;
  try {
    const file = workerData.file;
    database = openAdapted(`${file}.live`);
    const began = performance.now();
    if (workerData.morrowStartupWorker === "replay") {
      const pendingBytes = fileBytes(`${file}.journal.pending`);
      const totalBytes = pendingBytes + fileBytes(`${file}.journal`);
      let lastProgress = -Infinity;
      const progress = (completedBytes, final = false) => {
        const now = performance.now();
        if (!final && now - lastProgress < 100) return;
        lastProgress = now;
        parentPort.postMessage({ progress: { phase: "journal", completedBytes, totalBytes } });
      };
      replay(database, `${file}.journal.pending`, { onProgress: offset => progress(offset) });
      replay(database, `${file}.journal`, { repairTail: true, onProgress: offset => progress(pendingBytes + offset) });
      progress(totalBytes, true);
    } else snapshot(database, file);
    database.close();
    database = null;
    parentPort.postMessage({ report: { complete: true,
      [workerData.morrowStartupWorker === "replay" ? "replayMs" : "publishMs"]: performance.now() - began } });
  } catch (error) {
    try { database?.close(); } catch {}
    if (workerData.morrowStartupWorker === "initialize") removeCheckpointCopy(workerData.file);
    parentPort.postMessage({ error: { message: error.message, code: error.code } });
  }
} else if (!isMainThread && workerData && workerData.morrowCheckpointWorker) {
  parentPort.on("message", ({ file, pending }) => {
    let database;
    try {
      let began = performance.now();
      database = loadCheckpointCopy(file);
      const copyMs = performance.now() - began;
      began = performance.now();
      replay(database, pending);
      const replayMs = performance.now() - began;
      const current = state(database);
      began = performance.now();
      const bytes = snapshot(database, file);
      const publishMs = performance.now() - began;
      if (database && !database.closed) database.close();
      database = null;
      // All disk and DB work is complete before acknowledging. Reuse this worker
      // for later checkpoints. The copy is paged from disk, not a WASM snapshot.
      parentPort.postMessage({ report: { bytes, sequence: current.sequence, copyMs, replayMs, publishMs } });
    } catch (error) {
      try { if (database && !database.closed) database.close(); } catch { /* report the original failure */ }
      removeCheckpointCopy(file);
      parentPort.postMessage({ error: { message: error.message, code: error.code } });
    }
  });
}

module.exports = { Persistence };

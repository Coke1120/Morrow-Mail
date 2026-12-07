"use strict";

const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const Database = require("better-sqlite3");

const MAGIC = Buffer.from("MORROWJ1");
const HEADER_SIZE = 80;

const bindValue = value => (value instanceof Uint8Array && !Buffer.isBuffer(value) ? Buffer.from(value) : value);
const jsValue = value => (Buffer.isBuffer(value) ? new Uint8Array(value) : value);

function removeWorkingCopy(file) {
  const live = `${file}.live`;
  for (const suffix of ["", "-journal", "-wal", "-shm"]) {
    try { fs.rmSync(live + suffix, { force: true }); } catch {}
  }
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
      const columns = stmt.columns().map(column => column.name);
      const values = stmt.all().map(row => columns.map(name => jsValue(row[name])));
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
          if (!rows) {
            rows = stmt.all(params.map(bindValue)).map(row => {
              const out = {};
              for (const key of Object.keys(row)) out[key] = jsValue(row[key]);
              return out;
            });
          }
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
  return adapt(raw, file);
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
  const json = Buffer.from(JSON.stringify({
    generation,
    sequence,
    commands: commands.map(({ sql, bindings }) => ({
      sql,
      bindings: bindings.map(params => params.map(value => {
        if (!(value instanceof Uint8Array)) return value;
        const blob = Buffer.from(value.buffer, value.byteOffset, value.byteLength);
        blobs.push(blob);
        return { bytes: blob.length };
      })),
    })),
  }));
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

function replayJournal(database, file, { repairTail = false } = {}) {
  if (!fs.existsSync(file)) return;
  const current = state(database);
  if (!current) throw new Error("Mail journal has no matching SQLite checkpoint.");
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
            const stmt = database.prepare(sql);
            try {
              for (const params of bindings) {
                stmt.run(params.map(value => {
                  if (value === null || typeof value !== "object") return value;
                  if (!Number.isSafeInteger(value.bytes) || value.bytes < 0 || blobOffset + value.bytes > payload.length) {
                    throw new Error("Invalid mail journal blob.");
                  }
                  const blob = payload.subarray(blobOffset, blobOffset + value.bytes);
                  blobOffset += value.bytes;
                  return blob;
                }));
              }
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
    }
    if (offset !== size) {
      if (!repairTail) throw new Error("Incomplete sealed mail journal.");
      fs.ftruncateSync(fd, offset);
      fs.fsyncSync(fd);
    }
  } finally { fs.closeSync(fd); }
}

class Persistence {
  constructor(file) {
    this.file = file;
    this.journal = `${file}.journal`;
    this.pending = `${file}.journal.pending`;
    this.fd = null;
    this.bytes = 0;
    this.transactions = 0;
    this.generation = null;
    this.sequence = 0;
    this.closed = false;
  }

  async initialize(database) {
    this.generation = crypto.randomUUID();
    this.sequence = 0;
    database.run("CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY CHECK (id = 1), generation TEXT NOT NULL, sequence INTEGER NOT NULL)");
    database.run("INSERT INTO morrow_storage VALUES (1, ?, 0)", [this.generation]);
    await this.checkpoint(database);
  }

  async checkpoint(database) {
    if (this.fd != null) {
      fs.closeSync(this.fd);
      this.fd = null;
    }
    const tmp = `${this.file}.tmp`;
    try { fs.rmSync(tmp, { force: true }); } catch {}
    if (database && !database.closed) {
      database.raw.exec(`VACUUM INTO '${tmp.replace(/'/g, "''")}'`);
    } else {
      const live = openAdapted(`${this.file}.live`);
      try { live.raw.exec(`VACUUM INTO '${tmp.replace(/'/g, "''")}'`); } finally { live.close(); }
    }
    fs.renameSync(tmp, this.file);
    try { fs.rmSync(this.pending, { force: true }); } catch {}
    try { fs.rmSync(this.journal, { force: true }); } catch {}
    this.bytes = 0;
    this.transactions = 0;
    this.openJournal();
  }

  async open() {
    fs.mkdirSync(path.dirname(this.file), { recursive: true });
    removeWorkingCopy(this.file);
    const live = `${this.file}.live`;
    if (fs.existsSync(this.file) && fs.statSync(this.file).size > 0) fs.copyFileSync(this.file, live);
    const database = openAdapted(live);
    try {
      const saved = state(database);
      if (saved) {
        replayJournal(database, this.pending);
        replayJournal(database, this.journal, { repairTail: true });
        Object.assign(this, state(database));
        this.transactions = this.sequence - saved.sequence;
        this.openJournal();
      } else if (fs.existsSync(this.journal) || fs.existsSync(this.pending)) {
        throw new Error("Mail journal has no matching SQLite checkpoint.");
      }
      return database;
    } catch (error) {
      database.close();
      throw error;
    }
  }

  openJournal() {
    if (this.fd != null) return;
    if (!fs.existsSync(this.journal)) fs.writeFileSync(this.journal, Buffer.alloc(0), { mode: 0o600 });
    this.fd = fs.openSync(this.journal, "r+", 0o600);
    this.bytes = fs.fstatSync(this.fd).size;
  }

  append(commands) {
    this.openJournal();
    const offset = this.bytes;
    const parts = encode(this.generation, this.sequence + 1, commands);
    let at = offset;
    for (const part of parts) {
      writeAll(this.fd, part, at);
      at += part.length;
    }
    fs.fsyncSync(this.fd);
    this.bytes = at;
    return offset;
  }

  committed() {
    this.sequence += 1;
  }

  async close() {
    this.closed = true;
    if (this.fd != null) fs.closeSync(this.fd);
    this.fd = null;
    removeWorkingCopy(this.file);
  }
}

module.exports = { Persistence, encode, replayJournal, state, openAdapted, removeWorkingCopy };

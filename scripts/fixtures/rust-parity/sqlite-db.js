"use strict";

const { spawnSync } = require("node:child_process");
const fs = require("node:fs");

let NodeDatabaseSync = null;
try {
  ({ DatabaseSync: NodeDatabaseSync } = require("node:sqlite"));
} catch {
  NodeDatabaseSync = null;
}

function normalizeParam(value) {
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "string") return Buffer.from(value, "utf8").toString("utf8");
  return value;
}

function flattenArgs(args) {
  if (args.length === 1 && Array.isArray(args[0])) return args[0].map(normalizeParam);
  return args.map(normalizeParam);
}

function createNodeDb(file, opts = {}) {
  if (opts.fileMustExist && file !== ":memory:" && !fs.existsSync(file)) {
    throw new Error(`SQLite database does not exist: ${file}`);
  }
  const raw = new NodeDatabaseSync(file, { readOnly: Boolean(opts.readonly) });
  return {
    exec(sql) {
      raw.exec(sql);
      return this;
    },
    pragma(expr, pragmaOpts = {}) {
      const stmt = raw.prepare(`PRAGMA ${expr}`);
      if (stmt.columns().length > 0) {
        const rows = stmt.all().map((row) => ({ ...row }));
        if (pragmaOpts.simple) {
          if (!rows.length) return undefined;
          const first = rows[0];
          const keys = Object.keys(first);
          return keys.length ? first[keys[0]] : undefined;
        }
        return rows;
      }
      stmt.run();
      return [];
    },
    function(name, fn) {
      raw.function(name, fn);
      return this;
    },
    transaction(fn) {
      return (...args) => {
        raw.exec("BEGIN");
        try {
          const result = fn(...args);
          raw.exec("COMMIT");
          return result;
        } catch (error) {
          try { raw.exec("ROLLBACK"); } catch {}
          throw error;
        }
      };
    },
    prepare(sql) {
      const stmt = raw.prepare(sql);
      let mode = "object";
      const cols = stmt.columns();
      const wrap = {
        reader: cols.length > 0,
        columns() {
          return cols.map((col) => ({ name: col.name }));
        },
        pluck() {
          mode = "pluck";
          return wrap;
        },
        raw() {
          mode = "raw";
          return wrap;
        },
        run(...args) {
          const info = stmt.run(...flattenArgs(args));
          return { changes: Number(info.changes || 0), lastInsertRowid: info.lastInsertRowid };
        },
        get(...args) {
          if (mode === "raw") stmt.setReturnArrays(true);
          else stmt.setReturnArrays(false);
          const row = stmt.get(...flattenArgs(args));
          if (row === undefined) return undefined;
          if (mode === "raw") return row.map((v) => (v instanceof Uint8Array ? Buffer.from(v) : v));
          if (mode === "pluck") {
            const k = cols[0]?.name;
            const val = k ? row[k] : undefined;
            return val instanceof Uint8Array ? Buffer.from(val) : val;
          }
          const out = {};
          for (const key of Object.keys(row)) {
            out[key] = row[key] instanceof Uint8Array ? Buffer.from(row[key]) : row[key];
          }
          return out;
        },
        all(...args) {
          if (mode === "raw") stmt.setReturnArrays(true);
          else stmt.setReturnArrays(false);
          const rows = stmt.all(...flattenArgs(args));
          if (mode === "raw") {
            return rows.map((row) => row.map((v) => (v instanceof Uint8Array ? Buffer.from(v) : v)));
          }
          if (mode === "pluck") {
            const k = cols[0]?.name;
            return rows.map((row) => {
              const val = k ? row[k] : undefined;
              return val instanceof Uint8Array ? Buffer.from(val) : val;
            });
          }
          return rows.map((row) => {
            const out = {};
            for (const key of Object.keys(row)) {
              out[key] = row[key] instanceof Uint8Array ? Buffer.from(row[key]) : row[key];
            }
            return out;
          });
        },
      };
      return wrap;
    },
    close() {
      raw.close();
    },
  };
}

const PY_BRIDGE = `
import base64, json, re, sqlite3, sys

def encode_val(v):
    if isinstance(v, (bytes, bytearray, memoryview)):
        return {"__b64__": base64.b64encode(bytes(v)).decode("ascii")}
    return v

def decode_val(v):
    if isinstance(v, dict) and "__b64__" in v and len(v) == 1:
        return base64.b64decode(v["__b64__"])
    return v

def bare_address(val):
    raw = (val or "").strip().lower()
    return raw if re.match(r"^[^\\s<>@]+@[^\\s<>@]+\\.[^\\s<>@]+$", raw) else ""

def morrow_to_me(to_json, account_email):
    owner = bare_address(account_email)
    if not owner:
        return 0
    try:
        recipients = json.loads(to_json or "")
    except Exception:
        return 0
    if not isinstance(recipients, list):
        return 0
    for rec in recipients:
        if isinstance(rec, dict):
            if bare_address(rec.get("address", "")) == owner:
                return 1
        elif isinstance(rec, str):
            direct = bare_address(rec)
            if direct and direct == owner:
                return 1
            m = re.search(r"<([^<>]+)>\\s*$", rec)
            if m and bare_address(m.group(1)) == owner:
                return 1
            if "<" not in rec and ">" not in rec:
                for part in rec.split(","):
                    if bare_address(part) == owner:
                        return 1
    return 0

def morrow_first_draft_to(raw_json):
    try:
        val = json.loads(raw_json or "")
    except Exception:
        return ""
    first = val[0] if isinstance(val, list) and val else (None if isinstance(val, list) else val)
    if isinstance(first, str):
        return first.strip()
    if not isinstance(first, dict):
        return ""
    addr = (first.get("address") if isinstance(first.get("address"), str) else (first.get("email") if isinstance(first.get("email"), str) else "")).strip()
    if not addr:
        return ""
    name = first.get("name", "").strip() if isinstance(first.get("name"), str) else ""
    if not name:
        return addr
    if any(c in name for c in '"<>,;'):
        escaped = name.replace("\\\\", "\\\\\\\\").replace('"', '\\\\"')
        return f'"{escaped}" <{addr}>'
    return f"{name} <{addr}>"

req = json.load(sys.stdin)
file_path = req["file"]
uri = file_path
kwargs = {"isolation_level": None}
if req.get("readonly") and file_path != ":memory:":
    kwargs["uri"] = True
    uri = "file:" + file_path.replace("?", "%3f").replace("#", "%23") + "?mode=ro"
conn = sqlite3.connect(uri, **kwargs)
if req.get("builtinFns"):
    conn.create_function("morrow_to_me", 2, morrow_to_me)
    conn.create_function("morrow_first_draft_to", 1, morrow_first_draft_to)

results = []
try:
    for op in req["ops"]:
        kind = op["kind"]
        if kind == "exec":
            sql_text = op["sql"].strip()
            upper = sql_text.rstrip(";").strip().upper()
            if upper in ("COMMIT", "END", "END TRANSACTION"):
                if conn.in_transaction:
                    conn.execute("COMMIT")
            elif upper == "ROLLBACK":
                if conn.in_transaction:
                    conn.execute("ROLLBACK")
            elif upper.startswith("BEGIN"):
                conn.execute(sql_text)
            elif conn.in_transaction:
                buf = ""
                for chunk in sql_text.split(";"):
                    buf = (buf + ";" + chunk) if buf else chunk
                    if sqlite3.complete_statement(buf + ";"):
                        s = buf.strip()
                        if s:
                            conn.execute(s)
                        buf = ""
                if buf.strip():
                    conn.execute(buf.strip())
            else:
                conn.executescript(sql_text)
            results.append({"ok": True})
        elif kind == "batch_run":
            sql = op["sql"]
            rows = [[decode_val(v) for v in r] for r in op["rows"]]
            cur = conn.executemany(sql, rows)
            results.append({"changes": cur.rowcount if cur.rowcount >= 0 else len(rows)})
        else:
            params = [decode_val(v) for v in op.get("params", [])]
            cur = conn.execute(op["sql"], params)
            cols = [d[0] for d in (cur.description or [])]
            if kind == "columns":
                results.append({"columns": cols})
            elif kind == "run":
                results.append({"changes": cur.rowcount if cur.rowcount >= 0 else 0, "lastInsertRowid": cur.lastrowid})
            elif kind == "all":
                fetched = cur.fetchall()
                results.append({"columns": cols, "rows": [[encode_val(v) for v in r] for r in fetched]})
finally:
    conn.close()
json.dump(results, sys.stdout)
`;

function encodeJsonValue(value) {
  if (value instanceof Uint8Array || Buffer.isBuffer(value)) {
    return { __b64__: Buffer.from(value).toString("base64") };
  }
  return normalizeParam(value);
}

function decodeJsonValue(value) {
  if (value && typeof value === "object" && !Array.isArray(value) && Object.hasOwn(value, "__b64__")) {
    return Buffer.from(value.__b64__, "base64");
  }
  return value;
}

let resolvedPython = null;
function resolvePython() {
  if (resolvedPython) return resolvedPython;
  const candidates = process.env.PYTHON
    ? [process.env.PYTHON]
    : (process.platform === "win32" ? ["python", "python3"] : ["python3", "python"]);
  for (const bin of candidates) {
    const probe = spawnSync(bin, ["-c", "import sqlite3"], {
      encoding: "utf8",
      env: { ...process.env, PYTHONUTF8: "1" },
      timeout: 5000,
    });
    if (!probe.error && probe.status === 0) {
      resolvedPython = bin;
      return bin;
    }
  }
  return candidates[0];
}

function runPythonOps(file, opts, ops, builtinFns) {
  const payload = JSON.stringify({
    file,
    readonly: Boolean(opts.readonly),
    builtinFns: Boolean(builtinFns),
    ops,
  });
  const py = resolvePython();
  const res = spawnSync(py, ["-c", PY_BRIDGE], {
    input: payload,
    encoding: "utf8",
    env: { ...process.env, PYTHONUTF8: "1" },
    maxBuffer: 64 * 1024 * 1024,
    timeout: 120_000,
  });
  if (res.error) throw res.error;
  if (res.status !== 0) throw new Error(res.stderr || `${py} sqlite3 failed (${res.status})`);
  return JSON.parse(res.stdout);
}

function createPythonDb(file, opts = {}) {
  if (opts.fileMustExist && file !== ":memory:" && !fs.existsSync(file)) {
    throw new Error(`SQLite database does not exist: ${file}`);
  }
  if (!opts.readonly && file !== ":memory:" && !fs.existsSync(file)) {
    runPythonOps(file, opts, [{ kind: "exec", sql: "PRAGMA user_version;" }], false);
  }
  const memoryOps = file === ":memory:" ? [] : null;
  let queuedTx = null;
  let hasBuiltinFns = false;

  function flushTx() {
    if (!queuedTx || !queuedTx.length) {
      queuedTx = null;
      return;
    }
    const lastUpper = queuedTx.at(-1).kind === "exec" ? queuedTx.at(-1).sql.trim().toUpperCase() : "";
    const autoCommit = lastUpper !== "COMMIT" && lastUpper !== "END" && lastUpper !== "END TRANSACTION";
    const list = autoCommit ? [...queuedTx, { kind: "exec", sql: "COMMIT" }] : queuedTx;
    const batch = [];
    let i = 0;
    while (i < list.length) {
      const op = list[i];
      if (op.kind === "run") {
        const rows = [op.params];
        let j = i + 1;
        while (j < list.length && list[j].kind === "run" && list[j].sql === op.sql) {
          rows.push(list[j].params);
          j += 1;
        }
        if (rows.length > 1) {
          batch.push({ kind: "batch_run", sql: op.sql, rows });
          i = j;
          continue;
        }
      }
      batch.push(op);
      i += 1;
    }
    queuedTx = autoCommit ? [{ kind: "exec", sql: "BEGIN" }] : null;
    runPythonOps(file, opts, batch, hasBuiltinFns);
  }

  function execNow(op) {
    if (memoryOps) {
      memoryOps.push(op);
      const all = runPythonOps(":memory:", opts, memoryOps, hasBuiltinFns);
      if (op.kind !== "exec" && op.kind !== "run") memoryOps.pop();
      return all.at(-1);
    }
    if (queuedTx) {
      if (op.kind === "exec") {
        const trimmed = op.sql.trim().toUpperCase();
        if (trimmed === "COMMIT" || trimmed === "END" || trimmed === "END TRANSACTION") {
          queuedTx.push(op);
          flushTx();
          return { ok: true };
        }
        if (trimmed === "ROLLBACK") {
          queuedTx = null;
          return { ok: true };
        }
      }
      if (op.kind === "run" || op.kind === "exec") {
        queuedTx.push(op);
        return { changes: 1, lastInsertRowid: 0 };
      }
      flushTx();
    } else if (op.kind === "exec") {
      const trimmed = op.sql.trim().toUpperCase();
      if (/^BEGIN\b/.test(trimmed)) {
        queuedTx = [op];
        return { ok: true };
      }
      if (trimmed === "COMMIT" || trimmed === "ROLLBACK" || trimmed === "END" || trimmed === "END TRANSACTION") {
        return { ok: true };
      }
    }
    return runPythonOps(file, opts, [op], hasBuiltinFns)[0];
  }

  return {
    exec(sql) {
      execNow({ kind: "exec", sql });
      return this;
    },
    pragma(expr, pragmaOpts = {}) {
      if (expr.includes("=")) {
        execNow({ kind: "exec", sql: `PRAGMA ${expr}` });
        return [];
      }
      const res = execNow({ kind: "all", sql: `PRAGMA ${expr}`, params: [] });
      if (!res.columns.length) return [];
      const rows = res.rows.map((row) => Object.fromEntries(res.columns.map((c, idx) => [c, decodeJsonValue(row[idx])])));
      if (pragmaOpts.simple) {
        if (!rows.length) return undefined;
        const first = rows[0];
        const keys = Object.keys(first);
        return keys.length ? first[keys[0]] : undefined;
      }
      return rows;
    },
    function(name) {
      if (name === "morrow_to_me" || name === "morrow_first_draft_to") {
        hasBuiltinFns = true;
        return this;
      }
      throw new Error(`Unsupported custom SQLite function in python3 fallback: ${name}`);
    },
    transaction(fn) {
      return (...args) => {
        this.exec("BEGIN");
        try {
          const result = fn(...args);
          this.exec("COMMIT");
          return result;
        } catch (error) {
          try { this.exec("ROLLBACK"); } catch {}
          throw error;
        }
      };
    },
    prepare(sql) {
      let mode = "object";
      let cachedCols = null;
      const getCols = () => {
        if (cachedCols === null) {
          cachedCols = execNow({ kind: "columns", sql, params: [] }).columns;
        }
        return cachedCols;
      };
      const isReader = /^\s*(?:SELECT|PRAGMA|WITH|EXPLAIN)\b/i.test(sql) || /\bRETURNING\b/i.test(sql);
      const wrap = {
        get reader() {
          return isReader || getCols().length > 0;
        },
        columns() {
          return getCols().map((name) => ({ name }));
        },
        pluck() {
          mode = "pluck";
          return wrap;
        },
        raw() {
          mode = "raw";
          return wrap;
        },
        run(...args) {
          const flat = flattenArgs(args);
          if (!flat.length && /^(?:BEGIN|COMMIT|ROLLBACK|END(?:\s+TRANSACTION)?)\s*;?$/i.test(sql.trim())) {
            return execNow({ kind: "exec", sql });
          }
          return execNow({ kind: "run", sql, params: flat.map(encodeJsonValue) });
        },
        all(...args) {
          const res = execNow({ kind: "all", sql, params: flattenArgs(args).map(encodeJsonValue) });
          const decoded = res.rows.map((row) => row.map(decodeJsonValue));
          if (mode === "raw") return decoded;
          if (mode === "pluck") return decoded.map((row) => row[0]);
          return decoded.map((row) => Object.fromEntries(res.columns.map((c, idx) => [c, row[idx]])));
        },
        get(...args) {
          return wrap.all(...args)[0];
        },
      };
      return wrap;
    },
    close() {
      flushTx();
    },
  };
}

class Database {
  constructor(file, opts = {}) {
    if (NodeDatabaseSync && process.env.MORROW_SQLITE_DRIVER !== "python") {
      return createNodeDb(file, opts);
    }
    return createPythonDb(file, opts);
  }
}

module.exports = Database;

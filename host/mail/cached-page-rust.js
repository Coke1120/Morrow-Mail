"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");

let busy = false;

function readCachedPage(file, sql, bindings, columns, limit) {
  const executable = process.env.MORROW_CACHED_MAIL_PAGE_RUST;
  if (!executable || !isAbsolute(executable) || busy ||
      !bindings.every(value => typeof value === "string" || Number.isSafeInteger(value))) return null;
  const input = JSON.stringify({ sql, bindings });
  if (Buffer.byteLength(input) >= 16 * 1024) return null;

  busy = true;
  return new Promise(resolve => {
    const child = execFile(executable, [file], {
      env: {}, timeout: 2000, killSignal: "SIGKILL", maxBuffer: 4 * 1024 * 1024, windowsHide: true,
    }, (error, output) => {
      busy = false;
      if (!error) {
        try {
          const page = JSON.parse(output);
          if (Array.isArray(page) && page.length <= limit && page.every(row =>
            Array.isArray(row) && row.length === columns.length && typeof row[0] === "string" &&
            row.every(value => value === null || typeof value === "string" || Number.isFinite(value)))) {
            return resolve(page.map(row => Object.fromEntries(columns.map((name, index) => [name, row[index]]))));
          }
        } catch { /* use the existing SQLite connection */ }
      }
      resolve(null);
    });
    child.stdin.on("error", () => {}); // Process failure is handled by execFile.
    child.stdin.end(input);
  });
}

module.exports = { readCachedPage };

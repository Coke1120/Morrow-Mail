"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");

const MAX_BYTES = 256 * 1024;
const MAX_ROWS = 500;
let busy = false;

function readDate(point) {
  const raw = point?.dateTime ?? "";
  const zone = point?.timeZone ?? "";
  if (typeof raw !== "string" || raw.length > 128 || typeof zone !== "string" || zone.length > 128) return;
  const value = raw.trim();
  if (/[^\x00-\x7f]/.test(value)) return;
  return [value, zone.toUpperCase() === "UTC"];
}

function projectDates(items) {
  const executable = process.env.MORROW_RUST_CALENDAR_DATES;
  if (!executable || !isAbsolute(executable) || executable.includes("\0") || busy ||
      !items.length || items.length > MAX_ROWS) return;

  const rows = [];
  for (const item of items) {
    const start = readDate(item?.start);
    const end = readDate(item?.end);
    // shortcut: ASCII date values preserve byte/UTF-16 slice parity. Keep other values in JS unless the protocol supports UTF-16.
    if (!start || !end) return;
    rows.push([start, end, item?.isAllDay === true]);
  }
  const input = JSON.stringify(rows);
  if (Buffer.byteLength(input) > MAX_BYTES) return;

  busy = true;
  return new Promise(resolve => {
    try {
      const child = execFile(executable, [], {
        env: {}, timeout: 300, killSignal: "SIGKILL", maxBuffer: MAX_BYTES, windowsHide: true,
      }, (error, stdout) => {
        busy = false;
        if (!error) {
          try {
            const [protocol, dates] = JSON.parse(stdout);
            if (protocol === "calendar-dates-v1" && Array.isArray(dates) && dates.length === rows.length &&
                dates.every(pair => Array.isArray(pair) && pair.length === 2 &&
                  pair.every(value => typeof value === "string" && value.length <= 129))) {
              return resolve(dates);
            }
          } catch { /* use JavaScript for an incompatible reply */ }
        }
        resolve(undefined);
      });
      child.stdin.on("error", () => {});
      child.stdin.end(input);
    } catch {
      busy = false;
      resolve(undefined);
    }
  });
}

module.exports = { projectDates };

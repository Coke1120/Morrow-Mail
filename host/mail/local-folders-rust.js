"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");

let busy = false;

function readLocalFolderRows(file) {
  const executable = process.env.MORROW_LOCAL_FOLDER_LIST_RUST;
  if (!executable || !isAbsolute(executable) || busy) return null;

  busy = true;
  return new Promise(resolve => {
    execFile(executable, [file], {
      env: {}, timeout: 2000, killSignal: "SIGKILL", maxBuffer: 4 * 1024 * 1024, windowsHide: true,
    }, (error, output) => {
      busy = false;
      if (!error) {
        try {
          const rows = JSON.parse(output);
          if (Array.isArray(rows) && rows.every(row => typeof row?.id === "string" &&
              typeof row.name === "string" && (row.parent_id === null || typeof row.parent_id === "string") &&
              Number.isSafeInteger(row.system) && Number.isSafeInteger(row.total) && Number.isSafeInteger(row.unread))) {
            return resolve(rows);
          }
        } catch { /* use the existing SQLite connection */ }
      }
      resolve(null);
    });
  });
}

module.exports = { readLocalFolderRows };

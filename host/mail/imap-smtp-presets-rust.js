"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");
const { isDeepStrictEqual, promisify } = require("node:util");

const run = promisify(execFile);

function listWithRust(reply) {
  const executable = process.env.MORROW_RUST_IMAP_SMTP_PRESETS;
  if (!executable || !isAbsolute(executable) || executable.includes("\0")) return reply;

  return run(executable, [], {
    env: {}, timeout: 250, killSignal: "SIGKILL", maxBuffer: 16 * 1024, windowsHide: true,
  }).then(({ stdout }) => {
    const cards = JSON.parse(stdout);
    return isDeepStrictEqual(cards, reply.data) ? { ...reply, data: cards } : reply;
  }).catch(() => reply);
}

module.exports = { listWithRust };

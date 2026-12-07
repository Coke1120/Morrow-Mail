"use strict";

const { execFile } = require("node:child_process");
const { statSync } = require("node:fs");
const { isAbsolute, join } = require("node:path");
const { pipeline } = require("node:stream/promises");

const MAX_BYTES = 256 * 1024;
const MARKER = Buffer.from("EMD1");

function attachedMessageDateExecutable() {
  const configured = process.env.MORROW_RUST_ATTACHED_MESSAGE_DATE;
  if (configured !== undefined) return isAbsolute(configured) ? configured : undefined;
  if (!process.versions.electron || !isAbsolute(process.resourcesPath || "") || !require("electron").app.isPackaged) return;

  const name = process.platform === "win32" ? "morrow-attached-message-date.exe" : "morrow-attached-message-date";
  const bundled = join(process.resourcesPath, "morrow-rust", name);
  try {
    if (statSync(bundled, { throwIfNoEntry: false })?.isFile()) return bundled;
  } catch {
    // An inaccessible bundled helper leaves the JavaScript fallback in charge.
  }
}

async function unfoldAttachedMessageDate(value, deadline, signal) {
  signal.throwIfAborted();
  if (value.length * 2 > MAX_BYTES) return;
  const executable = attachedMessageDateExecutable();
  if (!executable || executable.includes("\0")) return;

  const input = Buffer.from(value, "utf16le");
  const timeout = Math.min(250, Math.floor(deadline - performance.now()));
  if (timeout <= 0) return;

  let child;
  const response = new Promise((resolve, reject) => {
    child = execFile(executable, [], {
      env: {}, encoding: "buffer", maxBuffer: MARKER.length + input.length,
      timeout, killSignal: "SIGKILL", windowsHide: true,
    }, (error, stdout) => error ? reject(error) : resolve(stdout));
  });
  const stop = () => child?.kill("SIGKILL");
  signal.addEventListener("abort", stop, { once: true });
  try {
    const stdin = child?.stdin;
    const [written, read] = await Promise.allSettled([stdin && pipeline([input], stdin, { signal }), response]);
    signal.throwIfAborted();
    if (!stdin || written.status !== "fulfilled" || read.status !== "fulfilled") return;

    const output = read.value;
    if (!Buffer.isBuffer(output)) return;
    const payloadBytes = output.length - MARKER.length;
    if (payloadBytes >= (input.length ? 2 : 0) && payloadBytes <= input.length && payloadBytes % 2 === 0 &&
        output.subarray(0, MARKER.length).equals(MARKER)) {
      return output.toString("utf16le", MARKER.length);
    }
  } finally {
    signal.removeEventListener("abort", stop);
  }
}

module.exports = { unfoldAttachedMessageDate };

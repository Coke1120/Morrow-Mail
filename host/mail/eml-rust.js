"use strict";

const { execFile } = require("node:child_process");
const { statSync } = require("node:fs");
const { isAbsolute, join } = require("node:path");
const { pipeline } = require("node:stream/promises");

function emlHeaderExecutable() {
  const configured = process.env.MORROW_RUST_EML_HEADER;
  if (configured !== undefined) return isAbsolute(configured) ? configured : undefined;
  if (!process.versions.electron || !isAbsolute(process.resourcesPath || "") || !require("electron").app.isPackaged) return;

  const name = process.platform === "win32" ? "morrow-eml-header.exe" : "morrow-eml-header";
  const bundled = join(process.resourcesPath, "morrow-rust", name);
  try {
    if (statSync(bundled, { throwIfNoEntry: false })?.isFile()) return bundled;
  } catch {
    // An inaccessible bundled helper leaves the JavaScript fallback in charge.
  }
}

function recognizeHeaders(bytes, complete, signal) {
  const executable = emlHeaderExecutable();
  if (!executable || executable.includes("\0") || signal?.aborted) return;

  return (async () => {
    let child;
    const response = new Promise((resolve, reject) => {
      child = execFile(executable, [complete ? "complete" : "truncated"], {
        env: {}, timeout: 2000, killSignal: "SIGKILL", maxBuffer: 16, windowsHide: true,
      }, (error, output) => error ? reject(error) : resolve(output));
    });
    const stop = () => child?.kill("SIGKILL");
    signal?.addEventListener("abort", stop, { once: true });
    try {
      const [written, read] = await Promise.allSettled([child && pipeline([bytes], child.stdin), response]);
      if (written.status === "fulfilled" && read.status === "fulfilled") {
        if (read.value === "EML1:1\n") return true;
        if (read.value === "EML1:0\n") return false;
      }
    } finally {
      signal?.removeEventListener("abort", stop);
    }
  })();
}

module.exports = { recognizeHeaders };

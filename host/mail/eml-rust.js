"use strict";

const { execFile } = require("node:child_process");
const { isAbsolute } = require("node:path");
const { pipeline } = require("node:stream/promises");

function recognizeHeaders(bytes, complete, signal) {
  const executable = process.env.MORROW_RUST_EML_HEADER;
  if (!executable || !isAbsolute(executable) || executable.includes("\0") || signal?.aborted) return;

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

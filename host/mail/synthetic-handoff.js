"use strict";

const { spawn } = require("node:child_process");
const { createInterface } = require("node:readline");
const { realpathSync } = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const db = require("./db");

function handoff({ launcher, accountId, folderPath, signal, smoke = false }) {
  signal?.throwIfAborted();
  const expected = process.platform === "win32" ? "morrow-desktop-windows.exe" : "morrow-desktop-macos";
  if (!process.versions.electron || !path.isAbsolute(launcher)
      || path.basename(launcher) !== expected) throw new Error("Use an explicit native development launcher.");
  const profile = realpathSync(require("electron").app.getPath("userData"));
  const temp = realpathSync(os.tmpdir());
  if (path.dirname(profile) !== temp
      || !path.basename(profile).startsWith("morrow-native-writer-handoff-")) {
    throw new Error("Use a fresh synthetic Electron profile under the system temporary directory.");
  }
  const body = db.captureSyntheticInbox(profile, accountId, folderPath);
  if (body.length > 8 * 1024 * 1024) throw new Error("Synthetic Inbox exceeds the handoff limit.");
  const length = Buffer.alloc(4);
  length.writeUInt32LE(body.length);
  const resources = path.resolve(__dirname, "../..");
  const args = [resources, "--writer-snapshot"];
  if (smoke) args.push("--smoke");
  // An inherited pipe gives only this child the payload. No profile or journal path crosses over.
  const env = process.platform === "win32"
    ? { SystemRoot: process.env.SystemRoot, TEMP: temp }
    : { TMPDIR: temp };
  const child = spawn(launcher, args, { cwd: resources, env, stdio: ["pipe", "pipe", "inherit"] });
  child.stdin.on("error", () => {}); // The child reports rejection through its exit status.
  const output = createInterface({ input: child.stdout });
  let cancellation;
  const terminate = reason => {
    if (cancellation) return;
    cancellation = { reason };
    // Before commit the launcher only reads the frame and has no WebView child.
    child.kill("SIGKILL");
    child.stdin.destroy();
  };
  const cancel = () => terminate(signal.reason);
  signal?.addEventListener("abort", cancel, { once: true });
  const timeout = setTimeout(() => terminate(new Error("Rust handoff timed out before commit.")), 10000);
  let committed = false;
  output.on("line", line => {
    if (line === "Snapshot prepared" && !committed && !cancellation) {
      clearTimeout(timeout);
      signal?.removeEventListener("abort", cancel);
      committed = true;
      child.stdin.end(Buffer.from([1]));
    }
    if (smoke) console.log(line);
  });
  const completed = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", code => {
      if (cancellation) reject(cancellation.reason);
      else if (!committed || code !== 0) reject(new Error(`Rust handoff exited with status ${code}.`));
      else resolve();
    });
  }).finally(() => {
    clearTimeout(timeout);
    signal?.removeEventListener("abort", cancel);
    output.close();
  });
  child.stdin.write(length);
  child.stdin.write(body);
  return completed;
}

module.exports = { handoff };

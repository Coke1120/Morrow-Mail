"use strict";

const { spawnSync } = require("node:child_process");

const OFFLINE_MISS_PATTERN = /using offline mode|attempting to make an HTTP request|no matching package named .* found|offline mode/i;

function insertOffline(args) {
  if (args.includes("--offline")) return args;
  const dashDash = args.indexOf("--");
  if (dashDash === -1) return [...args, "--offline"];
  return [...args.slice(0, dashDash), "--offline", ...args.slice(dashDash)];
}

function spawnCargo(args, options = {}) {
  const cargo = process.env.CARGO || "cargo";
  const withOffline = insertOffline(args);
  const tryOpts = options.stdio === "inherit"
    ? { ...options, stdio: ["inherit", "inherit", "pipe"], encoding: options.encoding || "utf8" }
    : options;
  let res = spawnSync(cargo, withOffline, tryOpts);
  const stderr = typeof res.stderr === "string" ? res.stderr : res.stderr?.toString("utf8") || "";
  const pipeEof = Boolean(res.error && (res.error.code === "EOF" || res.error.code === "EPIPE"));
  if ((res.status !== 0 && OFFLINE_MISS_PATTERN.test(stderr)) || pipeEof) {
    const onlineArgs = args.filter((arg) => arg !== "--offline");
    res = spawnSync(cargo, onlineArgs, options);
  } else if (options.stdio === "inherit" && stderr) {
    process.stderr.write(stderr);
  }
  return res;
}

module.exports = { spawnCargo };

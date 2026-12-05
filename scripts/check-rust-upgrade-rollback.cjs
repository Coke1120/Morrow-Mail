"use strict";

const { spawnSync } = require("node:child_process");
const path = require("node:path");

const manifest = path.join(__dirname, "../rust/startup-upgrade-fixture/Cargo.toml");
const result = spawnSync(process.env.CARGO || "cargo", ["test", "--locked", "--manifest-path", manifest], {
  stdio: "inherit",
});
if (result.error) throw result.error;
process.exitCode = result.status ?? 1;

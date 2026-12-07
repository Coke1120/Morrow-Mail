"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const ownedFixture = "MORROW_SMOKE_PROFILE";

function fixturePath(prefix, variable = ownedFixture) {
  const profile = process.env[variable];
  const name = profile && path.basename(profile);
  if (!name?.startsWith(prefix) || !path.isAbsolute(profile) || !fs.existsSync(profile)
      || fs.realpathSync(profile) !== path.join(fs.realpathSync(os.tmpdir()), name)
      || !fs.statSync(profile).isDirectory()) {
    throw new Error(`Use a fresh ${prefix}* fixture directory under the system temp directory.`);
  }
  return profile;
}

function runElectron(script, prefix, suppliedFixture) {
  const profile = suppliedFixture ? fixturePath(prefix, suppliedFixture) : fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  try {
    const result = spawnSync(require("electron"), ["--user-data-dir=" + profile, script], {
      env: { ...process.env, [ownedFixture]: profile },
      stdio: "inherit",
      timeout: 75000,
      killSignal: "SIGKILL",
    });
    console.log(JSON.stringify({ electronExit: result.status, signal: result.signal, error: result.error?.code }));
    if (result.error) throw result.error;
    assert.equal(result.status, 0, "Electron must exit normally with code 0");
  } finally {
    // Windows releases Chromium's cache files as Electron exits.
    if (!suppliedFixture) {
      fs.rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
      assert.equal(fs.existsSync(profile), false, "Electron fixture directory must be removed");
      console.log(JSON.stringify({ profileRemoved: true }));
    }
  }
}

module.exports = runElectron;
module.exports.fixturePath = fixturePath;

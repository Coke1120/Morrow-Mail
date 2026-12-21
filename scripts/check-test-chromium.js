"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const {
  isSystemChromeApp,
  assertSafeChromiumExecutable,
  resolveChromiumExecutable,
  launchCdpBrowser,
  waitForDevToolsUrl,
} = require("./lib/test-chromium");

function testSystemChromeRejection() {
  assert.equal(isSystemChromeApp("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"), true);
  assert.equal(isSystemChromeApp("/Users/alice/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary"), true);
  assert.equal(
    isSystemChromeApp("/Users/alice/Library/Caches/ms-playwright/chromium-1259/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"),
    false,
  );
  assert.equal(isSystemChromeApp("/usr/bin/chromium"), false);

  assert.throws(
    () => assertSafeChromiumExecutable("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", { envName: "MORROW_CHROMIUM", env: {} }),
    /Refusing to launch system Google Chrome\.app.*MORROW_CHROMIUM/,
  );
  assert.throws(
    () => resolveChromiumExecutable({
      env: { MORROW_CHROMIUM: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" },
      playwrightModule: null,
      platform: "darwin",
    }),
    /Refusing to launch system Google Chrome\.app/,
  );
  assert.equal(
    assertSafeChromiumExecutable("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", {
      envName: "MORROW_CHROMIUM",
      env: { MORROW_ALLOW_SYSTEM_CHROME: "1" },
    }),
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  );
}

function testEnvPrecedenceAndPlaywrightFallback() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-chromium-unit-"));
  try {
    const binA = path.join(dir, "chromium-a");
    const binB = path.join(dir, "chromium-b");
    const pwBin = path.join(dir, "pw-chromium");
    fs.writeFileSync(binA, "");
    fs.writeFileSync(binB, "");
    fs.writeFileSync(pwBin, "");

    assert.equal(
      resolveChromiumExecutable({
        env: { MORROW_CHROMIUM: binA, CHROMIUM_PATH: binB },
        playwrightModule: { chromium: { executablePath: () => pwBin } },
      }),
      binA,
    );
    assert.equal(
      resolveChromiumExecutable({
        env: {},
        playwrightModule: { chromium: { executablePath: () => pwBin } },
      }),
      pwBin,
    );
    assert.throws(
      () => resolveChromiumExecutable({
        env: { MORROW_CHROMIUM: path.join(dir, "missing-chromium") },
        playwrightModule: null,
      }),
      /MORROW_CHROMIUM points to missing Chromium executable/,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function testCloseCleansChildAndTempProfile() {
  const session = launchCdpBrowser({
    executablePath: process.execPath,
    args: ["-e", "setInterval(() => {}, 1000)", "--"],
    profilePrefix: "morrow-cdp-test-",
  });
  const { chrome, userDataDir } = session;
  assert.ok(fs.existsSync(userDataDir), "temp profile exists while running");
  await session.close();
  assert.equal(fs.existsSync(userDataDir), false, "temp profile removed on close()");
  assert.ok(chrome.exitCode !== null || chrome.signalCode !== null, "child exited on close()");
}

function testSignalAndUncaughtCleanup() {
  const helperPath = path.join(__dirname, "lib", "test-chromium.js");
  for (const mode of ["sigterm", "uncaught"]) {
    const code = `
      const { launchCdpBrowser } = require(${JSON.stringify(helperPath)});
      const s = launchCdpBrowser({
        executablePath: process.execPath,
        args: ["-e", "setInterval(() => {}, 1000)", "--"],
        profilePrefix: "morrow-cdp-sigtest-",
      });
      console.log(JSON.stringify({ pid: s.chrome.pid, dir: s.userDataDir }));
      setTimeout(() => {
        if (${JSON.stringify(mode)} === "sigterm") process.kill(process.pid, "SIGTERM");
        else throw new Error("boom");
      }, 120);
    `;
    const res = spawnSync(process.execPath, ["-e", code], { encoding: "utf8", timeout: 5000 });
    assert.notEqual(res.status, 0, `${mode} exits non-zero`);
    const info = JSON.parse(res.stdout.trim().split(/\r?\n/)[0]);
    assert.equal(fs.existsSync(info.dir), false, `${mode} removes temp profile`);
    let alive = true;
    try {
      process.kill(info.pid, 0);
    } catch {
      alive = false;
    }
    assert.equal(alive, false, `${mode} terminates spawned child process`);
  }
}

function testSigtermDuringCloseKillsChildAndRemovesProfile() {
  const helperPath = path.join(__dirname, "lib", "test-chromium.js");
  const markerDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-chromium-race-"));
  const markerFile = path.join(markerDir, "cleanup-count");
  try {
    const code = `
      const fs = require("node:fs");
      const { launchCdpBrowser } = require(${JSON.stringify(helperPath)});
      const s = launchCdpBrowser({
        executablePath: process.execPath,
        args: ["-e", "process.on('SIGTERM', () => {}); console.log('ready'); setInterval(() => {}, 1000);", "--"],
        profilePrefix: "morrow-cdp-closetest-",
        spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
        onCleanup: () => fs.appendFileSync(${JSON.stringify(markerFile)}, "1"),
      });
      s.chrome.stdout.once("data", () => {
        console.log(JSON.stringify({ pid: s.chrome.pid, dir: s.userDataDir }));
        s.close({ killTimeoutMs: 3000 });
        setTimeout(() => process.kill(process.pid, "SIGTERM"), 120);
      });
    `;
    const started = Date.now();
    const res = spawnSync(process.execPath, ["-e", code], { encoding: "utf8", timeout: 5000 });
    const elapsed = Date.now() - started;
    assert.notEqual(res.status, 0, "SIGTERM during close exits non-zero");
    assert.ok(elapsed < 2500, `SIGTERM during close must not wait for killTimeoutMs (elapsed=${elapsed}ms)`);
    const info = JSON.parse(res.stdout.trim().split(/\r?\n/)[0]);
    assert.equal(fs.existsSync(info.dir), false, "SIGTERM during close removes temp profile");
    assert.equal(fs.readFileSync(markerFile, "utf8"), "1", "onCleanup runs exactly once across close()+SIGTERM");
    let alive = true;
    const deadline = Date.now() + 500;
    while (alive && Date.now() < deadline) {
      try {
        process.kill(info.pid, 0);
      } catch {
        alive = false;
      }
    }
    assert.equal(alive, false, "SIGTERM during close SIGKILLs child process");
  } finally {
    fs.rmSync(markerDir, { recursive: true, force: true });
  }
}

async function testWaitForDevToolsUrlRequiresWsPath() {
  const { EventEmitter } = require("node:events");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-chromium-port-"));
  const portFile = path.join(dir, "DevToolsActivePort");
  const keepAlive = setInterval(() => {}, 100);
  try {
    fs.writeFileSync(portFile, "9222\n");
    const child = new EventEmitter();
    child.stderr = new EventEmitter();
    let resolvedEarly = false;
    const urlPromise = waitForDevToolsUrl({ child, userDataDir: dir, timeoutMs: 2000 }).then((url) => {
      resolvedEarly = true;
      return url;
    });
    await new Promise((resolve) => setTimeout(resolve, 140));
    assert.equal(resolvedEarly, false, "waitForDevToolsUrl must wait until wsPath starts with /");
    fs.writeFileSync(portFile, "9222\n/devtools/browser/test-id\n");
    const url = await urlPromise;
    assert.equal(url, "ws://127.0.0.1:9222/devtools/browser/test-id");
  } finally {
    clearInterval(keepAlive);
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function main() {
  testSystemChromeRejection();
  testEnvPrecedenceAndPlaywrightFallback();
  await testCloseCleansChildAndTempProfile();
  testSignalAndUncaughtCleanup();
  testSigtermDuringCloseKillsChildAndRemovesProfile();
  await testWaitForDevToolsUrlRequiresWsPath();
  console.log("test-chromium-ok");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});

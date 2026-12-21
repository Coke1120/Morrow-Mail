"use strict";

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawn } = require("node:child_process");

const CHROMIUM_ENV_VARS = [
  "MORROW_CHROMIUM",
  "CHROMIUM_PATH",
  "CHROMIUM",
  "CHROME_PATH",
];

const SYSTEM_CHROME_APP_RE = /(?:^|\/)google chrome(?: canary| beta| dev)?\.app(?:\/|$)/i;

function normalizeForMatch(filePath) {
  return String(filePath || "").replace(/\\/g, "/");
}

function isSystemChromeApp(filePath) {
  if (!filePath) return false;
  if (SYSTEM_CHROME_APP_RE.test(normalizeForMatch(filePath))) return true;
  try {
    const resolved = fs.realpathSync(filePath);
    if (SYSTEM_CHROME_APP_RE.test(normalizeForMatch(resolved))) return true;
  } catch {
    // Non-existent or inaccessible paths are checked strictly by their raw string above.
  }
  return false;
}

function assertSafeChromiumExecutable(filePath, { envName, env = process.env } = {}) {
  const value = String(filePath || "").trim();
  if (!value) {
    throw new Error("Empty Chromium executable path.");
  }
  if (env.MORROW_ALLOW_SYSTEM_CHROME !== "1" && isSystemChromeApp(value)) {
    const source = envName ? ` (from ${envName})` : "";
    throw new Error(
      `Refusing to launch system Google Chrome.app${source}: "${value}". ` +
      "Orphaned headless Chrome.app processes can hijack macOS com.google.chrome URL handling " +
      "and swallow OAuth sign-in tabs. Use Playwright Chromium or set MORROW_CHROMIUM to a " +
      "standalone Chromium binary (set MORROW_ALLOW_SYSTEM_CHROME=1 only to override intentionally).",
    );
  }
  return value;
}

function hasPathSeparator(value) {
  return value.includes("/") || value.includes("\\");
}

function getPlaywrightCacheRoots(env = process.env, platform = process.platform) {
  const roots = [];
  if (env.PLAYWRIGHT_BROWSERS_PATH && env.PLAYWRIGHT_BROWSERS_PATH !== "0") {
    roots.push(env.PLAYWRIGHT_BROWSERS_PATH);
  }
  const home = os.homedir();
  if (platform === "darwin") {
    roots.push(path.join(home, "Library", "Caches", "ms-playwright"));
  } else if (platform === "win32") {
    if (env.LOCALAPPDATA) roots.push(path.join(env.LOCALAPPDATA, "ms-playwright"));
    roots.push(path.join(home, "AppData", "Local", "ms-playwright"));
  } else {
    roots.push(path.join(env.XDG_CACHE_HOME || path.join(home, ".cache"), "ms-playwright"));
  }
  return [...new Set(roots)];
}

function candidateBinariesForPlatform(platform = process.platform) {
  if (platform === "darwin") {
    return [
      "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
      "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
      "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
      "chrome-headless-shell-mac-arm64/chrome-headless-shell",
      "chrome-headless-shell-mac-x64/chrome-headless-shell",
    ];
  }
  if (platform === "win32") {
    return [
      "chrome-win/chrome.exe",
      "chrome-win64/chrome.exe",
      "chrome-headless-shell-win64/chrome-headless-shell.exe",
    ];
  }
  return [
    "chrome-linux/chrome",
    "chrome-linux64/chrome",
    "chrome-headless-shell-linux64/chrome-headless-shell",
  ];
}

function findPlaywrightCacheChromium(env = process.env, platform = process.platform) {
  const relCandidates = candidateBinariesForPlatform(platform);
  for (const root of getPlaywrightCacheRoots(env, platform)) {
    let entries = [];
    try {
      entries = fs.readdirSync(root);
    } catch {
      continue;
    }
    const revs = entries
      .map((name) => {
        const m = name.match(/^(chromium(?:_headless_shell)?)-(\d+)$/);
        if (!m) return null;
        return {
          name,
          isFull: m[1] === "chromium",
          revision: Number(m[2]),
        };
      })
      .filter(Boolean)
      .sort((a, b) => (b.isFull - a.isFull) || (b.revision - a.revision));
    for (const rev of revs) {
      for (const rel of relCandidates) {
        const full = path.join(root, rev.name, rel);
        if (fs.existsSync(full) && !isSystemChromeApp(full)) {
          return full;
        }
      }
    }
  }
  return undefined;
}

function tryLoadPlaywright(env = process.env) {
  const candidates = [env.MORROW_PLAYWRIGHT_MODULE, "playwright"].filter(Boolean);
  for (const id of candidates) {
    try {
      return require(id);
    } catch {
      // Try next candidate.
    }
  }
  return null;
}

function resolveChromiumExecutable(options = {}) {
  const {
    playwrightModule,
    env = process.env,
    platform = process.platform,
    required = false,
  } = options;

  for (const key of CHROMIUM_ENV_VARS) {
    const raw = env[key];
    if (!raw || !String(raw).trim()) continue;
    const candidate = assertSafeChromiumExecutable(String(raw).trim(), { envName: key, env });
    if (hasPathSeparator(candidate) && !fs.existsSync(candidate)) {
      throw new Error(`${key} points to missing Chromium executable: ${candidate}`);
    }
    return candidate;
  }

  const pw = playwrightModule === undefined ? tryLoadPlaywright(env) : playwrightModule;
  if (pw && pw.chromium && typeof pw.chromium.executablePath === "function") {
    try {
      const pwPath = pw.chromium.executablePath();
      if (pwPath && fs.existsSync(pwPath) && !isSystemChromeApp(pwPath)) {
        return pwPath;
      }
    } catch {
      // Continue to cache and standalone Linux Chromium checks.
    }
  }

  const cached = findPlaywrightCacheChromium(env, platform);
  if (cached) return cached;

  const fallbackCandidates = platform === "linux"
    ? [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/local/bin/chromium",
        "/usr/bin/google-chrome",
        "/usr/local/bin/google-chrome",
      ]
    : [
        "/usr/bin/chromium",
        "/usr/local/bin/chromium",
      ];
  for (const candidate of fallbackCandidates) {
    if (fs.existsSync(candidate) && !isSystemChromeApp(candidate)) {
      return candidate;
    }
  }

  if (required) {
    throw new Error(
      "No standalone Chromium binary found. Install Playwright Chromium " +
      "(`npx playwright install chromium`) or set MORROW_CHROMIUM/CHROMIUM_PATH/CHROMIUM. " +
      "System /Applications/Google Chrome.app is intentionally not used as a fallback.",
    );
  }
  return undefined;
}

function killProcessTree(child, signal) {
  if (!child || !child.pid) return;
  if (child.exitCode !== null || child.signalCode !== null) return;
  if (process.platform !== "win32") {
    try {
      process.kill(-child.pid, signal);
      return;
    } catch {
      // Fall back to direct child signal if process group is already gone or not detached.
    }
  }
  try {
    child.kill(signal);
  } catch {
    // Ignore ESRCH or already-closed handle.
  }
}

function removeDirSync(dirPath) {
  if (!dirPath) return;
  try {
    fs.rmSync(dirPath, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
  } catch {
    // Best-effort cleanup during exit/signal teardown.
  }
}

function launchCdpBrowser(options = {}) {
  const {
    executablePath,
    args = [],
    userDataDir,
    profilePrefix = "morrow-cdp-",
    removeUserDataDir = true,
    spawnOptions = {},
    env = process.env,
    platform = process.platform,
    onCleanup,
  } = options;

  const chromePath = executablePath
    ? assertSafeChromiumExecutable(executablePath, { env })
    : resolveChromiumExecutable({ env, platform, required: true });

  const profileDir = userDataDir || fs.mkdtempSync(path.join(os.tmpdir(), profilePrefix));
  const finalArgs = args.some((arg) => String(arg).startsWith("--user-data-dir="))
    ? [...args]
    : [...args, `--user-data-dir=${profileDir}`];

  const detached = platform !== "win32" && spawnOptions.detached !== false;
  const child = spawn(chromePath, finalArgs, {
    stdio: ["ignore", "pipe", "pipe"],
    ...spawnOptions,
    detached,
  });

  let onCleanupRan = false;
  let profileRemoved = false;
  let closePromise = null;
  let handlersRemoved = false;

  const runOnCleanupOnce = () => {
    if (onCleanupRan) return;
    onCleanupRan = true;
    try { if (typeof onCleanup === "function") onCleanup(); } catch {}
  };

  const removeProfileOnce = () => {
    if (!removeUserDataDir || profileRemoved) return;
    profileRemoved = true;
    removeDirSync(profileDir);
  };

  const syncTeardown = () => {
    runOnCleanupOnce();
    if (child.exitCode === null && child.signalCode === null) {
      killProcessTree(child, "SIGKILL");
    }
    removeProfileOnce();
  };

  const onExit = () => {
    syncTeardown();
  };
  const onSigInt = () => {
    syncTeardown();
    unregisterHandlers();
    process.exit(130);
  };
  const onSigTerm = () => {
    syncTeardown();
    unregisterHandlers();
    process.exit(143);
  };
  const onUncaughtException = (err) => {
    syncTeardown();
    unregisterHandlers();
    if (process.listenerCount("uncaughtException") === 0) {
      console.error(err);
      process.exit(1);
    }
  };
  const onUnhandledRejection = (reason) => {
    syncTeardown();
    unregisterHandlers();
    if (process.listenerCount("unhandledRejection") === 0) {
      console.error(reason);
      process.exit(1);
    }
  };

  function unregisterHandlers() {
    if (handlersRemoved) return;
    handlersRemoved = true;
    process.removeListener("exit", onExit);
    process.removeListener("SIGINT", onSigInt);
    process.removeListener("SIGTERM", onSigTerm);
    process.removeListener("uncaughtException", onUncaughtException);
    process.removeListener("unhandledRejection", onUnhandledRejection);
  }

  process.once("exit", onExit);
  process.once("SIGINT", onSigInt);
  process.once("SIGTERM", onSigTerm);
  process.on("uncaughtException", onUncaughtException);
  process.on("unhandledRejection", onUnhandledRejection);

  const waitForExit = (timeoutMs) => new Promise((resolve) => {
    if (child.exitCode !== null || child.signalCode !== null) {
      resolve(true);
      return;
    }
    let done = false;
    const finish = (exited) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      child.removeListener("exit", onChildExit);
      resolve(exited);
    };
    const onChildExit = () => finish(true);
    const timer = setTimeout(() => finish(false), timeoutMs);
    timer.unref?.();
    child.once("exit", onChildExit);
  });

  const close = ({ killTimeoutMs = 1500 } = {}) => {
    if (closePromise) return closePromise;
    closePromise = (async () => {
      runOnCleanupOnce();
      if (child.exitCode === null && child.signalCode === null) {
        killProcessTree(child, "SIGTERM");
        const exitedGracefully = await waitForExit(killTimeoutMs);
        if (!exitedGracefully) {
          killProcessTree(child, "SIGKILL");
          await waitForExit(1000);
        }
      }
      removeProfileOnce();
      unregisterHandlers();
    })();
    return closePromise;
  };

  return {
    chrome: child,
    chromePath,
    userDataDir: profileDir,
    close,
    syncTeardown,
    unregisterHandlers,
  };
}

function waitForDevToolsUrl({ child, userDataDir, timeoutMs = 15000 }) {
  return new Promise((resolve, reject) => {
    let settled = false;
    let stderr = "";
    let pollTimer = null;

    const finish = (err, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(deadline);
      if (pollTimer) clearInterval(pollTimer);
      child.stderr?.removeListener("data", onData);
      child.removeListener("exit", onExit);
      child.removeListener("error", onError);
      if (err) reject(err);
      else resolve(value);
    };

    const onData = (chunk) => {
      stderr += chunk.toString("utf8");
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) finish(null, match[1]);
    };
    const onExit = (code, signal) => {
      const detail = signal ? `signal ${signal}` : `code ${code}`;
      finish(new Error(`Chromium exited early (${detail})${stderr ? `: ${stderr.slice(-500)}` : ""}`));
    };
    const onError = (err) => {
      finish(err);
    };

    const deadline = setTimeout(() => {
      finish(new Error(`Timed out waiting for Chromium DevTools WS URL${stderr ? `: ${stderr.slice(-500)}` : ""}`));
    }, timeoutMs);
    deadline.unref?.();

    if (child.stderr) {
      child.stderr.on("data", onData);
    }
    child.once("exit", onExit);
    child.once("error", onError);

    if (userDataDir) {
      const portFile = path.join(userDataDir, "DevToolsActivePort");
      pollTimer = setInterval(() => {
        try {
          const lines = fs.readFileSync(portFile, "utf8").split(/\r?\n/).filter(Boolean);
          const port = lines[0]?.trim();
          const wsPath = lines[1]?.trim() || "";
          if (port && /^\d+$/.test(port) && wsPath.startsWith("/")) {
            finish(null, `ws://127.0.0.1:${port}${wsPath}`);
          }
        } catch {
          // Port file not written yet.
        }
      }, 50);
      pollTimer.unref?.();
    }
  });
}

module.exports = {
  CHROMIUM_ENV_VARS,
  isSystemChromeApp,
  assertSafeChromiumExecutable,
  findPlaywrightCacheChromium,
  tryLoadPlaywright,
  resolveChromiumExecutable,
  launchCdpBrowser,
  waitForDevToolsUrl,
};

// Shared retry schedule for mail sync and Out of Office status.
// No provider calls. The host and the renderer own the actual reads.
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowSyncRetry = api;
})(typeof window === "object" ? window : globalThis, function () {
  const SYNC_RETRY_DELAYS_MS = [5000, 15000, 45000];
  const OOO_RETRY_DELAYS_MS = [5000, 15000, 45000];
  const VACATION_CACHE_MS = 60000;
  const MAX_TIMER_DELAY_MS = 2147483647;

  const NON_AUTH_ERROR_CODES = new Set([
    "rate_limit",
    "quota",
    "gmail_api_disabled",
    "gmail_domain_policy",
    "provider",
    "timeout",
    "network",
    "offline",
  ]);
  const NON_AUTH_GMAIL_CATEGORIES = new Set(["quota", "rate_limit", "api_disabled", "domain_policy"]);
  const NON_AUTH_403_PATTERN = /rate[- ]?limit|quota|too many requests|user-rate limit|api has not been used|service disabled|temporarily unavailable/i;

  function clampDelay(delay) {
    const numeric = Number(delay);
    return Number.isFinite(numeric) ? Math.min(MAX_TIMER_DELAY_MS, Math.max(0, numeric)) : 0;
  }

  function isStickyAuthSyncError(message, error) {
    // Typed renewal/storage failures take precedence over HTTP status and the
    // legacy message heuristic. An invalid OAuth client can itself return 401.
    if (error && (["oauth_refresh_unavailable", "oauth_refresh_response", "oauth_configuration", "oauth_not_ready"].includes(error.code)
        || /^secure_storage_/.test(error.code || ""))) return false;
    if (error && (error.code === "auth" || error.code === "needs_auth" || error.authenticationFailed === true)) return true;
    if (error && (error.authenticationFailed === false
        || NON_AUTH_ERROR_CODES.has(error.code)
        || error.retryable === true
        || NON_AUTH_GMAIL_CATEGORIES.has(error.gmailDiagnostic && error.gmailDiagnostic.category))) return false;
    const text = String(message || "");
    const status = error && Number(error.status || error.statusCode);
    if (status === 401) return true;
    if (status === 403) {
      const detail = text || String((error && error.message) || "");
      return !NON_AUTH_403_PATTERN.test(detail);
    }
    if (!text) return false;
    return /password|keychain|rejected the password|rejected the credentials|rejected credential|sign in again|connect the account again|grant access again|authorization expired|authentication failed|authenticationfailed|invalid credentials|invalid login|login failed|oauth access token|refresh token/i.test(text);
  }

  function defaultSetTimer(fn, ms) {
    const timer = setTimeout(fn, ms);
    if (timer && typeof timer.unref === "function") timer.unref();
    return timer;
  }

  function createRetryScheduler(options) {
    const settings = options || {};
    const delays = (Array.isArray(settings.delays) ? settings.delays : SYNC_RETRY_DELAYS_MS).map(clampDelay);
    const now = settings.now || (() => Date.now());
    const setTimer = settings.setTimer || defaultSetTimer;
    const clearTimer = settings.clearTimer || ((timer) => clearTimeout(timer));
    const onRetry = settings.onRetry || (() => {});
    const rows = new Map();

    function dropTimer(row) {
      if (row && row.timer != null) {
        clearTimer(row.timer);
        row.timer = null;
      }
    }

    function clear(key) {
      const row = rows.get(key);
      if (!row) return;
      dropTimer(row);
      rows.delete(key);
    }

    function arm(key, row, delay) {
      dropTimer(row);
      const wait = clampDelay(delay);
      row.retryAt = now() + wait;
      row.timer = setTimer(() => {
        const current = rows.get(key);
        if (!current || current !== row) return;
        current.timer = null;
        current.retryAt = 0;
        try { return onRetry(key); } catch { /* the caller records the sync or vacation failure */ }
      }, wait);
      rows.set(key, row);
    }

    function noteFailure(key, message, opts) {
      const sticky = !opts || opts.stickyAuth !== false;
      if (sticky && isStickyAuthSyncError(message, opts && opts.error)) {
        clear(key);
        return { retry: false, auth: true, exhausted: false, attempt: 0, delayMs: null, retryAt: null };
      }
      const row = rows.get(key) || { attempt: 0, timer: null, retryAt: 0, exhausted: false };
      const delay = delays[row.attempt];
      if (delay == null || row.exhausted) {
        dropTimer(row);
        row.retryAt = 0;
        row.exhausted = true;
        row.attempt = delays.length;
        rows.set(key, row);
        return { retry: false, auth: false, exhausted: true, attempt: row.attempt, delayMs: null, retryAt: null };
      }
      row.exhausted = false;
      row.attempt += 1;
      arm(key, row, delay);
      return { retry: true, auth: false, exhausted: false, attempt: row.attempt, delayMs: delay, retryAt: row.retryAt };
    }

    function hold(key, ms) {
      const row = rows.get(key);
      if (!row || row.exhausted || row.attempt <= 0) return false;
      if (typeof ms !== "number" && (typeof ms !== "string" || !ms.trim())) return false;
      const numeric = Number(ms);
      if (!Number.isFinite(numeric) || numeric < 0) return false;
      arm(key, row, numeric);
      return true;
    }

    function status(key) {
      const row = rows.get(key);
      if (!row) return null;
      return {
        attempt: row.attempt,
        retryAt: row.retryAt || null,
        waiting: row.timer != null,
        exhausted: row.exhausted === true,
      };
    }

    function stop() {
      for (const key of [...rows.keys()]) clear(key);
    }

    return {
      noteFailure,
      noteSuccess: clear,
      clear,
      hold,
      status,
      stop,
    };
  }

  // pending: a read is already in flight.
  // force: the user pressed Refresh; callers clear the schedule first.
  // waiting: a backoff timer is armed.
  // exhausted: this account's rechecks are done until Refresh or a new selection clears them.
  // attempt > 0 with no timer: the armed recheck is due.
  function decideVacationRefresh(input) {
    const options = input || {};
    if (options.pending) return "wait";
    if (options.force) return "fetch";
    const status = options.status;
    if (status && status.waiting) return "wait";
    if (status && status.exhausted) return "stop";
    if (status && status.attempt > 0) return "fetch";
    const previous = options.previous;
    const now = Number(options.now);
    const prevAt = previous && Number(previous.at);
    const rawCache = options.cacheMs;
    const parsedCache = rawCache == null || rawCache === "" || typeof rawCache === "boolean" ? NaN : Number(rawCache);
    const cacheMs = Number.isFinite(parsedCache) && parsedCache >= 0 ? parsedCache : VACATION_CACHE_MS;
    if (previous && !previous.retrying && Number.isFinite(now) && Number.isFinite(prevAt) && prevAt > 0 && now >= prevAt && now - prevAt < cacheMs) return "cache";
    return "fetch";
  }

  return {
    SYNC_RETRY_DELAYS_MS,
    OOO_RETRY_DELAYS_MS,
    VACATION_CACHE_MS,
    isStickyAuthSyncError,
    createRetryScheduler,
    decideVacationRefresh,
  };
});

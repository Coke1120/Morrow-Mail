"use strict";

const { describe, it } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const syncRetry = require("../shared/sync-retry");
const composePolicy = require("../shared/compose-policy");

const ROOT = path.resolve(__dirname, "..");
const MAX_TIMER_DELAY_MS = 2147483647;

describe("W20-FE-1 sync-retry 403 quota/rate-limit, timer clamp & OOO cache safety", () => {
  it("does not treat HTTP 403 rate-limit/quota/API-disabled responses as sticky auth errors", () => {
    const nonAuthCases = [
      ["User-rate limit exceeded.", { status: 403, code: "rate_limit", retryable: true }],
      ["Quota exceeded", { status: 403, gmailDiagnostic: { category: "quota" } }],
      ["Rate limit hit", { status: 403, gmailDiagnostic: { category: "rate_limit" } }],
      ["Gmail API disabled", { status: 403, code: "gmail_api_disabled" }],
      ["Domain policy blocked", { status: 403, code: "gmail_domain_policy" }],
      ["Transient 403", { status: 403, authenticationFailed: false }],
      ["Retryable 403", { status: 403, retryable: true }],
      ["Too many requests from client", { status: 403 }],
      ["Gmail API has not been used in project", { status: 403 }],
      ["", { status: 403, message: "Service disabled temporarily unavailable" }],
    ];
    for (const [msg, err] of nonAuthCases) {
      assert.equal(syncRetry.isStickyAuthSyncError(msg, err), false, `expected false for ${msg || err.message}`);
    }

    assert.equal(syncRetry.isStickyAuthSyncError("Unauthorized", { status: 401 }), true);
    assert.equal(syncRetry.isStickyAuthSyncError("Forbidden", { status: 403 }), true);
    assert.equal(syncRetry.isStickyAuthSyncError("Auth needed", { code: "needs_auth" }), true);
    assert.equal(syncRetry.isStickyAuthSyncError("Refresh down", { status: 401, code: "oauth_refresh_unavailable" }), false);

    const armed = [];
    const sched = syncRetry.createRetryScheduler({
      now: () => 1000,
      setTimer: (fn, ms) => { armed.push(ms); return armed.length; },
      clearTimer: () => {},
    });
    const res = sched.noteFailure("acc-1", "User-rate limit exceeded.", {
      error: { status: 403, code: "rate_limit", retryable: true },
    });
    assert.equal(res.retry, true);
    assert.equal(res.auth, false);
    assert.equal(res.attempt, 1);
    assert.equal(armed[0], 5000);
  });

  it("rejects invalid hold() durations and clamps delays to 32-bit signed setTimeout max", () => {
    const armed = [];
    const sched = syncRetry.createRetryScheduler({
      delays: [5_000_000_000],
      now: () => 10_000,
      setTimer: (fn, ms) => { armed.push(ms); return armed.length; },
      clearTimer: () => {},
    });
    const first = sched.noteFailure("acc-1", "Temporary outage");
    assert.equal(first.retry, true);
    assert.equal(first.delayMs, MAX_TIMER_DELAY_MS);
    assert.equal(armed[0], MAX_TIMER_DELAY_MS);

    for (const bad of [NaN, -1, Infinity, -Infinity, "", "   ", null, undefined, true, {}]) {
      assert.equal(sched.hold("acc-1", bad), false, `expected hold(${String(bad)}) to be false`);
    }
    assert.equal(armed.length, 1);

    assert.equal(sched.hold("acc-1", 5_000_000_000), true);
    assert.equal(armed[1], MAX_TIMER_DELAY_MS);
    assert.equal(sched.status("acc-1").retryAt, 10_000 + MAX_TIMER_DELAY_MS);
  });

  it("handles null/blank cacheMs and backward wall-clock shifts safely in decideVacationRefresh", () => {
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 1000 }, now: 1500, cacheMs: null }), "cache");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 1000 }, now: 1500, cacheMs: "" }), "cache");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 1000 }, now: 1500, cacheMs: false }), "cache");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 1000 }, now: 1500, cacheMs: -5 }), "cache");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 1000 }, now: 1500, cacheMs: 0 }), "fetch");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 5000 }, now: 1000, cacheMs: 60000 }), "fetch");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 1000 }, now: NaN, cacheMs: 60000 }), "fetch");
    assert.equal(syncRetry.decideVacationRefresh({ previous: { at: 0 }, now: 500, cacheMs: 60000 }), "fetch");
  });
});

describe("W20-FE-1 compose-policy JS-Rust identities parity & null-object guards", () => {
  it("sanitizes legacy/unnormalized senderNames via providerName without throwing", () => {
    const account = { id: "acc-1", email: "me@example.com", name: "Me" };
    const rows = composePolicy.identities(account, {
      accounts: {
        "acc-1": {
          senderNames: {
            "me@example.com": "Line1\nLine2",
          },
        },
      },
    });
    assert.equal(rows.length, 1);
    assert.equal(rows[0].email, "me@example.com");
    assert.equal(rows[0].displayName, "");
    assert.equal(rows[0].defaultName, "Me");
    assert.equal(rows[0].nameOverridden, true);
    assert.equal(rows[0].nameSource, "morrow");

    const okRows = composePolicy.identities(account, {
      accounts: {
        "acc-1": {
          senderNames: { "me@example.com": "  Alice  " },
        },
      },
    });
    assert.equal(okRows[0].displayName, "Alice");
    assert.equal(okRows[0].nameOverridden, true);
  });

  it("guards null/non-object accounts, settings, sendAs entries, headers, and seeds", () => {
    assert.deepEqual(composePolicy.accountSettings({ accounts: {} }, null), {});
    assert.deepEqual(composePolicy.accountSettings(null, { id: "acc-1" }), {});
    assert.deepEqual(composePolicy.identities(null, {}), []);
    assert.equal(composePolicy.preferredFrom(null, null), "");

    const withBadSendAs = composePolicy.identities(
      { id: "acc-1", email: "me@example.com", sendAs: [null, "bad", { email: "alias@example.com", name: "Alias" }] },
      { accounts: { "acc-1": { aliases: [null, { address: "not-valid" }, { address: "Team@Example.com" }], senderNames: ["invalid"] } } },
    );
    assert.deepEqual(withBadSendAs.map((r) => r.email), ["me@example.com", "alias@example.com", "team@example.com"]);

    assert.equal(composePolicy.ccDomain("me@example.com", { id: "acc-1", email: "me@example.com" }, null), "example.com");
    assert.deepEqual(composePolicy.recipientDefaults("me@example.com", null, null), {
      policyDomain: "example.com",
      ccDomain: "example.com",
      cc: [],
      bcc: [],
    });

    const resolved = composePolicy.resolve(null, { recipientHeaders: { originalTo: "bad", envelopeTo: null } }, null, "new");
    assert.equal(resolved.fromAddress, "");
    assert.deepEqual(resolved.sendAs, []);

    const seeded = composePolicy.applyRecipientSeeds(null, { cc: ["cc@example.com"], bcc: ["bcc@example.com"] }, { to: "to@example.com" }, []);
    assert.deepEqual(seeded, { to: "to@example.com", cc: "cc@example.com", bcc: "bcc@example.com" });
  });

  it("keeps shared modules free of DOM sinks/style writes and preserves prototype guards (CRLF-safe)", () => {
    for (const rel of ["shared/sync-retry.js", "shared/compose-policy.js"]) {
      const text = fs.readFileSync(path.join(ROOT, rel), "utf8").replace(/\r?\n/g, "\n");
      assert.doesNotMatch(text, /\b(innerHTML|outerHTML|insertAdjacentHTML)\b/, rel);
      assert.doesNotMatch(text, /\.style\b/, rel);
    }
    const cpText = fs.readFileSync(path.join(ROOT, "shared/compose-policy.js"), "utf8").replace(/\r?\n/g, "\n");
    assert.match(cpText, /Object\.hasOwn/);
    assert.match(cpText, /"__proto__"/);
  });
});

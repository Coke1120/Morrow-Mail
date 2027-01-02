// Synthetic DOM verification for cache-first foreground open email (Wave 1 Slice 2).
// No browser navigation, native windows, mail delivery, or network is permitted.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

const root = path.join(__dirname, "..");
const clone = (value) => JSON.parse(JSON.stringify(value));
const settle = async (ticks = 6) => {
  for (let i = 0; i < ticks; i++) await new Promise((resolve) => setTimeout(resolve, 0));
};
const deferred = () => {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
};

function createFixture(t, invokeImpl) {
  const window = new JSDOM(fs.readFileSync(path.join(root, "renderer/index.html"), "utf8"), {
    url: "https://fixture.invalid/?role=shell",
  }).window;
  t.after(() => window.close());
  window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  window.HTMLDialogElement.prototype.close = function () { this.open = false; };
  window.Element.prototype.scrollIntoView = function () {};

  const calls = [];
  const listeners = new Map();
  window.morrow = {
    on(channel, fn) {
      if (!listeners.has(channel)) listeners.set(channel, []);
      listeners.get(channel).push(fn);
    },
    async invoke(channel, payload) {
      calls.push({ channel, payload: clone(payload) });
      return invokeImpl(channel, payload, calls);
    },
  };

  const ui = renderer({
    window,
    document: window.document,
    localStorage: window.localStorage,
    Node: window.Node,
    Event: window.Event,
    DOMParser: window.DOMParser,
    requestAnimationFrame: () => 0,
  });

  ui.run(`
    state.accounts = [{
      id: "acc-1",
      email: "me@fixture.invalid",
      platform: "imap",
      bodyEpoch: 1,
      folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] },
    }];
    state.accountId = "acc-1";
    state.folderId = "INBOX";
    state.prefs.conversation = false;
    state.prefs.images = false;
    state.prefs.aiReply = false;
    api.on("mail:bodyUpdated", applyBodyUpdate);
  `);

  const emit = (channel, payload) => {
    for (const fn of listeners.get(channel) || []) fn(payload);
  };

  return {
    window,
    document: window.document,
    ui,
    calls,
    emit,
    get: (sel) => window.document.querySelector(sel),
  };
}

test("incomplete unread row with snippet paints at 0ms without .body-pending, upgrades on mail:bodyUpdated, and defers markRead until body arrives", async (t) => {
  const openGate = deferred();
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      return { success: true, data: await openGate.promise };
    }
    if (channel === "mail:readCachedBody") {
      return {
        success: true,
        data: {
          email: {
            id: payload.emailId,
            accountId: payload.accountId,
            folderId: "INBOX",
            subject: "Quarterly Update",
            from: "Sender <sender@fixture.invalid>",
            to: ["me@fixture.invalid"],
            date: "2026-12-22T08:00:00Z",
            snippet: "Short cached preview line",
            textBody: "Full downloaded body text for Quarterly Update.",
            unread: true,
            bodyComplete: true,
            hasBody: true,
            bodyEpoch: 1,
            bodyVersion: 5,
            bodyWarning: "",
          },
        },
      };
    }
    if (channel === "mail:markRead") {
      return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
    }
    if (channel === "mail:listFolders") {
      return { success: true, data: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.emails = [{
      id: "msg-inc-1",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Quarterly Update",
      from: "Sender <sender@fixture.invalid>",
      to: ["me@fixture.invalid"],
      date: "2026-12-22T08:00:00Z",
      snippet: "Short cached preview line",
      unread: true,
      bodyComplete: false,
      hasBody: false,
      bodyEpoch: 1,
      bodyVersion: 1,
    }];
  `);

  const openPromise = f.ui.run(`openMessage("msg-inc-1", false)`);

  // 0ms immediate paint before mail:openEmail resolves: zero .body-pending wipe.
  assert.equal(f.get("#reader > .body-pending"), null, "must not blank #reader with .body-pending");
  assert.equal(f.get("#reader h2")?.textContent, "Quarterly Update");
  assert.match(f.get("#reader .body")?.textContent || "", /Short cached preview line/);
  const loadingBanner = f.get("#reader .reader-body-loading");
  assert.ok(loadingBanner, "must show non-blocking .reader-body-loading banner");
  assert.equal(loadingBanner.getAttribute("role"), "status");
  assert.match(loadingBanner.textContent, /Loading full message/);

  const openCall = f.calls.find((c) => c.channel === "mail:openEmail");
  assert.ok(openCall);
  assert.equal(openCall.payload.preferCache, true);
  assert.equal(openCall.payload.surface, "reader");
  assert.equal(openCall.payload.cacheOnly, undefined);

  // Stage-1 response returns preview + bodyLoading: true (still no full body).
  openGate.resolve({
    email: {
      id: "msg-inc-1",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Quarterly Update",
      from: "Sender <sender@fixture.invalid>",
      to: ["me@fixture.invalid"],
      date: "2026-12-22T08:00:00Z",
      snippet: "Short cached preview line",
      unread: true,
      bodyComplete: false,
      hasBody: false,
      bodyLoading: true,
      bodyEpoch: 1,
      bodyVersion: 2,
    },
  });
  await openPromise;
  await settle();

  assert.equal(
    f.calls.filter((c) => c.channel === "mail:markRead").length,
    0,
    "must defer mail:markRead while only snippet is available and bodyLoading is true"
  );
  assert.ok(f.get("#reader .reader-body-loading"), "loading indicator stays visible until Stage 2 finishes");

  // Stage-2 finishes and broadcasts mail:bodyUpdated -> mail:readCachedBody -> seamless upgrade + markRead.
  f.emit("mail:bodyUpdated", {
    emailId: "msg-inc-1",
    accountId: "acc-1",
    bodyEpoch: 1,
    bodyVersion: 5,
    bodyComplete: true,
    hasBody: true,
    bodyWarning: "",
  });
  await settle();

  assert.equal(f.get("#reader .reader-body-loading"), null, "loading indicator clears once full body arrives");
  assert.match(f.get("#reader .body")?.textContent || "", /Full downloaded body text for Quarterly Update/);
  const markReadCalls = f.calls.filter((c) => c.channel === "mail:markRead");
  assert.equal(markReadCalls.length, 1, "must mark message read once body becomes available");
});

test("Stage-2 failure while hasBody is false shows Retry download, clears loading banner, and leaves message unread", async (t) => {
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      return {
        success: true,
        data: {
          email: {
            id: payload.emailId,
            accountId: payload.accountId,
            folderId: "INBOX",
            subject: "Failing Fetch",
            from: "Sender <sender@fixture.invalid>",
            to: ["me@fixture.invalid"],
            date: "2026-12-22T08:00:00Z",
            snippet: "Snippet stays visible on failure",
            unread: true,
            bodyComplete: false,
            hasBody: false,
            bodyLoading: true,
            bodyEpoch: 1,
            bodyVersion: 2,
          },
        },
      };
    }
    if (channel === "mail:markRead") {
      return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
    }
    if (channel === "mail:listFolders") {
      return { success: true, data: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.emails = [{
      id: "msg-fail-1",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Failing Fetch",
      from: "Sender <sender@fixture.invalid>",
      to: ["me@fixture.invalid"],
      date: "2026-12-22T08:00:00Z",
      snippet: "Snippet stays visible on failure",
      unread: true,
      bodyComplete: false,
      hasBody: false,
      bodyEpoch: 1,
      bodyVersion: 1,
    }];
  `);

  await f.ui.run(`openMessage("msg-fail-1", false)`);
  await settle();
  assert.ok(f.get("#reader .reader-body-loading"));
  assert.equal(f.calls.filter((c) => c.channel === "mail:markRead").length, 0);

  f.emit("mail:bodyUpdated", {
    emailId: "msg-fail-1",
    accountId: "acc-1",
    bodyEpoch: 1,
    bodyVersion: 3,
    bodyComplete: false,
    hasBody: false,
    bodyLoading: false,
    bodyWarning: "Message body could not be downloaded.",
  });
  await settle();

  assert.equal(f.get("#reader .reader-body-loading"), null);
  assert.match(f.get("#reader .body")?.textContent || "", /Snippet stays visible on failure/);
  assert.match(f.get("#reader")?.textContent || "", /Message body could not be downloaded/);
  assert.equal(f.get('[data-action="retry-body"]')?.textContent, "Retry download");
  assert.equal(f.calls.filter((c) => c.channel === "mail:markRead").length, 0, "must remain unread on failed first download");
});

test("complete unread row uses cacheOnly fast lane and still marks read; stale incomplete response triggers non-blocking upgrade", async (t) => {
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      if (payload.emailId === "msg-complete-1") {
        return {
          success: true,
          data: {
            email: {
              id: "msg-complete-1",
              accountId: "acc-1",
              folderId: "INBOX",
              subject: "Complete Cached Mail",
              from: "Sender <sender@fixture.invalid>",
              to: ["me@fixture.invalid"],
              date: "2026-12-22T08:00:00Z",
              textBody: "Instant cached body.",
              unread: true,
              bodyComplete: true,
              hasBody: true,
              bodyEpoch: 1,
              bodyVersion: 3,
            },
          },
        };
      }
      if (payload.emailId === "msg-stale-1" && payload.cacheOnly) {
        return {
          success: true,
          data: {
            email: {
              id: "msg-stale-1",
              accountId: "acc-1",
              folderId: "INBOX",
              subject: "Stale List Row",
              from: "Sender <sender@fixture.invalid>",
              to: ["me@fixture.invalid"],
              date: "2026-12-22T08:00:00Z",
              snippet: "Stale preview text",
              unread: true,
              bodyComplete: false,
              hasBody: false,
              bodyEpoch: 1,
              bodyVersion: 2,
            },
          },
        };
      }
      if (payload.emailId === "msg-stale-1" && payload.preferCache) {
        return {
          success: true,
          data: {
            email: {
              id: "msg-stale-1",
              accountId: "acc-1",
              folderId: "INBOX",
              subject: "Stale List Row",
              from: "Sender <sender@fixture.invalid>",
              to: ["me@fixture.invalid"],
              date: "2026-12-22T08:00:00Z",
              textBody: "Upgraded full body after stale cacheOnly.",
              unread: true,
              bodyComplete: true,
              hasBody: true,
              bodyEpoch: 1,
              bodyVersion: 4,
            },
          },
        };
      }
    }
    if (channel === "mail:markRead") {
      return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
    }
    if (channel === "mail:listFolders") {
      return { success: true, data: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.emails = [
      {
        id: "msg-complete-1",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Complete Cached Mail",
        from: "Sender <sender@fixture.invalid>",
        date: "2026-12-22T08:00:00Z",
        unread: true,
        bodyComplete: true,
        hasBody: true,
        bodyEpoch: 1,
        bodyVersion: 3,
      },
      {
        id: "msg-stale-1",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Stale List Row",
        from: "Sender <sender@fixture.invalid>",
        date: "2026-12-22T08:00:00Z",
        snippet: "Stale preview text",
        unread: true,
        bodyComplete: true,
        hasBody: true,
        bodyEpoch: 1,
        bodyVersion: 2,
      },
    ];
  `);

  await f.ui.run(`openMessage("msg-complete-1", false)`);
  await settle();

  const completeOpen = f.calls.find((c) => c.channel === "mail:openEmail" && c.payload.emailId === "msg-complete-1");
  assert.equal(completeOpen.payload.cacheOnly, true, "complete row must route through cacheOnly fast lane");
  assert.equal(f.calls.filter((c) => c.channel === "mail:markRead" && c.payload.emailId === "msg-complete-1").length, 1);

  await f.ui.run(`openMessage("msg-stale-1", false)`);
  await settle();

  const staleCalls = f.calls.filter((c) => c.channel === "mail:openEmail" && c.payload.emailId === "msg-stale-1");
  assert.equal(staleCalls.length, 2, "stale cacheOnly incomplete response must trigger Stage-2 upgrade");
  assert.equal(staleCalls[0].payload.cacheOnly, true);
  assert.equal(staleCalls[1].payload.preferCache, true);
  assert.equal(staleCalls[1].payload.surface, "reader");
  assert.equal(staleCalls[1].payload.includeThread, false);
  assert.match(f.get("#reader .body")?.textContent || "", /Upgraded full body after stale cacheOnly/);
  assert.equal(f.get("#reader .reader-body-loading"), null);
});

test("peekMessage paints known snippet at 0ms without blanking and preserves exact payload keys when known is null", async (t) => {
  const knownGate = deferred();
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      if (payload.emailId === "peek-known") return { success: true, data: await knownGate.promise };
      return {
        success: true,
        data: {
          email: {
            id: payload.emailId,
            accountId: payload.accountId,
            subject: "Unknown Peek",
            textBody: "Loaded unknown body",
            bodyComplete: true,
            bodyEpoch: 1,
            bodyVersion: 1,
          },
        },
      };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.emails = [{
      id: "peek-known",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Peekable Mail",
      from: "Sender <sender@fixture.invalid>",
      snippet: "Immediate peek snippet",
      bodyComplete: false,
      hasBody: false,
      bodyEpoch: 1,
      bodyVersion: 1,
    }];
  `);

  const peekPromise = f.ui.run(`peekMessage("peek-known", false, "acc-1")`);
  assert.equal(f.get("#agent-peek-body > .body-pending"), null);
  assert.match(f.get("#agent-peek-body")?.textContent || "", /Immediate peek snippet/);
  assert.ok(f.get("#agent-peek-body .reader-body-loading"));
  const knownCall = f.calls.find((c) => c.channel === "mail:openEmail" && c.payload.emailId === "peek-known");
  assert.equal(knownCall.payload.preferCache, true);
  assert.equal(knownCall.payload.surface, "peek");

  knownGate.resolve({
    email: {
      id: "peek-known",
      accountId: "acc-1",
      subject: "Peekable Mail",
      textBody: "Complete peek body",
      bodyComplete: true,
      hasBody: true,
      bodyEpoch: 1,
      bodyVersion: 2,
    },
  });
  await peekPromise;
  assert.match(f.get("#agent-peek-body")?.textContent || "", /Complete peek body/);
  assert.equal(f.get("#agent-peek-body .reader-body-loading"), null);

  // Unknown row must not add preferCache or surface keys.
  await f.ui.run(`peekMessage("peek-unknown", false, "acc-1")`);
  const unknownCall = f.calls.find((c) => c.channel === "mail:openEmail" && c.payload.emailId === "peek-unknown");
  assert.deepEqual(unknownCall.payload, {
    emailId: "peek-unknown",
    includeThread: false,
    accountId: "acc-1",
  });
});

test("initializeComposeIdentity backfills inReplyTo, threadId, and references during code===read retry", async (t) => {
  let contextCalls = 0;
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:getComposeContext") {
      contextCalls += 1;
      if (contextCalls === 1) {
        return { success: false, error: { code: "read", message: "Reply headers missing.", status: 0, retryable: false } };
      }
      return {
        success: true,
        data: {
          fromAddress: "me@fixture.invalid",
          fromDisplayName: "Me",
          sendAs: [{ email: "me@fixture.invalid", displayName: "Me" }],
          selfAddresses: ["me@fixture.invalid"],
          replyTo: ["reply@fixture.invalid"],
          seed: {
            references: ["<root@fixture.invalid>", "<legacy-msg@fixture.invalid>"],
          },
        },
      };
    }
    if (channel === "mail:openEmail") {
      return {
        success: true,
        data: {
          email: {
            id: payload.emailId,
            accountId: payload.accountId,
            messageId: "<legacy-msg@fixture.invalid>",
            threadId: "thread-legacy-42",
            bodyComplete: true,
          },
        },
      };
    }
    if (channel === "mail:listSignatures" || channel === "mail:listThreadMessages" || channel === "aiDraftWrite:replySuggestions") {
      return { success: true, data: [] };
    }
    if (channel === "nativeAgent:home:replyTarget") return { success: true, data: null };
    return { success: true, data: null };
  });

  await f.ui.run(`openCompose({
    kind: "reply",
    accountId: "acc-1",
    sourceMessageId: "legacy-1",
    to: "sender@fixture.invalid",
    subject: "Re: Legacy",
    quoteEmail: { id: "legacy-1", accountId: "acc-1", from: "Sender <sender@fixture.invalid>", subject: "Legacy", bodyEpoch: 1 },
  })`);

  assert.equal(f.ui.run("state.composeMeta.inReplyTo"), "<legacy-msg@fixture.invalid>");
  assert.equal(f.ui.run("state.composeMeta.threadId"), "thread-legacy-42");
  assert.deepEqual(clone(f.ui.run("state.composeMeta.references")), ["<root@fixture.invalid>", "<legacy-msg@fixture.invalid>"]);
});

test("list summary with hasBody: true but no snippet or cached text does not paint empty preview before mail:openEmail resolves", async (t) => {
  const openGate = deferred();
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      return { success: true, data: await openGate.promise };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.accounts = [{ id: "acc-1", email: "me@fixture.invalid", bodyEpoch: 1 }];
    state.accountId = "acc-1";
    state.emails = [{
      id: "msg-summary-only",
      accountId: "acc-1",
      folderId: "archive",
      subject: "Native fixture message",
      from: "sender@fixture.invalid",
      date: "2026-01-01T12:00:00Z",
      unread: false,
      hasBody: true,
    }];
    state.email = null;
    renderReader(false);
  `);

  const openPromise = f.ui.run(`openMessage("msg-summary-only", false)`);
  await settle();

  assert.equal(
    f.get('#reader [aria-label="Message body"]'),
    null,
    "must not paint an empty reader body before mail:openEmail resolves"
  );
  assert.equal(f.get("#reader .reader-body-loading"), null);

  openGate.resolve({
    email: {
      id: "msg-summary-only",
      accountId: "acc-1",
      folderId: "archive",
      subject: "Native fixture message",
      from: "sender@fixture.invalid",
      date: "2026-01-01T12:00:00Z",
      unread: false,
      hasBody: true,
      bodyComplete: true,
      textBody: "Synthetic Reader body — 多語 🌱",
    },
  });
  await openPromise;
  await settle();

  assert.match(f.get('#reader [aria-label="Message body"]')?.textContent || "", /Synthetic Reader body — 多語 🌱/);
});

test("Stage-2 failure with epoch-ms bodyVersion does not block subsequent mail:readCachedBody recovery when Rust omits bodyVersion", async (t) => {
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      return {
        success: true,
        data: {
          email: {
            id: payload.emailId,
            accountId: payload.accountId,
            folderId: "INBOX",
            subject: "Recovering Fetch",
            from: "Sender <sender@fixture.invalid>",
            to: ["me@fixture.invalid"],
            date: "2026-12-22T08:00:00Z",
            snippet: "Snippet stays visible until recovery",
            unread: true,
            bodyComplete: false,
            hasBody: false,
            bodyLoading: true,
            bodyEpoch: 1,
          },
        },
      };
    }
    if (channel === "mail:readCachedBody") {
      return {
        success: true,
        data: {
          email: {
            id: payload.emailId,
            accountId: payload.accountId,
            folderId: "INBOX",
            subject: "Recovering Fetch",
            from: "Sender <sender@fixture.invalid>",
            to: ["me@fixture.invalid"],
            date: "2026-12-22T08:00:00Z",
            snippet: "Snippet stays visible until recovery",
            textBody: "Recovered full body after Stage-2 failure.",
            unread: true,
            bodyComplete: true,
            hasBody: true,
            bodyEpoch: 1,
            bodyWarning: "",
          },
        },
      };
    }
    if (channel === "mail:markRead") {
      return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
    }
    if (channel === "mail:listFolders") {
      return { success: true, data: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.emails = [{
      id: "msg-fail-recover-1",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Recovering Fetch",
      from: "Sender <sender@fixture.invalid>",
      to: ["me@fixture.invalid"],
      date: "2026-12-22T08:00:00Z",
      snippet: "Snippet stays visible until recovery",
      unread: true,
      bodyComplete: false,
      hasBody: false,
      bodyEpoch: 1,
    }];
  `);

  await f.ui.run(`openMessage("msg-fail-recover-1", false)`);
  await settle();

  f.emit("mail:bodyUpdated", {
    emailId: "msg-fail-recover-1",
    accountId: "acc-1",
    bodyEpoch: 1,
    bodyVersion: 1797930000000,
    bodyComplete: false,
    hasBody: false,
    bodyLoading: false,
    bodyWarning: "Message body could not be downloaded.",
  });
  await settle();

  assert.match(f.get("#reader")?.textContent || "", /Message body could not be downloaded/);

  f.emit("mail:bodyUpdated", {
    emailId: "msg-fail-recover-1",
    accountId: "acc-1",
    bodyEpoch: 1,
    bodyVersion: 1797930060000,
    bodyComplete: true,
    hasBody: true,
    bodyWarning: "",
  });
  await settle();

  assert.equal(f.calls.filter((c) => c.channel === "mail:readCachedBody").length, 1);
  assert.match(f.get("#reader .body")?.textContent || "", /Recovered full body after Stage-2 failure/);
  assert.equal(f.ui.run("state.email.bodyComplete"), true);
  assert.equal(f.ui.run("state.email.bodyWarning"), "");
  assert.doesNotMatch(f.get("#reader")?.textContent || "", /Message body could not be downloaded/);
});

test("W3-A: uncached openMessage/peekMessage show immediate 0ms spinner, .reader-body-loading includes inline spinner, fastCacheOpen stays zero-flash, and local note is concise", async (t) => {
  const openGate = deferred();
  const fastGate = deferred();
  const peekGate = deferred();
  const f = createFixture(t, async (channel, payload) => {
    if (channel === "mail:openEmail") {
      if (payload.emailId === "msg-uncached-summary") return { success: true, data: await openGate.promise };
      if (payload.emailId === "msg-fast-cache") return { success: true, data: await fastGate.promise };
      if (payload.emailId === "msg-peek-uncached") return { success: true, data: await peekGate.promise };
    }
    return { success: true, data: null };
  });

  f.ui.run(`
    state.emails = [
      {
        id: "msg-uncached-summary",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Uncached Summary",
        from: "Sender <sender@fixture.invalid>",
        date: "2026-12-22T08:00:00Z",
        hasBody: true,
      },
      {
        id: "msg-fast-cache",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Fast Cache Row",
        from: "Sender <sender@fixture.invalid>",
        date: "2026-12-22T08:05:00Z",
        hasBody: true,
        bodyComplete: true,
      },
      {
        id: "msg-peek-uncached",
        accountId: "acc-1",
        folderId: "INBOX",
        subject: "Uncached Peek",
        from: "Sender <sender@fixture.invalid>",
        date: "2026-12-22T08:10:00Z",
        hasBody: false,
        bodyComplete: false,
      },
    ];
  `);

  // 1. Uncached openMessage mounts #reader > .body-pending at 0ms (no 95ms delay)
  const pUncached = f.ui.run(`openMessage("msg-uncached-summary", false)`);
  assert.ok(f.get("#reader > .body-pending .page-busy-spin"), "uncached openMessage must show immediate 0ms spinner");
  openGate.resolve({
    email: {
      id: "msg-uncached-summary",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Uncached Summary",
      from: "Sender <sender@fixture.invalid>",
      snippet: "Cached snippet",
      bodyComplete: false,
      hasBody: false,
      bodyLoading: true,
      bodyEpoch: 1,
    },
  });
  await pUncached;
  // .reader-body-loading preserves Stage-1 snippet and renders centred spinner element
  assert.ok(f.get("#reader .reader-body-loading .reader-body-loading-spin.page-busy-spin"), ".reader-body-loading must include spinner");
  assert.match(f.get("#reader .reader-body-loading")?.textContent || "", /Loading full message/);

  // 2. fastCacheOpen (<1ms cached row) stays zero-flash at 0ms
  const pFast = f.ui.run(`openMessage("msg-fast-cache", false)`);
  assert.equal(f.get("#reader > .body-pending"), null, "fastCacheOpen must not flash .body-pending at 0ms");
  fastGate.resolve({
    email: {
      id: "msg-fast-cache",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Fast Cache Row",
      from: "Sender <sender@fixture.invalid>",
      textBody: "Cached body",
      bodyComplete: true,
      hasBody: true,
      bodyEpoch: 1,
    },
  });
  await pFast;

  // 3. Uncached peekMessage mounts #agent-peek-body > .body-pending at 0ms
  const pPeek = f.ui.run(`peekMessage("msg-peek-uncached", false, "acc-1")`);
  assert.ok(f.get("#agent-peek-body > .body-pending .page-busy-spin"), "uncached peekMessage must show immediate 0ms spinner");
  peekGate.resolve({
    email: {
      id: "msg-peek-uncached",
      accountId: "acc-1",
      folderId: "INBOX",
      subject: "Uncached Peek",
      textBody: "Loaded peek body",
      bodyComplete: true,
      hasBody: true,
      bodyEpoch: 1,
    },
  });
  await pPeek;

  // 4. Local copy reader note is concise
  f.ui.run(`
    state.email = {
      id: "local-1",
      accountId: "__morrow_local__",
      folderId: "local-inbox",
      subject: "Local Copy",
      from: "Sender <sender@fixture.invalid>",
      textBody: "Offline copy",
      bodyComplete: true,
      hasBody: true,
    };
    renderReader(false);
  `);
  assert.equal(f.get("#reader .local-reader-note")?.textContent, "Local copy · Available offline");
});

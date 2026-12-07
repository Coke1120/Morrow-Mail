"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const { EventEmitter } = require("node:events");
const path = require("node:path");
const { Worker } = require("node:worker_threads");
const db = require("../host/mail/db");
const virtual = require("../host/mail/virtual-folders");
const followup = require("../host/mail/sent-followup");
const receipt = require("../host/mail/delivery-receipt");
const { createNotifications } = require("../host/mail/notifications");

const cases = [];
const add = (op, label, request, expected) => cases.push({ label, request: { op, ...request }, expected });

function virtualChecks() {
  const accounts = [
    { id: "a", paths: { trash: ["Deleted", ""], spam: ["Junk"], drafts: ["Drafts"], sent: ["Sent", "Sent copy", "__search__"] } },
    { id: "b", paths: { trash: ["Deleted"] } },
  ];
  const original = { pathsForKey: db.pathsForKey, listAccountRows: db.listAccountRows };
  db.pathsForKey = (id, key) => (accounts.find(account => account.id === id)?.paths[key] || []).map(path => ({ path }));
  db.listAccountRows = () => accounts;
  try {
    for (const query of [
      {}, { folderId: "INBOX", filterUnread: false }, { folderId: virtual.STARRED_ID, category: "other" },
      { folderId: virtual.UNREAD_ID, accountId: "a", filterFlagged: true }, { folderId: virtual.UNREAD_ID, accountId: "missing" },
      { folderId: virtual.UNREAD_ID, aggregateView: "unread", excludeMailboxes: ["overwritten"] },
      { folderId: virtual.UNREAD_ID, accountId: "" },
    ]) {
      add("virtual", JSON.stringify(query), { query, accounts }, virtual.apply(query));
    }
  } finally {
    Object.assign(db, original);
  }
}

function followupChecks() {
  const sentAt = Date.parse("2026-11-01T01:30:00.800-04:00");
  const deadline = Date.parse("2026-11-01T01:30:00-05:00");
  const from = "contact@example.invalid";
  const parent = "<sent@example.invalid>";
  const owner = { id: "a", email: "self@example.invalid", mail_transport: "imap" };
  const own = [owner.email];
  const source = { id: "s", accountId: owner.id, messageId: parent, sentAt, recipient: from, imapLocal: true };
  const ordinary = { kind: "ordinary", from, parent, receivedAt: Math.floor(sentAt / 1000) * 1000, mimeVerified: false };
  const eligible = {
    id: "r", from, inReplyTo: parent, accountId: owner.id, draft: false, role: "inbox", confirmed: true,
    report: false, requiresMimeProof: false, evidence: ordinary,
  };
  for (const [label, candidates, now, covered, imapLocal] of [
    ["before due across DST fall-back", [], deadline - 1, true, true],
    ["equal deadline in UTC", [], Date.parse("2026-11-01T06:30:00Z"), true, true],
    ["missing coverage", [], deadline, false, true],
    ["automatic, sent copy and wrong sender", [
      { ...eligible, evidence: { kind: "automatic" } }, { ...eligible, role: "sentitems" },
      { ...eligible, from: owner.email, evidence: null },
    ], deadline, true, true],
    ["IMAP date floors milliseconds", [eligible], deadline, true, true],
    ["header time retains milliseconds", [eligible], deadline, true, false],
    ["legacy evidence", [{ ...eligible, evidence: null }], deadline, true, true],
    ["require MIME proof", [{ ...eligible, requiresMimeProof: true, evidence: { ...ordinary, receivedAt: sentAt } }], deadline, true, true],
    ["MIME proof accepted", [{ ...eligible, requiresMimeProof: true, evidence: { ...ordinary, mimeVerified: true, receivedAt: sentAt } }], deadline, true, true],
    ["scan capped at 201", Array(201).fill({ ...eligible, confirmed: false }), deadline, true, true],
    ["date upper bound", [], 253402300799999, true, true],
  ]) {
    let clock = sentAt;
    let saved;
    const account = { ...owner, mail_transport: candidates.some(row => row.requiresMimeProof) ? "gmail_api" : "imap", gmail_generation: 77 };
    const sent = {
      id: source.id, account_id: account.id, folder_path: "Sent", uid: imapLocal || account.mail_transport === "gmail_api" ? 0 : 1, uid_validity: 77,
      from_address: account.email, to_json: JSON.stringify([from]), cc_json: "[]", bcc_json: "[]",
      date_iso: new Date(sentAt).toISOString(), date_source: imapLocal ? "local" : "header",
      recipient_headers_json: JSON.stringify({ followupConfirmedRecipient: from }), body_complete: 1, attachments_json: "[]",
    };
    const folders = [{ path: "Sent", well_known: "sentitems" }, { path: "INBOX", well_known: "inbox" }];
    const incoming = candidates.map((row, i) => ({
      id: `r${i}`, account_id: row.accountId, folder_path: row.role === "sentitems" ? "Sent" : "INBOX",
      uid: row.confirmed ? i + 2 : 0, uid_validity: 77, gmail_id: `g${i}`, is_draft: row.draft,
      from_address: row.from, in_reply_to: row.inReplyTo,
      recipient_headers_json: JSON.stringify({ followupReply: row.evidence }),
    }));
    const store = {
      accountById: () => account, sentFollowupSources: () => [sent], messageById: () => sent,
      sentFollowupById: () => saved, allSentFollowups: () => saved ? [saved] : [],
      saveSentFollowup: (account_id, rfc_id, due_at, source_json) => { saved = { account_id, rfc_id, due_at, source_json }; },
      foldersFor: () => folders.map(row => ({ ...row, uid_validity: 77 })),
      folderByPath: (_, path) => ({ ...folders.find(row => row.path === path), uid_validity: 77 }),
      sentFollowupReplies: () => incoming, clearFollowupWithReply: () => { saved = null; },
      gmailMap: (_, id) => ({ local_uid: incoming.find(row => row.gmail_id === id)?.uid, labels_json: '["INBOX"]' }),
      jsonList: JSON.parse,
    };
    const controller = followup.createFollowups({ db: store, selfAddresses: () => own, hasCoverage: () => covered, now: () => clock });
    controller.answer({ action: "save", accountId: account.id, emailId: sent.id, messageId: parent, dueAt: deadline });
    clock = now;
    const changedDeadline = label === "date upper bound" ? 253402300800000 : deadline;
    const reminder = controller.answer({ action: "list" })[0]?.state || "cleared";
    let admissibleDeadline = true;
    try {
      controller.answer({ action: "save", accountId: account.id, emailId: sent.id, messageId: parent,
        expectedDueAt: saved?.due_at ?? null, dueAt: changedDeadline });
    } catch (error) {
      assert.match(error.message, /Choose a future date and time/);
      admissibleDeadline = false;
    }
    const reply = followup.replyState({ ...source, imapLocal }, candidates, own);
    add("followup", label, { source: { ...source, imapLocal }, candidates, own, due_at: deadline, proposed_due_at: changedDeadline, now, covered },
      { reply, reminder, admissibleDeadline });
  }
}

function receiptChecks() {
  const intended = { to: ["A@example.invalid", "B@example.invalid"], cc: ["b@example.invalid"], bcc: ["C@example.invalid"] };
  for (const [label, info] of [
    ["partial acceptance and unresolved", {
      accepted: ["a@example.invalid", "a@example.invalid"], rejected: ["a@example.invalid", "b@example.invalid", "D@example.invalid"],
      rejectedErrors: [{ recipient: "b@example.invalid", responseCode: 550 }],
    }],
    ["empty envelope evidence", {}],
    ["preserve first field", { rejected: ["c@example.invalid", "B@example.invalid"] }],
  ]) {
    const normalized = receipt.fromSmtp(info, "fixture");
    add("receipt", label, { intended, accepted: normalized.accepted, rejected: normalized.rejected, details: normalized.rejectionDetails },
      { retry: receipt.retryRecipients(intended, normalized), summary: receipt.summary(normalized) });
  }
}

function notificationChecks() {
  const start = 1793511000000;
  for (const [label, { enabled = true, supported = true, preview = "hidden", dnd = false,
    single = false, invalidate = false, delay = 2000 } = {}] of [
    ["muted preference", { enabled: false }],
    ["DND reserves without replay", { dnd: true, single: true }],
    ["sanitized and byte-limited preview", { preview: "message", single: true }],
    ["sender fallback", { preview: "sender", single: true }],
    ["multi-account batch"], ["account invalidated before flush", { invalidate: true }],
    ["unsupported native notifications", { supported: false }],
    ["stale by flush time", { single: true, delay: 300001 }],
  ]) {
    let clock = start;
    let timer;
    let reservation = new Map();
    const notices = [], accounts = ["a", "b"].map(id => ({ id, created_at: 1 }));
    const accountFor = id => accounts.find(account => account.id === id);
    const messages = new Map();
    const timestamp = value => value === null ? NaN : value;
    const gate = { enabled, accountCurrent: true, startedAt: start, settingsBoundary: start, accountBoundary: 0, historyBefore: 0, now: start };
    const arrivals = [
      ...(!single ? [{ accountId: "a", messageId: "old", receivedAt: start - 1 },
        { accountId: "a", messageId: "too-new", receivedAt: start + 60001 },
        { accountId: "a", messageId: "future-edge", receivedAt: start + 60000, unread: false },
        { accountId: "a", messageId: "wrong", sameAccount: false },
        { accountId: "a", messageId: "hidden", inbox: false },
        { accountId: "a", messageId: "draft", draft: true },
        { accountId: "a", messageId: "pending", draftPending: true },
        { accountId: "a", messageId: "malformed", identity: "\0header" },
        { accountId: "a", messageId: "missing-date", receivedAt: null }] : []),
      { accountId: "a", messageId: "first", identity: "key", receivedAt: start },
      { accountId: "a", messageId: "duplicate", identity: "key", receivedAt: start },
      ...(!single ? [{ accountId: "b", messageId: "second", identity: "key", receivedAt: start }] : []),
    ].map(row => ({ inbox: true, draft: false, draftPending: false, unread: true, sameAccount: true,
      known: false, receivedAt: start, identity: row.messageId, ...row }));
    for (const row of arrivals) {
      messages.set(row.messageId, {
        id: row.messageId, account_id: row.sameAccount ? row.accountId : "other", folder_path: row.inbox ? "INBOX" : "Archive",
        unread: row.unread, is_draft: row.draft, draft_pending: row.draftPending,
        from_addr: preview === "sender" ? "<hidden>\u202e" : " Sender\u202e  <a@example.invalid>",
        subject: "🙂".repeat(23) + "tail", snippet: "\ufeffFirst\u0085 Second\t<hidden>",
      });
    }
    const store = {
      accountById: accountFor, messageById: id => messages.get(id),
      folderByPath: (_, path) => ({ path, well_known: path === "INBOX" ? "inbox" : "archive" }),
      folderByWellKnown: () => ({ path: "INBOX" }),
      notificationState(id, value) {
        if (value) reservation.set(id, structuredClone(value));
        return structuredClone(reservation.get(id) || {});
      },
    };
    class Native extends EventEmitter {
      static isSupported() { return supported; }
      constructor(options) { super(); notices.push(options); }
      show() { if (!dnd) this.emit("show"); }
      close() {}
    }
    const controller = createNotifications({ store, now: () => clock, preferences: () => ({ enabled, preview }),
      setTimer: fn => { timer = fn; return fn; }, clearTimer: () => { timer = null; } });
    controller.configure({ Notification: Native, platform: "darwin" });
    const reserved = [];
    const batch = [];
    const flushAt = start + delay;
    for (const account of accounts) {
      const rows = arrivals.filter(row => row.accountId === account.id);
      controller.enqueue(account, rows.map(row => ({ ...row, receivedAt: timestamp(row.receivedAt) })));
      const seen = new Set();
      const selected = reservation.get(account.id)?.seen.map(([key]) => key) || [];
      for (const [i, row] of rows.entries()) {
        const digest = createHash("sha256").update(row.identity).digest("hex");
        if (selected[0] !== digest || seen.has(digest)) continue;
        selected.shift();
        seen.add(digest);
        reserved.push(i);
        const message = messages.get(row.messageId);
        batch.push({ account_id: account.id, received_at: row.receivedAt, live: !invalidate || account.id !== "a",
          sender: message.from_addr, subject: message.subject, snippet: message.snippet });
      }
      assert.equal(selected.length, 0);
    }
    if (invalidate) controller.invalidate("a");
    clock = flushAt;
    if (timer) { const flush = timer; timer = null; flush(); }
    if (dnd) {
      assert.equal(notices.length, 1);
      assert.equal(controller.status().state, "ready");
      const row = arrivals.find(row => row.messageId === "first");
      controller.enqueue(accounts[0], [row]);
      assert.equal(timer, null, "DND-suppressed arrivals must not replay");
    }
    controller.stop();
    const selected = batch.findIndex(row => row.live && row.received_at >= flushAt - 300000);
    // The fixture supplies a tied batch in admission order, so the first live row wins.
    add("notify", label, { gate, arrivals: arrivals.filter(row => row.accountId === "a"), batch, flush_at: flushAt, supported, preview },
      { reserved: reserved.slice(0, batch.filter(row => row.account_id === "a").length), notice: notices[0] ? { ...notices[0], selected } : null });
  }
}

async function recipientChecks() {
  const person = (email, name = "") => ({ email: `${email}@example.invalid`, name });
  const rows = [
    { id: "a", accountId: "a", gmailId: "shared", seenAt: 100, people: [person("ada", "Ada 陳"), person("ada", "Duplicate"), person("name")] },
    { id: "b", accountId: "a", seenAt: 200, people: [person("tied", "Later group")] },
    { id: "c", accountId: "a", gmailId: "shared", seenAt: 200, people: [person("ada", "Wrong copy"), person("tied", "Earlier group")] },
    { id: "d", accountId: "b", gmailId: "shared", seenAt: 200, people: [person("ada")] },
    { id: "e", accountId: "a", seenAt: 604800150, people: [person("other")] },
    { id: "draft", accountId: "a", seenAt: 999999999, draft: true, people: [person("private")] },
    ...["_a", "-a", "a", "z", "é", "ä", "陳", "0", "b", "x"].map((email, i) => ({
      id: `extra-${i}`, accountId: "b", seenAt: 0, people: [person(email)],
    })),
  ].map(row => ({ draft: false, ...row }));
  await compareRecipients(rows, ["example.invalid", "tied", "Ada 陳", "Person <A\u0001DA>", " ", "private", "🙂".repeat(101)]);
  const tied = ["a", "ä", "b", "c", "d", "e", "f", "g", "h", "陳", "林", "張"].map((email, i) => ({
    id: `tie-${i}`, accountId: "a", seenAt: 100, draft: false, people: [person(email)],
  }));
  for (const locale of ["zh-HK", "sv-SE"]) {
    await compareRecipients(tied, ["example.invalid"], locale);
  }
}

async function compareRecipients(rows, queries, locale) {
  const worker = new Worker(require.resolve("../host/mail/recipient-suggest-worker"), { workerData: { locale } });
  const resolved = new Intl.Collator(locale).resolvedOptions();
  // Preserve ICU's selected collation even when it is implicit in the locale.
  const rustLocale = resolved.collation === "default" ? resolved.locale
    : new Intl.Locale(resolved.locale, { collation: resolved.collation }).toString();
  const call = (type, data) => new Promise((resolve, reject) => {
    worker.once("message", response => response.error ? reject(new Error(response.error)) : resolve(response.data));
    worker.postMessage({ id: type, type, data });
  });
  try {
    await call("apply", rows.map(row => ({
      id: row.id, account_id: row.accountId, gmail_id: row.gmailId, is_draft: +row.draft, list_sort_ts: row.seenAt,
      to_json: JSON.stringify(row.people.map(({ email, name }) => ({ address: email, name }))),
    })));
    for (const query of queries) {
      add("recipients", `${rustLocale} ${JSON.stringify(query)}`, { rows, query, locale: rustLocale },
        await call("query", query.slice(0, 200)));
    }
  } finally {
    await worker.terminate();
  }
}

async function main() {
  virtualChecks();
  followupChecks();
  receiptChecks();
  notificationChecks();
  await recipientChecks();
  const manifest = path.join(__dirname, "../rust/mailbox-state/Cargo.toml");
  const run = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(cases.map(row => row.request)), encoding: "utf8",
  });
  if (run.error) throw new Error(run.stderr || run.error.message, { cause: run.error });
  assert.equal(run.status, 0, run.stderr);
  const results = JSON.parse(run.stdout);
  assert.equal(results.length, cases.length);
  for (const [i, row] of cases.entries()) assert.deepEqual(results[i], row.expected, `${row.request.op}: ${row.label}`);
  const unit = spawnSync("cargo", ["test", "--locked", "--offline", "--manifest-path", manifest, "--lib", "ipc::tests"], {
    encoding: "utf8",
  });
  if (unit.error) throw new Error(unit.stderr || unit.error.message, { cause: unit.error });
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  console.log(`Rust mailbox-state matches Node for ${cases.length} scenarios.`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });

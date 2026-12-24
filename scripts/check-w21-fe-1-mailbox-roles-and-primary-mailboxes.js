"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const roles = require("../shared/mailbox-roles");
const primary = require("../shared/primary-mailboxes");

function loadBrowserGlobals() {
  const ctx = vm.createContext({ window: {}, globalThis: {} });
  ctx.window = ctx;
  ctx.globalThis = ctx;
  for (const rel of ["../shared/mailbox-roles.js", "../shared/primary-mailboxes.js"]) {
    const code = fs.readFileSync(path.join(__dirname, rel), "utf8").replace(/\r?\n/g, "\n");
    vm.runInContext(code, ctx, { filename: rel.replace("../", "") });
  }
  return { roles: ctx.morrowMailboxRoles, primary: ctx.morrowPrimaryMailboxes };
}

test("mailbox-roles: case/whitespace isGmailAllPath and isAllMail with non-blank fallback", () => {
  assert.strictEqual(roles.isGmailAllPath(" [gmail]/all mail "), true);
  assert.strictEqual(roles.isGmailAllPath("\t[GOOGLE MAIL]/ALL MAIL\n"), true);
  assert.strictEqual(roles.isGmailAllPath(null), false);
  assert.strictEqual(roles.isGmailAllPath("INBOX"), false);

  assert.strictEqual(roles.isAllMail({ wellKnownName: "ALL", path: "Archive" }), true);
  assert.strictEqual(roles.isAllMail({ wellKnownName: "   ", well_known: " all ", path: "Archive" }), true);
  assert.strictEqual(roles.isAllMail({ wellKnown: " All ", path: "Archive" }), true);
  assert.strictEqual(roles.isAllMail({ path: "   ", id: " [gmail]/all mail " }), true);
  assert.strictEqual(roles.isAllMail(null), false);
  assert.strictEqual(roles.isAllMail("all"), false);
});

test("mailbox-roles: allMailLabel avoids blank short-circuit and falls back cleanly", () => {
  assert.strictEqual(roles.allMailLabel({ path: "[Gmail]/All Mail", name: "   " }), "All Mail");
  assert.strictEqual(roles.allMailLabel({ path: "[Gmail]/All Mail", name: "   ", label: " [gmail]/all mail " }), "All Mail");
  assert.strictEqual(roles.allMailLabel({ path: "[Gmail]/All Mail", name: "   ", label: " Tous les messages " }), "Tous les messages");
  assert.strictEqual(roles.allMailLabel({ path: "Custom", name: "   ", label: "Custom Label" }), "Custom Label");
  assert.strictEqual(roles.allMailLabel({ path: "Custom", name: "   ", label: "   " }), "");
  assert.strictEqual(roles.allMailLabel(null), "");
});

test("primary-mailboxes: isGmailAccount, case/whitespace role selection, and ID/path sanitization", () => {
  assert.strictEqual(primary.isGmailAccount({ id: "g1", platform: " gmail " }), true);
  assert.strictEqual(primary.isGmailAccount({ id: "g1", imapSmtpProfile: "   ", profile: " Gmail " }), true);
  assert.strictEqual(primary.isGmailAccount(null), false);
  assert.strictEqual(primary.isGmailAccount([]), false);

  assert.deepStrictEqual(
    primary.primaryMailbox(
      { id: " g1 ", platform: "Gmail" },
      [
        { id: " All ", wellKnownName: "   ", well_known: " ALL " },
        { id: "Inbox", wellKnownName: "INBOX" },
      ]
    ),
    { accountId: "g1", path: "All", role: "all" }
  );

  assert.deepStrictEqual(
    primary.primaryMailbox(
      { id: 42, platform: "imap" },
      [{ path: "   ", id: " f1 ", wellKnownName: " Inbox " }]
    ),
    { accountId: "42", path: "f1", role: "inbox" }
  );

  assert.strictEqual(primary.primaryMailbox({ id: "   " }, [{ id: "INBOX" }]), null);
  assert.strictEqual(primary.primaryMailbox({ id: "a1\u0000" }, [{ id: "INBOX" }]), null);
  assert.strictEqual(primary.primaryMailbox({ id: "a1\n" }, [{ id: "INBOX" }]), null);
  assert.strictEqual(primary.primaryMailbox({ id: "a1\u007f" }, [{ id: "INBOX" }]), null);
  assert.strictEqual(primary.primaryMailbox({ id: "a1" }, [{ id: "   ", wellKnownName: "inbox" }]), null);
  assert.strictEqual(primary.primaryMailbox({ id: "a1" }, [{ path: "INBOX\r\n", wellKnownName: "inbox" }]), null);
});

test("primary-mailboxes: primaryMailboxes guards null/invalid accounts before invoking foldersOf", () => {
  const seen = [];
  const rows = primary.primaryMailboxes(
    [
      null,
      undefined,
      [],
      { id: "   ", folders: [{ id: "INBOX" }] },
      { id: "bad\u001f", folders: [{ id: "INBOX" }] },
      { id: "a1", folders: [{ id: "INBOX", wellKnownName: "INBOX" }] },
    ],
    (account) => {
      seen.push(account.id);
      return account.folders;
    }
  );
  assert.deepStrictEqual(seen, ["a1"]);
  assert.deepStrictEqual(rows, [{ accountId: "a1", path: "INBOX", role: "inbox" }]);
});

test("primary-mailboxes: sumUnread rejects negative sentinels, booleans, and blank strings", () => {
  assert.strictEqual(
    primary.sumUnread(
      [{ id: "a1", cachedPrimaryUnreadCount: -1 }],
      () => [{ id: "INBOX", wellKnownName: "inbox", unreadCount: 5 }]
    ),
    5
  );
  assert.strictEqual(
    primary.sumUnread(
      [{ id: "a1", cachedPrimaryUnreadCount: 0 }],
      () => [{ id: "INBOX", wellKnownName: "inbox", unreadCount: 5 }]
    ),
    0
  );
  assert.strictEqual(primary.sumUnread([{ id: "a1", unreadCount: true }]), 0);
  assert.strictEqual(
    primary.sumUnread(
      [{ id: "a1" }],
      () => [{ id: "INBOX", wellKnownName: "inbox", unreadCount: "   ", unread: 4 }]
    ),
    4
  );
  assert.strictEqual(
    primary.sumUnread(
      [{ id: "a1" }],
      () => [{ id: "INBOX", wellKnownName: "inbox", unreadCount: -1, unread: " 3 " }]
    ),
    3
  );
  assert.strictEqual(
    primary.sumUnread(
      [{ id: "a1" }],
      () => [{ id: "INBOX", wellKnownName: "inbox", unreadCount: 0, unread: 9 }]
    ),
    0
  );
  let called = 0;
  assert.strictEqual(
    primary.sumUnread([null, []], () => {
      called += 1;
      return [];
    }),
    0
  );
  assert.strictEqual(called, 0);
});

test("browser global parity and CSP/DOM-sink hygiene", () => {
  const browser = loadBrowserGlobals();
  assert.strictEqual(browser.roles.allMailLabel({ path: " [gmail]/all mail ", name: "   " }), "All Mail");
  assert.deepStrictEqual(
    { ...browser.primary.primaryMailbox({ id: "g1", platform: " Gmail " }, [{ path: " [gmail]/all mail " }]) },
    { accountId: "g1", path: "[gmail]/all mail", role: "all" }
  );
  for (const rel of ["../shared/mailbox-roles.js", "../shared/primary-mailboxes.js"]) {
    const src = fs.readFileSync(path.join(__dirname, rel), "utf8").replace(/\r?\n/g, "\n");
    assert.doesNotMatch(src, /\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b|\.\s*style\b/);
  }
});

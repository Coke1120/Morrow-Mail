"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const senderHistory = require("../shared/sender-history");
const recipientSuggest = require("../shared/recipient-suggest");
const pasteApi = require("../renderer/compose-recipient-paste");

test("sender-history: IDN normalization, DNS label validation, escaped quotes, and bare-email spoof guard", () => {
  // Preserve check-boot-path invariants
  assert.strictEqual(senderHistory.isAddrSpec("o'hara@example.com"), false);
  assert.deepStrictEqual(
    senderHistory.senderHeader("PayPal <support@paypal.com> <phish@attacker.com>"),
    { address: "phish@attacker.com", displayName: "PayPal <support@paypal.com>", addresses: ["phish@attacker.com"] },
  );
  assert.deepStrictEqual(
    senderHistory.senderHeader("Ada <ada@example.com> (Team) <real@example.com>"),
    { address: "real@example.com", displayName: "Ada <ada@example.com> (Team)", addresses: ["real@example.com"] },
  );

  // IDN & strict DNS label validation
  assert.strictEqual(senderHistory.isAddrSpec("alice@bücher.example"), true);
  assert.strictEqual(senderHistory.isAddrSpec("user@a..b.com"), false);
  assert.strictEqual(senderHistory.isAddrSpec("user@-bad-.com"), false);
  assert.strictEqual(senderHistory.isAddrSpec("user@example.1"), false);
  assert.strictEqual(senderHistory.isAddrSpec("user@example.xn--p1ai"), true);
  assert.deepStrictEqual(
    senderHistory.senderHeader("Alice <alice@bücher.example>"),
    { address: "alice@bücher.example", displayName: "Alice", addresses: ["alice@bücher.example"] },
  );
  assert.strictEqual(senderHistory.gmailFromQuery("Alice@bücher.example"), 'from:"alice@xn--bcher-kva.example"');
  assert.strictEqual(senderHistory.graphFromFilter("Alice@bücher.example"), "from/emailAddress/address eq 'alice@xn--bcher-kva.example'");
  assert.strictEqual(senderHistory.imapFromNeedle("Alice@bücher.example"), "from:alice@xn--bcher-kva.example");
  assert.strictEqual(senderHistory.headerMatches("Alice <alice@bücher.example>", "alice@xn--bcher-kva.example"), true);
  assert.strictEqual(senderHistory.headerMatches("Alice <alice@xn--bcher-kva.example>", "alice@bücher.example"), true);

  // Escaped quotes preserved in cleanSenderDisplayName
  assert.deepStrictEqual(
    senderHistory.senderHeader('"Bob \\"BJ\\" Jones" <bob@company.com>'),
    { address: "bob@company.com", displayName: 'Bob "BJ" Jones', addresses: ["bob@company.com"] },
  );

  // Unquoted bare-email prefix spoofing blocked
  assert.deepStrictEqual(
    senderHistory.senderHeader("ceo@company.com <attacker@evil.example>"),
    { address: "attacker@evil.example", displayName: "", addresses: ["attacker@evil.example"] },
  );
});

test("sender-history: pageSenderHistory preserves unlisted buffers and defers seenRfc/loser seenIds for overflow rows", () => {
  const otherHits = [];
  for (let i = 0; i < 52; i += 1) {
    otherHits.push({ id: `a-${i}`, listSortTs: 1000 - i, messageId: `<rfc-${i}@example.com>` });
  }
  const page1 = senderHistory.pageSenderHistory({
    preferAccountId: "acc-pref",
    accounts: [
      { accountId: "acc-pref", order: 0, exhausted: false, hits: [] },
      { accountId: "acc-other", order: 1, exhausted: true, hits: otherHits },
    ],
  });
  assert.strictEqual(page1.rows.length, 50);
  assert.strictEqual(page1.resume.seenRfc.includes("rfc-50@example.com"), false);
  assert.strictEqual(page1.resume.seenRfc.includes("rfc-51@example.com"), false);
  assert.strictEqual(page1.resume.seenIds.includes("a-50"), false);
  assert.strictEqual(page1.resume.seenIds.includes("a-51"), false);

  // Page 2: preferAccountId delivers <rfc-51@example.com> and must win over buffered acc-other copy
  const page2Pref = senderHistory.pageSenderHistory({
    preferAccountId: "acc-pref",
    resume: page1.resume,
    accounts: [
      { accountId: "acc-pref", order: 0, exhausted: true, hits: [{ id: "pref-51", listSortTs: 1000 - 51, messageId: "<rfc-51@example.com>" }] },
      { accountId: "acc-other", order: 1, exhausted: true, hits: [] },
    ],
  });
  const row51 = page2Pref.rows.find((row) => row.messageId === "<rfc-51@example.com>");
  assert.ok(row51);
  assert.strictEqual(row51.id, "pref-51");
  assert.strictEqual(row51.accountId, "acc-pref");
  assert.strictEqual(page2Pref.resume.seenIds.includes("a-51"), true);
  assert.strictEqual(page2Pref.resume.seenRfc.includes("rfc-51@example.com"), true);

  // Page 2: caller omits exhausted acc-other; buffered rows must still be drained without data loss
  const page2OnlyActive = senderHistory.pageSenderHistory({
    preferAccountId: "acc-pref",
    resume: page1.resume,
    accounts: [{ accountId: "acc-pref", order: 0, exhausted: true, hits: [] }],
  });
  assert.deepStrictEqual(page2OnlyActive.rows.map((row) => row.id), ["a-50", "a-51"]);
  assert.strictEqual(page2OnlyActive.exhausted, true);
});

test("recipient-suggest: escaped quotes, trailing comments, spoofed prefix, multi-author From, and balanced comments", () => {
  // Spoofed bare-email display name rejected
  const spoofRanked = recipientSuggest.rank([
    { account_id: "a1", id: "m1", list_sort_ts: 100, from_addr: "ceo@company.com <attacker@evil.example>" },
  ]);
  assert.deepStrictEqual(spoofRanked.map((r) => ({ email: r.email, name: r.name })), [
    { email: "attacker@evil.example", name: "" },
  ]);

  // Escaped quote unescaped without double-escaping on applyChoice
  const quoteRanked = recipientSuggest.rank([
    { account_id: "a1", id: "m2", list_sort_ts: 200, from_addr: '"Bob \\"BJ\\" Jones" <bob@company.com>' },
  ]);
  assert.strictEqual(quoteRanked[0].name, 'Bob "BJ" Jones');
  assert.strictEqual(
    recipientSuggest.applyChoice("bob", quoteRanked[0]),
    '"Bob \\"BJ\\" Jones" <bob@company.com>, ',
  );

  // Trailing comment stripped while preserving display name
  const trailingRanked = recipientSuggest.rank([
    { account_id: "a1", id: "m3", list_sort_ts: 300, from_addr: "Alice Smith <alice@company.com> (Engineering)" },
  ]);
  assert.strictEqual(trailingRanked[0].name, "Alice Smith");

  // Multi-author From header indexes all authors
  const multiRanked = recipientSuggest.rank([
    { account_id: "a1", id: "m4", list_sort_ts: 400, from_addr: "Alice <alice@company.com>, Bob <bob@company.com>" },
  ]);
  assert.deepStrictEqual(
    multiRanked.map((r) => ({ email: r.email, name: r.name })),
    [
      { email: "alice@company.com", name: "Alice" },
      { email: "bob@company.com", name: "Bob" },
    ],
  );

  // Pre-angle commented comma does not split mid-comment
  const parsed = pasteApi.parseRecipientTokens("(Doe, Jane) <jane@company.com>, bob@company.com");
  assert.deepStrictEqual(parsed.chips.map((c) => c.email), ["jane@company.com", "bob@company.com"]);
  assert.strictEqual(parsed.remainder, "");

  // Nested trailing comments preserve mailboxEnd; unclosed comment clears mailboxEnd
  const nestedRanges = Array.from(recipientSuggest.recipientRanges(
    "Alice <alice@company.com> (Team (HK)), bob@company.com (Ops (1, 2)), carol@company.com (unclosed",
    { trailingComments: true },
  ));
  assert.strictEqual(nestedRanges.length, 3);
  assert.strictEqual(typeof nestedRanges[0].mailboxEnd, "number");
  assert.strictEqual(typeof nestedRanges[1].mailboxEnd, "number");
  assert.strictEqual(nestedRanges[2].mailboxEnd, undefined);

  const used = Array.from(recipientSuggest.usedAddresses(
    "(Doe, Jane) <jane@company.com>, Alice <alice@company.com> (Team (HK)), typing",
  )).sort();
  assert.deepStrictEqual(used, ["alice@company.com", "jane@company.com"]);
});

test("shared modules obey CSP hygiene (no innerHTML / .style) with CRLF-safe scan", () => {
  for (const rel of ["../shared/sender-history.js", "../shared/recipient-suggest.js"]) {
    const text = fs.readFileSync(path.join(__dirname, rel), "utf8").replace(/\r?\n/g, "\n");
    assert.strictEqual(text.includes("innerHTML"), false, `${rel} must not use innerHTML`);
    assert.strictEqual(/\.\s*style\s*[.=]/.test(text), false, `${rel} must not write element.style`);
  }
});

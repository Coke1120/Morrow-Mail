"use strict";
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const indexHtml = fs.readFileSync(require.resolve("../renderer/index.html"), "utf8").replace(/\r\n/g, "\n");
const reviewSrc = fs.readFileSync(require.resolve("../renderer/compose-recipient-review.js"), "utf8").replace(/\r\n/g, "\n");
const rosterSrc = fs.readFileSync(require.resolve("../renderer/compose-bcc-roster.js"), "utf8").replace(/\r\n/g, "\n");
const policy = require("../shared/compose-policy");
const suggest = require("../shared/recipient-suggest");

function reviewHarness(t) {
  const dom = new JSDOM(indexHtml);
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  const dialog = document.getElementById("compose-preview");
  dialog.open = true;
  window.morrowComposePolicy = policy;
  window.morrowRecipientSuggest = suggest;
  const ctx = vm.createContext({ window, document, URL: globalThis.URL });
  vm.runInContext(reviewSrc, ctx);
  const api = window.morrowComposeRecipientReview;
  const input = document.getElementById("compose-preview-recipient-domains-input");
  const checkBtn = document.getElementById("compose-preview-recipient-domains-check");
  const status = document.getElementById("compose-preview-recipient-domains-status");
  const findings = document.getElementById("compose-preview-recipient-domains-findings");
  const rows = title => {
    const h = [...findings.querySelectorAll("h3")].find(n => n.textContent === title);
    return h ? [...h.nextElementSibling.children].map(n => n.textContent) : [];
  };
  return { api, input, checkBtn, status, findings, rows };
}

function rosterHarness(t, withSuggest = false) {
  const dom = new JSDOM(indexHtml);
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  if (withSuggest) window.morrowRecipientSuggest = suggest;
  const ctx = vm.createContext({ window, document, URL: globalThis.URL });
  vm.runInContext(rosterSrc, ctx);
  let currentPayload = null;
  window.morrowComposeBccRoster.wire(() => currentPayload);
  const input = document.getElementById("compose-preview-bcc-roster-input");
  const checkBtn = document.getElementById("compose-preview-bcc-roster-check");
  const status = document.getElementById("compose-preview-bcc-roster-status");
  const findings = document.getElementById("compose-preview-bcc-roster-findings");
  const compare = (payload, text) => {
    currentPayload = payload;
    input.value = text;
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    checkBtn.click();
  };
  const rows = title => {
    const h = [...findings.querySelectorAll("h3")].find(n => n.textContent === title);
    return h ? [...h.nextElementSibling.children].map(n => n.textContent) : [];
  };
  return { compare, status, findings, rows };
}

test("compose-recipient-review blocks unquoted email-prefix spoofing and allows harmless @ names", t => {
  const h = reviewHarness(t);
  const spoofDraft = { session: 1, payload: { accountId: "a", to: "attacker@evil.example <ally@company.test>", cc: "", bcc: "" } };
  h.api.open(spoofDraft, 1);
  h.input.value = "company.test";
  h.checkBtn.click();
  assert.equal(h.api.canConfirm(spoofDraft), false);
  assert.deepEqual(h.rows("Could not check"), ["To · attacker@evil.example <ally@company.test>"]);

  const safeDraft = { session: 2, payload: { accountId: "a", to: 'Alice @ Corp <alice@company.test>, "Ops @ HQ" <ops@company.test>', cc: "", bcc: "" } };
  h.api.open(safeDraft, 1);
  h.input.value = "company.test";
  h.checkBtn.click();
  assert.equal(h.api.canConfirm(safeDraft), true);
  assert.equal(h.status.textContent, "All recipient domains match the expected domains.");
});

test("compose-recipient-review normalizes IDN domains to Punycode across checks and reply diffs", t => {
  const h = reviewHarness(t);
  const draft = { session: 1, payload: { accountId: "a", to: "user@bücher.example, other@xn--bcher-kva.example", cc: "", bcc: "" } };
  h.api.open(draft, 1);
  h.input.value = "bücher.example";
  h.checkBtn.click();
  assert.equal(h.input.getAttribute("aria-invalid"), null);
  assert.equal(h.api.canConfirm(draft), true);
  assert.equal(h.status.textContent, "All recipient domains match the expected domains.");

  h.input.value = "xn--bcher-kva.example";
  h.checkBtn.click();
  assert.equal(h.api.canConfirm(draft), true);
  assert.deepEqual(h.rows("Could not check"), []);

  h.input.value = "bücher.example:8080";
  h.checkBtn.click();
  assert.equal(h.input.getAttribute("aria-invalid"), "true");
  assert.equal(h.api.canConfirm(draft), false);

  assert.deepEqual(
    Array.from(h.api.diffRecipients({ to: "user@xn--bcher-kva.example", cc: "" }, { to: "user@bücher.example", cc: "" })),
    [],
  );
});

test("compose-recipient-review masks balanced RFC 5322 comments and rejects malformed tokens", t => {
  const h = reviewHarness(t);
  const okDraft = { session: 1, payload: { accountId: "a", to: "(Ops <ops>) <ally@company.test>, ally2@company.test (Team)", cc: "", bcc: "" } };
  h.api.open(okDraft, 1);
  h.input.value = "company.test";
  h.checkBtn.click();
  assert.equal(h.api.canConfirm(okDraft), true);
  assert.equal(h.status.textContent, "All recipient domains match the expected domains.");

  const badDraft = { session: 2, payload: { accountId: "a", to: "(Unclosed <ally@company.test>", cc: "", bcc: "" } };
  h.api.open(badDraft, 1);
  h.input.value = "company.test";
  h.checkBtn.click();
  assert.equal(h.api.canConfirm(badDraft), false);
  assert.deepEqual(h.rows("Could not check"), ["To · (Unclosed <ally@company.test>"]);
});

test("compose-bcc-roster accepts harmless @ names & comments while rejecting spoofed prefixes", t => {
  for (const withSuggest of [false, true]) {
    const h = rosterHarness(t, withSuggest);
    h.compare(
      { to: "", cc: "", bcc: 'Alice @ Corp <alice@company.test>, "Bob @ HQ" <bob@company.test>, (Team) <carol@company.test>' },
      "alice@company.test\nbob@company.test\ncarol@company.test",
    );
    assert.equal(h.status.textContent, "Bcc matches the roster.");
    assert.equal(h.findings.hidden, true);

    h.compare(
      { to: "", cc: "attacker@evil.example <ally@company.test>", bcc: "carol@company.test" },
      "carol@company.test",
    );
    assert.match(h.status.textContent, /^Manual review needed/);
    assert.deepEqual(h.rows("Manual review"), ["Cc recipient 1 could not be read."]);
  }

  const isolated = rosterHarness(t, false);
  isolated.compare(
    { to: "", cc: "", bcc: "Alice (Ops, Team) <alice@company.test>, (Ops <ops>) <bob@company.test>" },
    "alice@company.test\nbob@company.test",
  );
  assert.equal(isolated.status.textContent, "Bcc matches the roster.");
  assert.equal(isolated.findings.hidden, true);
});

test("CSP hygiene: zero innerHTML and zero inline .style writes in W15-FE-1 renderer modules", () => {
  for (const src of [reviewSrc, rosterSrc]) {
    assert.doesNotMatch(src, /\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b/);
    assert.doesNotMatch(src, /\.style\b/);
  }
});

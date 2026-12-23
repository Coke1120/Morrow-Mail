// Regression checks for Wave 16 FE-1:
// 1. spam-block.js: balanced RFC 5322 comments, unquoted spoofing fail-closed, snake_case sender fields, self-block alias comments
// 2. reader-links.js: trimmed ASCII href whitespace, %20-spaced multi-recipient mailto:, IDN domains (preserving local-part case), empty query
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const readLf = rel => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r\n/g, "\n");
const spamBlockSrc = readLf("renderer/spam-block.js");
const readerLinksSrc = readLf("renderer/reader-links.js");
const composePolicySrc = readLf("shared/compose-policy.js");
const tick = () => new Promise(resolve => setTimeout(resolve, 10));

function loadSpamBlock() {
  const ctx = vm.createContext({ globalThis: {} });
  ctx.window = ctx;
  vm.runInContext(spamBlockSrc, ctx);
  return ctx.morrowSpamBlock;
}

function setupReaderLinks(t, hrefs) {
  const dom = new JSDOM(
    '<!doctype html><html><body><div id="controls"></div><div id="body"></div></body></html>',
    { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true },
  );
  const { window } = dom;
  const { document } = window;
  t.after(() => window.close());
  window.HTMLDialogElement.prototype.showModal = function () { this.open = true; this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.removeAttribute("open");
    this.dispatchEvent(new window.Event("close"));
  };
  const seeds = [];
  const webLinks = [];
  window.morrow = {
    async openComposeWindow(seed) { seeds.push(JSON.parse(JSON.stringify(seed))); return { ok: true }; },
    async invoke(channel, { url }) {
      assert.equal(channel, "reader:openExternalLink");
      if (/^\s|\s$/.test(url)) throw new Error("External URL must be non-empty without surrounding whitespace");
      webLinks.push(url);
      return true;
    },
  };
  const ctx = dom.getInternalVMContext();
  vm.runInContext(composePolicySrc, ctx);
  vm.runInContext(readerLinksSrc, ctx);
  const body = document.getElementById("body");
  const controls = document.getElementById("controls");
  const links = hrefs.map((href, idx) => {
    const a = document.createElement("a");
    a.setAttribute("href", href);
    a.target = "_blank";
    a.textContent = `Link ${idx + 1}`;
    a.getClientRects = () => [{ left: 0, top: 0, right: 80, bottom: 16, width: 80, height: 16 }];
    body.append(a);
    return a;
  });
  window.morrowReaderLinks.mount(body, () => true, controls);
  return { window, document, controls, links, seeds, webLinks };
}

test("spam-block: strips balanced RFC 5322 comments, checks snake_case sender fields, and keeps spoofing/malformed fail-closed", () => {
  const api = loadSpamBlock();
  const valid = [
    ["scammer@evil.example (Promo)", "scammer@evil.example"],
    ['"Promo" <scammer@evil.example> (Mailer)', "scammer@evil.example"],
    ["(Ops, Team <1>) <scammer@evil.example>", "scammer@evil.example"],
    ["(Outer (Nested \\) \\\\ comment)) scammer@evil.example", "scammer@evil.example"],
    ['"Alice (Ops)" (Team) <scammer@evil.example>', "scammer@evil.example"],
    ['"CEO \\"ceo@example.com\\"" (Alert) <scammer@evil.example>', "scammer@evil.example"],
  ];
  for (const [raw, expected] of valid) {
    assert.equal(api.normalizeBareEmail(raw), expected, `expected accept: ${raw}`);
  }

  const invalid = [
    "ceo@example.com <scammer@evil.com>",
    "ceo@example.com (Work) <scammer@evil.com>",
    "(unclosed <scammer@evil.example>",
    "scammer@evil.example )",
    "(nested (unclosed) scammer@evil.example",
    "(trailing escape \\",
    '"unclosed quote <scammer@evil.example>',
    '"trailing escape \\',
    '"Promo" <scammer@evil.example> (Mailer) extra',
    "scammer(inner)@evil.example",
  ];
  for (const raw of invalid) {
    assert.equal(api.normalizeBareEmail(raw), "", `expected reject: ${raw}`);
  }

  assert.equal(api.extractSenderAddress({ from_addr: "scammer@evil.example" }), "scammer@evil.example");
  assert.equal(api.extractSenderAddress({ from_address: "Ops (Team) <scammer@evil.example>" }), "scammer@evil.example");
  assert.equal(
    api.extractSenderAddress({ fromAddress: "", from_address: "first@evil.example", from: "second@evil.example", from_addr: "third@evil.example" }),
    "first@evil.example",
  );
  assert.equal(
    api.isSelfBlock("me@company.com", [{ email: "primary@company.com", aliases: ["me@company.com (Work)"] }]),
    true,
  );
  assert.equal(
    api.isSelfBlock("me@company.com (Personal)", [{ email: "me@company.com" }]),
    true,
  );
});

test("reader-links: trims ASCII href whitespace, supports %20 multi-recipient, IDN domains, and empty query while keeping strict rejects", async t => {
  const f = setupReaderLinks(t, [
    "  https://example.com/trimmed \t",
    " mailto:Sales+HK@example.com,%20bob@example.com ",
    "mailto:user@bücher.example",
    "mailto:Sales+HK@%C3%BCcher.example",
    "mailto:alice@example.com?",
    "mailto:alice@example.com?subject=Hi&&body=No",
    "mailto:alice @example.com",
    "mailto:alice@example.com?subject=bad%0D%0Aline",
    "mailto:alice@example.com?body=bad%E2%80%AEbidi",
    "mailto:alice@example.com?body=bad%E2%80%A8sep",
    "mailto:user@bücher.example/evil",
    "mailto:alice@example.com,",
  ]);

  // Body click on whitespace-padded mailto: link must be intercepted by onBodyLink
  const clickEvt = new f.window.MouseEvent("click", { bubbles: true, cancelable: true });
  f.links[1].dispatchEvent(clickEvt);
  assert.equal(clickEvt.defaultPrevented, true, "whitespace-padded mailto body click should be prevented");
  await tick();
  assert.deepEqual(f.seeds[0], { kind: "new", to: "Sales+HK@example.com, bob@example.com" });

  // Open Links dialog and test Open buttons
  f.controls.querySelector(".reader-links-trigger").click();
  const dialog = f.document.getElementById("reader-links-dialog");
  assert.ok(dialog && dialog.open);
  const status = dialog.querySelector('[role="status"]');
  const codes = [...dialog.querySelectorAll("li code")].map(n => n.textContent);
  assert.equal(codes[0], "https://example.com/trimmed");
  assert.equal(codes[1], "mailto:Sales+HK@example.com,%20bob@example.com");

  const open = n => dialog.querySelector(`[aria-label="Open link ${n}"]`).click();

  open(1); await tick();
  assert.deepEqual(f.webLinks, ["https://example.com/trimmed"]);
  assert.equal(status.textContent, "");

  open(3); await tick();
  assert.deepEqual(f.seeds[1], { kind: "new", to: "user@xn--bcher-kva.example" });
  assert.equal(status.textContent, "");

  open(4); await tick();
  assert.deepEqual(f.seeds[2], { kind: "new", to: "Sales+HK@xn--cher-zra.example" });
  assert.equal(status.textContent, "");

  open(5); await tick();
  assert.deepEqual(f.seeds[3], { kind: "new", to: "alice@example.com" });
  assert.equal(status.textContent, "");

  // Negative controls: &&, internal space, CRLF/Cc, Cf, U+2028, bad IDN, trailing comma
  for (const idx of [6, 7, 8, 9, 10, 11, 12]) {
    open(idx); await tick();
    assert.match(status.textContent, /Invalid email link/, `link ${idx} must be rejected`);
  }
  assert.equal(f.seeds.length, 4);
  f.window.morrowReaderLinks.clear();
});

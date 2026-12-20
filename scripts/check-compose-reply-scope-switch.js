// Render the real compose and Features surfaces with synthetic IPC only.
const { test, before, after } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
const root = path.resolve(__dirname, "..");
const origin = "http://morrow.fixture.invalid";
const types = { ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".html": "text/html" };
let browser;

before(async () => {
  generateFeatureCatalog();
  browser = await chromium.launch({ executablePath: process.env.MORROW_CHROMIUM });
});
after(() => browser?.close());

async function fixture(t) {
  const page = await browser.newPage({ reducedMotion: "reduce", viewport: { width: 860, height: 820 } });
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  t.after(async () => {
    await page.close();
    assert.deepEqual(errors, []);
  });
  await page.route("**/*", async route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) {
      errors.push("Unexpected request " + url.origin);
      return route.abort();
    }
    const file = path.resolve(root, "." + url.pathname);
    if (!file.startsWith(root + path.sep) || !fs.existsSync(file)) return route.fulfill({ status: 404 });
    const body = fs.readFileSync(file);
    await route.fulfill({
      contentType: types[path.extname(file)] || "application/octet-stream",
      body: url.pathname === "/renderer/app.js" ? body.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "") : body,
    });
  });
  await page.addInitScript(() => {
    window.morrow = {
      on() { return () => {}; },
      async invoke(channel, params) {
        return { success: true, data: await window.fixtureInvoke(channel, params) };
      },
    };
  });
  await page.goto(origin + "/renderer/index.html");
  await page.evaluate(() => {
    const accounts = [
      { id: "a", email: "me@fixture.invalid", platform: "imap", bodyEpoch: 3, sendAs: [
        { email: "me@fixture.invalid" }, { email: "alias@fixture.invalid" }, { email: "me@other.invalid" },
      ] },
      { id: "b", email: "second@fixture.invalid", platform: "imap", bodyEpoch: 1, sendAs: [{ email: "second@fixture.invalid" }] },
    ];
    const source = {
      id: "source", accountId: "a", bodyEpoch: 3, subject: "Event", messageId: "<original@fixture.invalid>", threadId: "thread",
      from: "Organizer <sender@fixture.invalid>", replyTo: ["Reply Desk <reply@fixture.invalid>"],
      to: ["alias@fixture.invalid", "group@fixture.invalid"], cc: ["team@fixture.invalid", "private@fixture.invalid"],
      hasBody: true, textBody: "Original event details.",
    };
    const settings = { ccByDomain: {
      "fixture.invalid": ["policy@fixture.invalid", "private@fixture.invalid", "alias@fixture.invalid"],
      "other.invalid": ["other-policy@fixture.invalid"],
    } };
    state.accounts = accounts;
    state.accountId = "a";
    state.prefs.aiWriteAutoOpenOnReply = false;
    window.scopeCalls = [];
    window.replyOverride = null;
    window.fixtureInvoke = async (channel, params) => {
      if (channel === "mail:listThreadMessages" || channel === "mail:listSignatures") return [];
      if (channel === "nativeAgent:home:replyTarget") return null;
      if (channel !== "mail:getComposeContext") throw new Error("Unexpected IPC " + channel);
      scopeCalls.push(params);
      const account = accounts.find(item => item.id === params.accountId);
      const { fromAddress = account.sendAs[1]?.email || account.email, kind } = params;
      const selfAddresses = account.sendAs.map(item => item.email);
      const defaults = window.morrowComposePolicy.recipientDefaults(fromAddress, account, settings, kind);
      const context = {
        fromAddress, sendAs: account.sendAs, selfAddresses, settings, defaultCc: defaults.cc, defaultBcc: [],
        replyTo: source.replyTo, seed: {
          ...replyParties(source, selfAddresses, kind === "all"),
          references: [" <ancestor@fixture.invalid> ", "", "   ", "<bad@fixture.invalid>\r\nX-Test: injected", "<bad\x7f@fixture.invalid>", source.messageId],
        },
      };
      return replyOverride ? replyOverride(context) : context;
    };
    window.openReply = (extra = {}) => openCompose({
      ...composeSeed(source, "reply", source.to[0]), bcc: "private@fixture.invalid", ...extra,
    });
    window.readRecipients = () => ["to", "cc", "bcc"].map(field => $("compose-" + field).value);
    wire();
  });
  const get = id => page.locator("#" + id);
  return { page, get, toggle: get("compose-reply-scope-toggle"), preview: get("compose-reply-scope-preview"),
    apply: get("compose-reply-scope-apply"), cancel: get("compose-reply-scope-cancel"), diff: get("compose-reply-scope-diff-list") };
}

test("rendered round trip preserves authored content and reanchors Preview Send", async t => {
  const { page, get, toggle, preview, apply, diff } = await fixture(t);
  await page.evaluate(() => openReply());
  const preserved = () => page.evaluate(() => ({
    html: $("compose-editor").innerHTML, body: $("compose-body").value,
    signatureText: state.signatureText, signatureHtml: state.signatureHtml, quote: state.composeQuote.text,
    attachments: state.composeAttachments, bcc: $("compose-bcc").value, bccEntry: $("compose-bcc-entry").value,
    inReplyTo: state.composeMeta.inReplyTo, threadId: state.composeMeta.threadId,
    references: composePayload(composeAccount()).references,
  }));
  await page.evaluate(() => {
    $("compose-editor").insertAdjacentHTML("afterbegin", "<p>Please <strong>confirm</strong>.</p>");
    syncComposePlainFromEditor();
    commitComposeSignature("", "Fixture signature", "<b>Fixture signature</b>");
    state.composeAttachments = [{ filename: "agenda.pdf", storageUrl: "local:agenda", size: 42 }];
  });
  const initial = await page.evaluate(() => readRecipients());
  const authored = await preserved();
  assert.match(initial[0], /reply@fixture\.invalid/);
  assert.equal(initial[1], "policy@fixture.invalid");
  assert.match(authored.html, /<strong>confirm<\/strong>/);
  assert.match(authored.html, /data-compose-signature/);
  assert.equal(authored.inReplyTo, "<original@fixture.invalid>");
  assert.equal(authored.references, "<ancestor@fixture.invalid> <original@fixture.invalid>");
  await page.evaluate(() => {
    replyOverride = context => ({
      ...context,
      seed: { ...context.seed, cc: context.seed.cc.replace("private@fixture.invalid", "Doe, Jane <private@fixture.invalid>") },
    });
  });
  await toggle.press("Enter");
  await preview.waitFor();
  assert.deepEqual(await diff.locator("li").allTextContents(), [
    "Added · Cc · group@fixture.invalid", "Added · Cc · team@fixture.invalid",
  ]);
  assert.deepEqual(await page.evaluate(() => readRecipients()), initial);
  assert.deepEqual(await page.evaluate(() => scopeCalls.at(-1)), {
    accountId: "a", sourceMessageId: "source", kind: "all", fromAddress: "alias@fixture.invalid",
  });
  await apply.click();
  assert.equal(await toggle.textContent(), "Switch to Reply");
  assert.equal(await get("compose-cc-chips").getByRole("listitem").count(), 3);
  assert.doesNotMatch(await get("compose-cc").inputValue(), /Doe|private@fixture\.invalid/);
  assert.deepEqual(await preserved(), authored);
  await page.evaluate(() => openComposePreview(null));
  assert.equal(await get("compose-preview-recipient-changes").isHidden(), true);
  await get("compose-preview-cancel").click();
  await toggle.click();
  await preview.waitFor();
  assert.deepEqual(await diff.locator("li").allTextContents(), [
    "Removed · Cc · group@fixture.invalid", "Removed · Cc · team@fixture.invalid",
  ]);
  await apply.click();
  assert.deepEqual(await page.evaluate(() => readRecipients()), initial);
  assert.deepEqual(await preserved(), authored);
  assert.deepEqual(await page.evaluate(() => [state.composeInputVersions.to, state.composeInputVersions.cc, state.composeIdentity.seeds.cc.locked]), [0, 0, false]);
  assert.deepEqual(await page.evaluate(() => window.morrowComposeRecipientReview.diffRecipients(
    { to: "moved@fixture.invalid" }, { cc: "moved@fixture.invalid" },
  )), ["Moved · To → Cc · moved@fixture.invalid"]);
  await get("compose-from").selectOption("me@other.invalid");
  assert.equal(await get("compose-cc").inputValue(), "other-policy@fixture.invalid");
});

test("zero-diff switch supports Cancel and Escape, and prompts before discarding an applied mode", async t => {
  const { page, get, toggle, preview, cancel, apply } = await fixture(t);
  await page.evaluate(async () => {
    replyOverride = context => ({ ...context, seed: { ...context.seed, cc: "" } });
    await openReply({ subject: "" });
  });
  const current = await page.evaluate(() => readRecipients());
  await toggle.click();
  await preview.waitFor();
  assert.match(await preview.innerText(), /To and Cc already match Reply All/);
  await cancel.click();
  assert.equal(await preview.isHidden(), true);
  // The recipient dropdown's Escape can stop bubbling before the compose cancel event.
  await page.evaluate(() => { recipientSuggestEscape = true; });
  await toggle.click();
  await preview.waitFor();
  await page.keyboard.press("Escape");
  assert.equal(await preview.isHidden(), true);
  assert.equal(await get("compose-close-review").isHidden(), true);
  assert.equal(await page.evaluate(() => document.activeElement.id), "compose-reply-scope-toggle");
  await toggle.click();
  await preview.waitFor();
  await page.evaluate(() => openComposePreview(null));
  assert.equal(await preview.isHidden(), true);
  await page.keyboard.press("Escape");
  await get("compose-preview").waitFor({ state: "hidden" });
  assert.equal(await get("compose").isVisible(), true);
  await toggle.click();
  await preview.waitFor();
  await apply.click();
  assert.equal(await get("compose-title").textContent(), "Reply All");
  assert.deepEqual(await page.evaluate(() => readRecipients()), current);
  await page.keyboard.press("Escape");
  await get("compose-close-review").waitFor();
  await get("draft-close-keep").click();
  assert.equal(await get("compose").isVisible(), true);
  assert.equal(await toggle.textContent(), "Switch to Reply");
});

test("manual To/Cc signals refuse overwrite and an input event dismisses the preview", async t => {
  const { page, get, toggle, preview } = await fixture(t);
  await page.evaluate(() => openReply());
  const cases = [
    ["state.composeInputVersions.to = 1", "state.composeInputVersions.to = 0"],
    ["state.composeInputVersions.cc = 1", "state.composeInputVersions.cc = 0"],
    ["state.composeIdentity.seeds.cc.locked = true", "state.composeIdentity.seeds.cc.locked = false"],
    ['$("compose-to-entry").value = "pending"', '$("compose-to-entry").value = ""'],
    ['$("compose-cc-entry").value = "pending"', '$("compose-cc-entry").value = ""'],
  ];
  for (const [edit, reset] of cases) {
    await page.evaluate(edit);
    await toggle.click();
    assert.match(await get("compose-status").innerText(), /edited manually/);
    assert.equal(await preview.isHidden(), true);
    await page.evaluate(reset);
  }
  assert.equal(await page.evaluate(() => scopeCalls.length), 1);
  await toggle.click();
  await preview.waitFor();
  await get("compose-cc-entry").fill("unfinished address");
  assert.equal(await preview.isHidden(), true);
  assert.match(await get("compose-cc-entry").inputValue(), /unfinished address/);
  await toggle.click();
  assert.match(await get("compose-status").innerText(), /edited manually/);
});

test("pending hydration and stale account, session, From or Bcc cannot apply a switch", async t => {
  const { page, get, toggle, preview, apply } = await fixture(t);
  await page.evaluate(() => {
    replyOverride = context => new Promise(resolve => { window.release = () => resolve(context); });
    window.opening = openReply();
  });
  await get("compose").waitFor();
  assert.equal(await toggle.isDisabled(), true);
  await page.evaluate(() => {
    const editor = $("compose-editor");
    editor.insertAdjacentText("afterbegin", "While loading");
    editor.dispatchEvent(new Event("input", { bubbles: true }));
    syncComposePlainFromEditor();
  });
  await page.evaluate(async () => { release(); await opening; replyOverride = null; });
  assert.equal(await toggle.isEnabled(), true);
  assert.match(await get("compose-editor").innerText(), /While loading/);

  // Invalidate both a pending host reply and a fully displayed preview.
  await page.evaluate(() => {
    replyOverride = context => new Promise(resolve => { window.release = () => resolve(context); });
  });
  await toggle.click();
  await get("compose-from").selectOption("me@other.invalid");
  await page.evaluate(() => { release(); replyOverride = null; });
  assert.equal(await preview.isHidden(), true);
  for (const mutate of [
    'composeAccount().bodyEpoch++',
    'state.composeSession++',
    'state.composeMeta.accountId = "b"',
    '$("compose-bcc").value = "new-private@fixture.invalid"',
    '$("compose-bcc-entry").value = "pending-private"',
  ]) {
    await toggle.click();
    await preview.waitFor();
    const previousToCc = (await page.evaluate(() => readRecipients())).slice(0, 2);
    await page.evaluate(mutate);
    await apply.click();
    assert.equal(await preview.isHidden(), true);
    assert.deepEqual((await page.evaluate(() => readRecipients())).slice(0, 2), previousToCc);
    assert.equal(await toggle.textContent(), "Switch to Reply All");
    await page.evaluate(() => { state.composeMeta.accountId = "a"; });
  }
  await toggle.click();
  await preview.waitFor();
  await get("compose-from").selectOption("second@fixture.invalid");
  await toggle.waitFor({ state: "hidden" });
  assert.equal(await preview.isHidden(), true);
  assert.equal(await page.evaluate(() => state.composeMeta.sourceMessageId), "");
});

test("missing source safely refuses and the Features tab renders the scope switch claim", async t => {
  const { page, get, toggle, preview } = await fixture(t);
  await page.evaluate(() => openReply());
  const initial = await page.evaluate(() => readRecipients());
  await page.evaluate(() => { replyOverride = () => { throw new Error("Source removed"); }; });
  await toggle.click();
  await get("compose-status").getByText("Original message recipients are no longer available. Current recipients were kept.").waitFor();
  assert.equal(await preview.isHidden(), true);
  assert.deepEqual(await page.evaluate(() => readRecipients()), initial);
  await page.evaluate(async () => { await requestComposeClose(); showFeatures(); });
  const title = get("features-catalog").getByRole("heading", { name: "Switch between Reply and Reply All in a draft" });
  await title.waitFor();
  assert.match(await title.locator("..").innerText(), /cancel to keep the current recipients/);
});

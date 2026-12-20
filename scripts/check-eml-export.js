// Exercise the real controller and menus with a synthetic mailbox and native-dialog replies.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const feature = require("../renderer/features/900-eml-export.json");
const tick = () => new Promise(resolve => setImmediate(resolve));
const messages = [{ accountId: "gmail-synthetic", id: "g" }, { accountId: "__morrow_local__", id: "l" }, { accountId: "imap-synthetic", id: "i" }];

function fixture(t, handler) {
  const { window } = new JSDOM(fs.readFileSync(require.resolve("../renderer/index.html"), "utf8"), { url: "https://fixture.invalid" });
  t.after(() => window.close());
  const { document } = window;
  window.HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () { this.removeAttribute("open"); this.dispatchEvent(new window.Event("close")); };
  window.morrow = {};
  window.morrowFeaturesCatalog = { items: [feature] };
  const ui = renderer({ window, document, navigator: window.navigator, localStorage: window.localStorage });
  const calls = [];
  ui.context.fakeCall = async (channel, payload) => {
    assert.equal(channel, "mail:exportLocalMessage");
    calls.push(JSON.parse(JSON.stringify(payload)));
    return handler(payload);
  };
  ui.run("call = fakeCall;");
  vm.runInContext(fs.readFileSync(require.resolve("../renderer/eml-export.js"), "utf8"), ui.context);
  return { window, document, ui, calls, export: window.morrowEmlExport,
    dialog: () => document.getElementById("eml-export-dialog"),
    click(text) {
      const button = [...document.querySelectorAll("#eml-export-dialog button")].find(el => el.textContent === text);
      assert.ok(button, `Missing button ${text}`);
      button.click();
    },
  };
}

function review() {
  return {
    sessionId: "review-fixture",
    items: messages.map(({ accountId, id }, index) => ({
      index, accountId, emailId: id, accountLabel: accountId,
      subject: index ? "Résumé 東京" : "<img src=x onerror=alert(1)>", from: "Sender <sender@fixture.invalid>",
      date: "2026-12-19T12:00:00Z", cachedSize: index ? 200 : null, proposedFilename: "Original.eml",
    })),
  };
}

for (const interruption of ["button", "Escape"]) {
  test(`batch ${interruption} stops after its current message and reveals the saved file`, async t => {
    let finish;
    const f = fixture(t, ({ action }) => {
      if (action === "reviewBatch") return review();
      if (action === "chooseBatchFolder") return { ready: true, directory: "/synthetic" };
      if (action === "exportBatchItem") return new Promise(resolve => { finish = resolve; });
      if (action === "reveal") return { revealed: true };
      assert.fail(action);
    });
    await f.export.openBatchExport(messages, () => {});
    assert.equal(f.dialog().getAttribute("aria-labelledby"), "eml-export-title");
    assert.equal(f.dialog().querySelectorAll("li").length, 3);
    assert.match(f.dialog().textContent, /<img src=x onerror=alert\(1\)>/);
    assert.equal(f.dialog().querySelector("img"), null);
    f.click("Choose folder & export…");
    await tick();
    assert.equal(f.calls.at(-1).action, "exportBatchItem");
    if (interruption === "Escape") {
      const event = new f.window.Event("cancel", { cancelable: true });
      f.dialog().dispatchEvent(event);
      assert.equal(event.defaultPrevented, true);
    } else f.click("Stop after this message");
    assert.equal(f.dialog().open, true);
    finish({ status: "saved", filename: "Original (1).eml", savedLocation: { token: "fixture-token" } });
    await tick();
    assert.match(f.dialog().querySelector('[role="status"]').textContent, /1 saved, 2 skipped/);
    assert.equal(f.dialog().querySelector("progress").value, 1);
    assert.match(f.dialog().textContent, /Saved Original \(1\).eml/);
    f.click("Show in Finder");
    await tick();
    assert.deepEqual(f.calls, [
      { action: "reviewBatch", items: messages.map(({ accountId, id }) => ({ accountId, emailId: id })) },
      { action: "chooseBatchFolder", sessionId: "review-fixture" },
      { action: "exportBatchItem", sessionId: "review-fixture", index: 0 },
      { action: "reveal", token: "fixture-token" },
    ]);
    f.click("Close");
    assert.equal(f.dialog(), null);
  });
}

test("single-save status and select-only reveal are tied to a successful native save", async t => {
  let cancel = true;
  const f = fixture(t, ({ action }) => action === "reveal" ? { revealed: true } : cancel
    ? { cancelled: true } : { saved: true, savedLocation: { token: "single-fixture" } });
  const show = f.document.getElementById("eml-export-show");
  await f.export.saveSingle(messages[0]);
  assert.equal(show.hidden, true);
  cancel = false;
  await f.export.saveSingle(messages[0]);
  assert.equal(f.document.getElementById("status").textContent, "Original message saved as EML.");
  assert.equal(show.hidden, false);
  show.click();
  await tick();
  assert.deepEqual(f.calls.at(-1), { action: "reveal", token: "single-fixture" });
  f.ui.run('showStatus("Another action completed.");');
  assert.equal(show.hidden, true);
});

test("changed selections and cancelled folders never send an export item", async t => {
  const f = fixture(t, ({ action }) => action === "reviewBatch" ? review() : { cancelled: true });
  let current = true;
  await f.export.openBatchExport(messages, () => { if (!current) throw new Error("Selection changed."); });
  f.click("Choose folder & export…");
  await tick();
  current = false;
  f.click("Choose folder & export…");
  await tick();
  assert.deepEqual(f.calls.map(call => call.action), ["reviewBatch", "chooseBatchFolder"]);
  assert.match(f.dialog().textContent, /Selection changed/);
});

test("Features and related help render the shipped export actions", t => {
  const f = fixture(t, () => assert.fail("Unexpected IPC"));
  f.ui.run('paintFeatureCatalog(); showFeaturesTab("catalog");');
  assert.match(f.document.getElementById("features-catalog").textContent, /Original EML export/);
  assert.match(f.document.getElementById("local-folders-help").textContent, /All Account Mail or Local Folders/);
  f.ui.run('showFeaturesTab("cli");');
  const help = f.document.getElementById("cli-mbox-help");
  assert.equal(help.closest("[role=tabpanel]").hidden, false);
  assert.match(help.textContent, /export 2–50 selected messages/);
});

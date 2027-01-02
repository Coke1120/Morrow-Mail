// Optional rendered QA. Serve this checkout with synthetic state, disabled boot and no external network.
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs"), http = require("node:http"), path = require("node:path"), os = require("node:os");
const root = path.join(__dirname, "..");
const output = process.env.MORROW_UI_OUTPUT || path.join(os.tmpdir(), "morrow-send-previews");

async function run() {
  const server = http.createServer((request, response) => {
    const pathname = new URL(request.url, "http://localhost").pathname;
    const target = path.resolve(root, "." + pathname);
    if (!target.startsWith(root + path.sep)) return response.writeHead(403).end();
    try {
      let content = fs.readFileSync(target);
      if (pathname === "/renderer/app.js") content = content.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      response.setHeader("Content-Type", pathname.endsWith(".js") ? "text/javascript" : pathname.endsWith(".css") ? "text/css" : pathname.endsWith(".svg") ? "image/svg+xml" : "text/html");
      response.end(content);
    } catch { response.writeHead(404).end(); }
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const browser = await chromium.launch({ executablePath: process.env.MORROW_CHROMIUM || "/usr/bin/chromium", headless: true, args: ["--no-sandbox"] });
  const errors = [], external = [], checks = [], blockedInlineHandlers = [];
  try {
    fs.mkdirSync(output, { recursive: true });
    const page = await browser.newPage({ viewport: { width: 1400, height: 960 }, reducedMotion: "reduce" });
    page.on("pageerror", error => errors.push(error.message));
    page.on("console", message => {
      if (message.type() !== "error") return;
      const text = message.text();
      // Newer Chromium reports CSP rejecting built-in inline handlers during
      // focus/keyboard checks. Keep those reports separate from renderer errors.
      if (text.startsWith("Executing inline event handler violates") && text.endsWith("The action has been blocked.")) blockedInlineHandlers.push(text);
      else errors.push(text);
    });
    await page.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.hostname === "127.0.0.1" && url.port === String(server.address().port)) return route.continue();
      external.push(route.request().url()); return route.abort();
    });
    await page.addInitScript(() => { window.morrow = { on() { return () => {}; }, invoke() { throw new Error("Real IPC forbidden"); } }; });
    await page.goto(`http://127.0.0.1:${server.address().port}/renderer/index.html`);
    await page.evaluate(() => {
      state.accounts = [{ id: "a", email: "sender@fixture.invalid", name: "Synthetic mailbox", platform: "imap", folders: { primary: [], more: [] } },
        { id: "b", email: "other@fixture.invalid", platform: "imap", folders: { primary: [], more: [] } }];
      state.accountId = "a"; state.composeMeta = { accountId: "a", fromAddress: "sender@fixture.invalid", fromDisplayName: "Fixture Sender" };
      state.composeSession = 1; state.composePending = false; state.composeQueued = false; state.composeInitializing = false;
      state.composeFileJobs = []; state.composeAttachments = []; state.composeQuote = null; state.signatureText = ""; state.signatureHtml = "";
      state.prefs.images = true; state.remoteAllowed = { queued: true }; state.thread = []; state.view = "mail";
      globalThis.ipcCalls = []; globalThis.confirmed = []; globalThis.queueRows = [];
      call = async (channel, params) => { ipcCalls.push({channel, params}); if (channel === "mail:listScheduled") return queueRows; throw new Error("Unexpected IPC " + channel); };
      sendMail = async payload => { confirmed.push(payload); };
      scheduleMail = async (_when, payload) => { confirmed.push(payload); };
      wire();
      globalThis.seedPreview = () => {
        $("compose-to").value = "recipient@fixture.invalid"; $("compose-cc").value = "copy@fixture.invalid";
        $("compose-bcc").value = "hidden@fixture.invalid"; $("compose-subject").value = "Launch review";
        state.composeAttachments = [{ id: "file", storageUrl: "local:file", filename: "review.pdf", size: 12 }];
        state.composeQuote = { text: "Ada wrote:\n> Previous <literal> & symbols" };
        writeComposeBody("", '<h2>Launch review</h2><p>Hello <strong>Ada</strong>, <a href="https://docs.fixture.invalid/plan">review the plan</a>.</p><ul><li>Design ready</li><li>Approve budget</li></ul><table border="1" cellpadding="6"><tr><th>Item</th><th>Cost</th></tr><tr><td>Launch</td><td>$120</td></tr></table><p style="color:#193c34">Regards,<br><b>Fixture Sender</b></p>');
        syncComposePlainFromEditor(); openComposePreview(null);
      };
      seedPreview();
    });
    assert.equal(await page.locator("#compose-preview-body strong").innerText(), "Ada");
    assert.equal(await page.locator("#compose-preview-body table").count(), 1);
    assert.match(await page.locator("#compose-preview-files").innerText(), /review.pdf/);
    assert.match(await page.locator("#compose-preview-body").innerText(), /Previous <literal> & symbols/);
    assert.equal(await page.locator("#compose-preview-confirm").evaluate(node => document.activeElement === node), true);
    checks.push("rich body and reviewed metadata, quote and initial confirmation focus");
    for (const width of [1400, 560, 320]) for (const theme of ["light", "dark"]) {
      await page.setViewportSize({ width, height: 900 });
      await page.evaluate(theme => { document.documentElement.dataset.theme = theme; }, theme);
      const layout = await page.evaluate(() => {
        const dialog = $("compose-preview"), body = $("compose-preview-body"), html = body.querySelector(".body");
        return { dialog: dialog.clientWidth, scroll: dialog.scrollWidth, whitespace: getComputedStyle(html).whiteSpace, background: getComputedStyle(body).backgroundColor };
      });
      assert.ok(layout.scroll <= layout.dialog + 2, JSON.stringify(layout));
      assert.equal(layout.whitespace, "normal");
      assert.equal(layout.background, "rgb(255, 255, 255)");
      await page.locator("#compose-preview").screenshot({ path: path.join(output, `preview-${width}-${theme}.png`) });
      checks.push(`preview ${width}px ${theme}`);
    }
    await page.locator("#compose-preview-cancel").click();
    assert.equal(await page.evaluate(() => confirmed.length), 0);
    await page.setViewportSize({ width: 1400, height: 960 });
    await page.evaluate(() => { seedPreview(); $("compose-editor").appendChild(document.createTextNode("changed")); });
    await page.locator("#compose-preview-confirm").click();
    assert.equal(await page.evaluate(() => confirmed.length), 0);
    assert.match(await page.locator("#compose-status").textContent(), /Review a new preview/);
    await page.evaluate(() => seedPreview());
    const frozen = await page.evaluate(() => JSON.stringify(previewDraftState.payload));
    await page.locator("#compose-preview-confirm").click();
    assert.equal(await page.evaluate(() => JSON.stringify(confirmed[0])), frozen);
    checks.push("native Cancel and Confirm retain change detection and frozen payload");
    await page.evaluate(() => {
      writeComposeBody("", '<p>Attached: revised.pdf.</p><blockquote>Attached: old.pdf.</blockquote>');
      state.composeQuote = null;
      openComposePreview(null);
    });
    const attachmentReview = page.getByRole("region", { name: "Check for missing attachments" });
    assert.equal(await attachmentReview.evaluate(node => document.activeElement === node), true);
    assert.match(await attachmentReview.innerText(), /revised.pdf/);
    assert.doesNotMatch(await attachmentReview.innerText(), /old.pdf/);
    assert.equal(await page.locator("#compose-preview-confirm").isEnabled(), true);
    await page.setViewportSize({ width: 320, height: 620 });
    assert.equal(await attachmentReview.evaluate(node => node.scrollWidth <= node.clientWidth), true);
    await page.locator("#compose-preview-cancel").click();
    assert.equal(await attachmentReview.count(), 0);
    assert.equal(await page.evaluate(() => confirmed.length), 1);
    await page.setViewportSize({ width: 1400, height: 960 });
    checks.push("local attachment advisory focuses the finding, excludes quotes and keeps confirmation available");
    if (process.argv.includes("--attachment-review-only")) {
      await page.evaluate(() => { showFeatures(); });
      await page.locator("#features-expand-all").click();
      assert.match(await page.locator("#features-catalog").innerText(), /Check for missing attachments before sending/);
      assert.deepEqual(await page.evaluate(() => ipcCalls), []);
      assert.deepEqual(external, []);
      assert.deepEqual(errors, []);
      console.log("send-preview-attachment-review-browser-ok");
      return;
    }
    await page.evaluate(() => {
      openDialog("compose");
      state.composeQuote = null;
      const editor = $("compose-editor");
      editor.innerHTML = '<p>  First  line\nSecond <strong> step</strong></p>' +
        '<ul><li>A list item</li></ul><pre>  raw\n source</pre>';
      editor.querySelector("strong").style.setProperty("font-size", "large");
      state.composeQuote = { email: { from: "Ada", htmlBody:
        '<p>Quote  source\n wraps</p><table><tbody>\n<tr><td>One</td> <td>Two</td></tr>\n</tbody></table>' } };
      seedComposeReplyQuote({ kind: "reply" });
      syncComposePlainFromEditor();
      globalThis.composeFormatLayout = (root, surface) => {
        const box = getComputedStyle(surface), first = root.querySelector("p"), list = root.querySelector("ul");
        const quote = root.querySelector("blockquote"), frame = getComputedStyle(quote.parentElement.parentElement);
        const table = quote.querySelector("table");
        return {
          typography: [box.fontSize, box.lineHeight, getComputedStyle(root.querySelector("strong")).fontSize],
          paragraph: [getComputedStyle(first).marginTop, getComputedStyle(first).marginBottom],
          list: [getComputedStyle(list).marginTop, getComputedStyle(list).marginBottom, getComputedStyle(list).paddingLeft],
          text: first.innerText.replaceAll("\u00a0", " "),
          pre: root.querySelector("pre").innerText,
          frame: [frame.borderLeftWidth, frame.paddingLeft],
          quote: [getComputedStyle(quote).whiteSpace, getComputedStyle(quote).backgroundColor, quote.querySelector("p").innerText, table.rows[0].cells.length],
          padding: [box.paddingTop, box.paddingLeft],
          paper: [box.color, box.backgroundColor],
        };
      };
      openComposePreview(null);
    });
    for (const theme of ["light", "dark"]) {
      const actual = await page.evaluate(theme => {
        document.documentElement.dataset.theme = theme;
        const preview = $("compose-preview-body");
        const editor = $("compose-editor");
        return {
          editor: composeFormatLayout(editor, editor),
          preview: composeFormatLayout(preview.querySelector(".body"), preview),
        };
      }, theme);
      const { paper: previewPaper, ...previewFormat } = actual.preview;
      const { paper: editorPaper, ...editorFormat } = actual.editor;
      assert.deepEqual(previewFormat, editorFormat, JSON.stringify(actual));
      assert.deepEqual(previewPaper, ["rgb(28, 28, 28)", "rgb(255, 255, 255)"]);
      assert.equal(editorPaper[1], theme === "light" ? "rgb(255, 255, 255)" : "rgb(31, 31, 31)");
      assert.deepEqual(actual.preview.typography, ["16px", "23.2px", "18px"]);
      assert.equal(actual.preview.text, "  First  line\nSecond  step");
      assert.equal(actual.preview.pre, "  raw\n source");
      assert.deepEqual(actual.preview.frame, ["2px", "10px"]);
      assert.deepEqual(actual.preview.quote, ["normal", "rgb(255, 255, 255)", "Quote source wraps", 2]);
      await page.locator("#compose-preview").screenshot({ path: path.join(output, `format-parity-${theme}.png`) });
    }
    await page.locator("#compose-preview-cancel").click();
    await page.evaluate(() => closeDialog("compose"));
    checks.push("authored formatting and framed two-column quote match in both themes; preview uses white paper");
    await page.evaluate(() => {
      state.composeQuote = null;
      writeComposeBody("First line\nLiteral <b>text</b> & symbols"); openComposePreview(null);
    });
    assert.equal(await page.locator("#compose-preview-body .body").innerText(), "First line\nLiteral <b>text</b> & symbols");
    await page.locator("#compose-preview-cancel").click();
    await page.evaluate(() => {
      writeComposeBody(Array.from({length: 60}, (_, index) => "Line " + index).join("\n"));openComposePreview(null);
    });
    const region = page.getByRole("region", { name: "Message preview", exact: true });
    await region.focus(); await page.keyboard.press("PageDown");
    await page.waitForFunction(() => document.getElementById("compose-preview-body").scrollTop > 0);
    await page.locator("#compose-preview-cancel").click();
    checks.push("literal plaintext and keyboard scrolling in labelled preview region");
    const hostile = '<style>@import "https://track.fixture.invalid/import.css";p{background-image:url("https://track.fixture.invalid/css.png")}</style><script>window.attack=1</script><iframe src="https://track.fixture.invalid/frame"></iframe><svg onload="window.attack=2"></svg><object data="https://track.fixture.invalid/object"></object><form action="https://track.fixture.invalid/form"><input><button>fake send</button></form><p onclick="window.attack=3">Safe text</p><a href="javascript:window.attack=4">unsafe</a><img src="https://track.fixture.invalid/pixel.png" onerror="window.attack=5" width="1" height="1"><table background="https://track.fixture.invalid/table.png"><tr><td>Cell</td></tr></table>';
    await page.evaluate(hostile => { paintPreview({payload:{body:hostile}});openDialog("compose-preview"); }, hostile);
    assert.equal(await page.locator("#compose-preview-body script, #compose-preview-body iframe, #compose-preview-body svg, #compose-preview-body input, #compose-preview-body button, #compose-preview-body img").count(), 0);
    assert.match(await page.locator("#compose-preview-body .preview-remote-note").innerText(), /Remote images are blocked/);
    await page.locator("#compose-preview-cancel").click();
    await page.evaluate(hostile => {
      const payload = confirmed[0]; state.outbox = true; state.email = null;
      queueRows = [{id:"queued",accountId:"a",outbox:true,status:"pending",subject:payload.subject,to:payload.to,cc:payload.cc,bcc:payload.bcc,
        htmlBody:payload.body + hostile,attachments:payload.attachments,fromAddress:payload.fromAddress}];
      state.emails = outboxEmails(queueRows); renderList(); return openMessage("queued", false);
    }, hostile);
    assert.equal(await page.locator(".outbox-body strong").innerText(), "Ada");
    assert.match(await page.locator(".outbox-files").innerText(), /review.pdf/);
    assert.match(await page.locator(".outbox-body .preview-remote-note").innerText(), /Remote images are blocked/);
    assert.equal(await page.locator("#reader button").count(), 1);
    assert.equal(await page.locator('[data-testid="outbox-undo"]').isEnabled(), true);
    for (const theme of ["light", "dark"]) {
      await page.evaluate(theme => { document.documentElement.dataset.theme = theme; }, theme);
      await page.locator("#reader").screenshot({ path: path.join(output, `outbox-${theme}.png`) });
    }
    await page.evaluate(() => { state.email = outboxEmails([{...queueRows[0],accountId:"b",status:"sending",htmlBody:"<p>Sending <b>other account</b></p>",attachments:[]}])[0];renderReader(false); });
    assert.equal(await page.getByRole("button", {name:"Sending…",exact:true}).isDisabled(), true);
    assert.equal(await page.locator(".outbox-body b").innerText(), "other account");
    assert.equal(await page.locator(".outbox-files").count(), 0);
    checks.push("Outbox saved content, queue-only read, account/status change and inert file metadata");
    await page.evaluate(() => { showFeatures(); });
    assert.equal(await page.getByRole("tab", {name:"Features",exact:true}).getAttribute("aria-selected"), "true");
    await page.locator("#features-expand-all").click();
    assert.match(await page.locator("#features-catalog").innerText(), /Preview Send and scheduled previews show safe HTML/);
    assert.match(await page.locator("#features-catalog").innerText(), /Attachment downloads are unavailable in Outbox/);
    assert.match(await page.locator("#features-catalog").innerText(), /Check for missing attachments before sending/);
    await page.screenshot({path:path.join(output,"features.png")});
    checks.push("actual Features tab describes implemented behavior");
    await checkSavedCompose(page);
    checks.push("provider-reordered Compose draft, light and dark preview, and stable send and schedule body");
    await checkReadOnlyBodies(page);
    checks.push("all eight read-only bodies use white HTML paper in both themes and block remote content");
    // V25-W2-A: Verify 1-click Send + Undo toast vs risk-triggered Preview send + pasted table outgoing borders
    const v25SendCheck = await page.evaluate(async () => {
      const scheduledCalls = [];
      const origSend = sendMail;
      const origCall = call;
      call = async (channel, params) => {
        if (channel === "mail:scheduleSend") {
          scheduledCalls.push(params);
          return { id: "outbox-v25-1", ...params, status: "pending", outbox: true };
        }
        if (channel === "mail:listScheduled") return scheduledCalls.map((row, idx) => ({ id: "outbox-v25-" + (idx + 1), ...row, status: "pending", outbox: true }));
        return origCall(channel, params);
      };
      sendMail = async payload => {
        const res = await call("mail:scheduleSend", { ...payload, sendAt: new Date(Date.now() + 30000).toISOString(), outbox: true });
        syncOutboxUndoBanner([res]);
        showStatus("Queued in Outbox. You can undo until it sends.");
      };
      $("compose-to").value = "recipient@fixture.invalid";
      $("compose-cc").value = "";
      $("compose-bcc").value = "";
      $("compose-subject").value = "Quick note";
      state.composeAttachments = [];
      state.composeQuote = null;
      state.botDraftReview = null;
      setAlwaysPreviewSend(false);
      writeComposeBody("", '<p>Quick clean note.</p><table class="compose-pasted-table" cellspacing="0" cellpadding="6"><thead><tr><th>Col</th><th>Val</th></tr></thead><tbody><tr><td>A</td><td>1</td></tr></tbody></table>');
      syncComposePlainFromEditor();
      const editorHasStyle = $("compose-editor").querySelector("table")?.hasAttribute("style") ?? false;
      const outgoingHtml = composePayload(composeAccount()).body;
      openDialog("compose");
      await requestSendPreview();
      const cleanPreviewOpen = $("compose-preview").open;
      const undoHiddenAfterClean = $("undo-send").hidden;
      const undoTextAfterClean = $("undo-send").textContent;
      const queuedCount = scheduledCalls.length;

      // Missing attachment phrase triggers Preview send
      writeComposeBody("", "<p>Please see attached summary.</p>");
      syncComposePlainFromEditor();
      await requestSendPreview();
      const missingAttachPreviewOpen = $("compose-preview").open;
      await cancelComposePreview();

      // External recipient triggers Preview send
      writeComposeBody("", "<p>External hello.</p>");
      syncComposePlainFromEditor();
      $("compose-to").value = "outside@external.invalid";
      await requestSendPreview();
      const externalPreviewOpen = $("compose-preview").open;
      await cancelComposePreview();

      // Bot draft review ALWAYS triggers Preview send
      $("compose-to").value = "recipient@fixture.invalid";
      state.botDraftReview = { id: "bot-v25" };
      await requestSendPreview();
      const botPreviewOpen = $("compose-preview").open;
      await cancelComposePreview();
      state.botDraftReview = null;

      await closeDialog("compose");
      hideOutboxUndoBanner();
      sendMail = origSend;
      call = origCall;
      return {
        editorHasStyle,
        outgoingHasBorderCollapse: /border-collapse:\s*collapse/i.test(outgoingHtml),
        outgoingHasCellBorder: /border:\s*1px solid #d5ddd8/i.test(outgoingHtml),
        cleanPreviewOpen,
        undoHiddenAfterClean,
        undoTextAfterClean,
        queuedCount,
        missingAttachPreviewOpen,
        externalPreviewOpen,
        botPreviewOpen,
      };
    });
    assert.equal(v25SendCheck.editorHasStyle, false, "editor DOM table has zero inline style");
    assert.equal(v25SendCheck.outgoingHasBorderCollapse, true, "outgoing table includes border-collapse");
    assert.equal(v25SendCheck.outgoingHasCellBorder, true, "outgoing cells include 1px solid border");
    assert.equal(v25SendCheck.cleanPreviewOpen, false, "clean 1-click send skips Preview send");
    assert.equal(v25SendCheck.queuedCount, 1, "clean 1-click send queues Outbox directly");
    assert.equal(v25SendCheck.undoHiddenAfterClean, false, "Undo send toast is immediately visible");
    assert.match(v25SendCheck.undoTextAfterClean, /Undo send/);
    assert.equal(v25SendCheck.missingAttachPreviewOpen, true, "missing attachment triggers Preview send");
    assert.equal(v25SendCheck.externalPreviewOpen, true, "external recipient triggers Preview send");
    assert.equal(v25SendCheck.botPreviewOpen, true, "bot draft always triggers Preview send");
    checks.push("v2.5 1-click Send + Undo toast, risk-only Preview send, and outgoing pasted table borders");
    await page.waitForTimeout(100);
    assert.deepEqual(await page.evaluate(() => ipcCalls.map(row => row.channel)), ["mail:listScheduled"]);
    assert.equal(await page.evaluate(() => window.attack || 0), 0);
    assert.deepEqual(external, [], "no remote image, CSS, frame or other external request");
    assert.deepEqual(errors, []);
    fs.writeFileSync(path.join(output,"results.json"), JSON.stringify({checks,external,errors,blockedInlineHandlers:blockedInlineHandlers.length,queueReads:1,liveIpc:0},null,2));
    console.log("send-previews-browser-ok: " + checks.length + " groups, zero external requests; " + output);
  } finally { await browser.close(); await new Promise(resolve => server.close(resolve)); }
}

async function checkSavedCompose(page) {
  const saved = await page.evaluate(() => {
    state.composeQuote = null;
    const editor = $("compose-editor");
    const format = window.morrowComposeFormat;
    format.hydrate(editor, '<div class="note"><p>Recovered draft</p><table><tr><td>Table</td></tr></table>' +
      '<img src="https://track.fixture.invalid/draft.png"></div>');
    const html = composePayload(composeAccount()).body;
    const reordered = html.replace('<div data-compose-send-body="" style="font-size: medium; line-height: 1.45;">',
      "<div style='line-height: 1.45; font-size: medium' data-compose-send-body>");
    if (reordered === html) throw new Error("Fixture failed to reorder the saved Compose wrapper");
    paintComposeEditor("", reordered);
    syncComposePlainFromEditor();
    return { html, reopened: composePayload(composeAccount()).body, children: editor.children.length,
      authoredRoot: editor.firstElementChild.className, remoteImages: editor.querySelectorAll("img").length };
  });
  assert.equal(saved.reopened, saved.html);
  assert.equal(saved.children, 1);
  assert.equal(saved.authoredRoot, "mmail-note");
  assert.equal(saved.remoteImages, 0);
  const before = await page.evaluate(() => confirmed.length);
  for (const theme of ["light", "dark"]) {
    const preview = await page.evaluate(theme => {
      document.documentElement.dataset.theme = theme;
      openComposePreview(theme === "dark" ? new Date("2099-01-01T09:00:00Z") : null);
      const editor = $("compose-editor"), body = $("compose-preview-body");
      const style = node => {
        const css = getComputedStyle(node);
        return [css.fontSize, css.lineHeight];
      };
      return { editor: style(editor), preview: style(body.querySelector("p")), html: previewDraftState.payload.body };
    }, theme);
    assert.deepEqual(preview.preview, preview.editor);
    assert.equal(preview.html, saved.html);
    await page.locator("#compose-preview-confirm").click();
  }
  assert.deepEqual(await page.evaluate(before => confirmed.slice(before).map(payload => payload.body), before), [saved.html, saved.html]);
}

async function checkReadOnlyBodies(page) {
  await page.evaluate(() => {
    state.prefs.images = false;
    state.remoteAllowed = {};
    state.outbox = false;
    state.view = "mail";
    globalThis.sharedEmail = {
      id: "shared-readonly", accountId: "a", subject: "Shared body", date: "2026-12-01T00:00:00Z",
      from: "sender@fixture.invalid", to: ["recipient@fixture.invalid"],
      htmlBody: '<p>Shared <strong>body</strong></p><table><tbody>\n<tr><td>One</td> <td>Two</td></tr>\n</tbody></table>' +
        '<img src="https://track.fixture.invalid/body.png"><a href="https://docs.fixture.invalid/">Link</a>',
      textBody: "Shared body",
    };
    state.email = sharedEmail;
    renderReader(false);
    // Capture both Reader mounts before reusing the pane for Outbox.
    globalThis.readerBodies = [$("reader").querySelector(".body")];
    document.documentElement.dataset.window = "reader";
    renderReader(false);
    readerBodies.push($("reader").querySelector(".body"));
    delete document.documentElement.dataset.window;
    $("reader").append(...readerBodies);
    paintPeek(sharedEmail);
    state.composeQuote = { kind: "reply", email: sharedEmail };
    paintQuoteBody();

    // These read-only surfaces keep images blocked even when Reader allows them.
    state.prefs.images = true;
    state.remoteAllowed[sharedEmail.id] = true;
    const followups = window.morrowSentFollowups.create({
      call: async (_channel, { action }) => action === "list"
        ? [{ accountId: "a", messageId: "shared", subject: "Shared body", dueAt: 1, state: "due", canOpen: true }]
        : { email: sharedEmail },
      paintOriginal: appendMessageBody,
    });
    const controls = document.createElement("div");
    document.body.appendChild(controls);
    followups.installList(controls);
    controls.querySelector("button").click();
    acceptDsnRedraft({}, {
      ...sharedEmail, review: "fixture", fromAddress: sharedEmail.from, body: sharedEmail.textBody,
    });
    paintPreview({ payload: { body: sharedEmail.htmlBody } });
    renderOutboxReader($("reader"), sharedEmail, false);
  });
  await page.getByRole("button", { name: "Open sent message" }).click();
  await page.locator("#sent-followups-dialog .body").waitFor();
  await page.locator("#sent-followups-dialog").getByRole("button", { name: "Close", exact: true }).click();

  for (const theme of ["light", "dark"]) {
    const styles = await page.evaluate(theme => {
      document.documentElement.dataset.theme = theme;
      const selectors = ["#agent-peek-body", "#compose-quote-body", "#sent-followups-dialog", "#dsn-redraft-body",
        "#compose-preview-body", ".outbox-body"];
      return [...readerBodies, ...selectors.map(selector => document.querySelector(selector + " .body"))].map(body => {
        if (!body?.matches(".body.is-html")) return null;
        const css = getComputedStyle(body);
        return [css.backgroundColor, css.color, css.whiteSpace, css.boxSizing,
          body.querySelector("tr")?.cells.length, body.querySelectorAll("img").length];
      });
    }, theme);
    const expected = theme === "dark"
      ? [
          ["rgb(31, 31, 31)", "rgb(255, 255, 255)", "normal", "content-box", 2, 0],
          ["rgb(31, 31, 31)", "rgb(255, 255, 255)", "normal", "content-box", 2, 0],
          ...Array.from({ length: 6 }, () => [
            "rgb(255, 255, 255)", "rgb(28, 28, 28)", "normal", "content-box", 2, 0,
          ]),
        ]
      : Array.from({ length: 8 }, () => [
          "rgb(255, 255, 255)", "rgb(28, 28, 28)", "normal", "content-box", 2, 0,
        ]);
    assert.deepEqual(styles, expected, theme);
  }
}
run().catch(error => { console.error(error); process.exitCode = 1; });

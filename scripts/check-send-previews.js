// Actual renderer and HTML parser, synthetic drafts/queue rows only. No IPC or providers.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const attachmentReview = require("../renderer/compose-attachment-review");
const index = fs.readFileSync(require.resolve("../renderer/index.html"), "utf8");
const bccRosterScript = fs.readFileSync(require.resolve("../renderer/compose-bcc-roster.js"), "utf8");
const raster = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/lvkAAAAASUVORK5CYII=";

function fixture(t) {
  const dom = new JSDOM(index);
  t.after(() => dom.window.close());
  const document = dom.window.document;
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => { dialog.open = true; };
    dialog.close = () => { dialog.open = false; };
  }
  dom.window.morrow = { invoke() { throw new Error("Real IPC forbidden"); }, on() { return () => {}; } };
  dom.window.morrowComposeAttachmentReview = attachmentReview;
  dom.window.morrowFeaturesCatalog = require("../renderer/features-catalog");
  const ui = renderer({ window: dom.window, document });
  ui.run(`
    state.accounts = [{ id: 'a', platform: 'imap', email: 'sender@fixture.invalid' },
      { id: 'b', platform: 'imap', email: 'other@fixture.invalid' }];
    state.accountId = 'a'; state.composeMeta = { accountId: 'a', fromAddress: 'sender@fixture.invalid', fromDisplayName: 'Fixture Sender' };
    state.composeSession = 1; state.composeInitializing = false; state.composePending = false; state.composeQueued = false;
    state.composeIdentityError = null; state.composeFileJobs = []; state.composeAttachments = [];
    state.composeQuote = null; state.signatureText = ''; state.signatureHtml = ''; state.draftWrite = null;
    state.prefs.images = true; state.remoteAllowed = {}; state.thread = [];
    globalThis.calls = []; globalThis.confirmed = [];
    call = async (channel, payload) => { calls.push({channel, payload}); throw new Error('Unexpected IPC: ' + channel); };
    globalThis.deliveryHandlers = { sendMail, scheduleMail };
    sendMail = async payload => { confirmed.push({ kind: 'send', payload }); };
    scheduleMail = async (when, payload) => { confirmed.push({ kind: 'schedule', sendAt: when.toISOString(), payload }); return true; };
  `);
  const get = id => document.getElementById(id);
  get("compose-to").value = "recipient@fixture.invalid";
  get("compose-cc").value = "copy@fixture.invalid";
  get("compose-bcc").value = "hidden@fixture.invalid";
  get("compose-subject").value = "Reviewed message";
  return { ...ui, document, get, body: () => get("compose-preview-body"), paintOutbox(row) {
    ui.context.queueRow = row;
    ui.run("state.email = outboxEmails([queueRow])[0]; renderReader(false)");
    return get("reader");
  } };
}

function queue(body, extra = {}) {
  return { id: "queued", accountId: "a", status: "pending", outbox: true, to: "recipient@fixture.invalid",
    subject: "Queued review", fromAddress: "sender@fixture.invalid", htmlBody: body, ...extra };
}

function rosterFixture(t) {
  const f = fixture(t);
  f.run(bccRosterScript);
  f.run("wire()");
  const window = f.document.defaultView;
  const panel = f.get("compose-preview-bcc-roster");
  const input = f.get("compose-preview-bcc-roster-input");
  const check = f.get("compose-preview-bcc-roster-check");
  const status = f.get("compose-preview-bcc-roster-status");
  const findings = f.get("compose-preview-bcc-roster-findings");
  const enter = (target, modifiers) => target.dispatchEvent(new window.KeyboardEvent("keydown", {
    key: "Enter", bubbles: true, cancelable: true, ...modifiers,
  }));
  function type(text) {
    input.value = text;
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
  }
  function compare(text) {
    panel.open = true;
    type(text);
    check.click();
  }
  function rows(title) {
    const heading = [...findings.querySelectorAll("h3")].find(node => node.textContent === title);
    return heading ? [...heading.nextElementSibling.children].map(node => node.textContent) : [];
  }
  return { ...f, window, panel, input, check, status, findings, enter, type, compare, rows };
}

function assertInert(body) {
  assert.equal(body.querySelectorAll("script,iframe,object,embed,svg,math,form,input,button,textarea,select,link,meta,base,style").length, 0);
  for (const element of body.querySelectorAll("*")) {
    assert.equal(element.getAttributeNames().some(name => /^on|^srcset$/i.test(name)), false);
    for (const attribute of ["src", "background"]) assert.doesNotMatch(element.getAttribute(attribute) || "", /^(?:https?:|file:|blob:|cid:)/i);
    assert.doesNotMatch(element.getAttribute("style") || "", /https?:|expression|position:\s*fixed/i);
  }
  assert.equal(body.querySelectorAll('a[href^="javascript:"]').length, 0);
}

test("Send and Schedule retain the exact Compose HTML from before the read-only refactor", async t => {
  const f = fixture(t);
  f.get("compose-editor").innerHTML = "<p>Hello <strong>Ada</strong></p><ul><li>First</li></ul>";
  f.run(`state.composeQuote = { text: "Previous <literal> & symbols" }`);
  const original = '<div data-compose-send-body="" style="font-size: medium; line-height: 1.45;">'
    + '<p style="margin-top: 0px; margin-bottom: 0.45em;">Hello <strong>Ada</strong></p>'
    + '<ul style="margin-top: 0.35em; margin-bottom: 0.35em; padding-left: 1.4em;"><li>First</li></ul>'
    + '<br><br>Previous &lt;literal&gt; &amp; symbols</div>';

  for (const when of ["null", 'new Date(Date.now() + 3600000)']) {
    assert.equal(f.run(`openComposePreview(${when})`), true);
    assert.equal(f.run("previewDraftState.payload.body"), original);
    await f.run("confirmComposePreview()");
    assert.equal(f.run("confirmed.at(-1).payload.body"), original);
  }
  assert.equal(f.run("confirmed.map(item => item.kind).join(',')"), "send,schedule");
});

test("Reader, Peek and the original sidebar retain their separate remote image decisions", t => {
  const f = fixture(t);
  const remote = "https://track.fixture.invalid/reader.png";
  f.context.remote = remote;
  f.run(`
    state.prefs.images = false;
    globalThis.readerEmail = { id: "reader", accountId: "a", subject: "Read", htmlBody: '<img src="' + remote + '">' };
    globalThis.peekEmailFixture = { ...readerEmail, id: "peek" };
    globalThis.quoteEmail = { ...readerEmail, id: "quote" };
    state.email = readerEmail;
    renderReader(false);
    paintPeek(peekEmailFixture);
    state.composeQuote = { kind: "reply", email: quoteEmail };
    paintQuoteBody();
  `);
  const surfaces = ["reader", "agent-peek-body", "compose-quote-body"];
  for (const surface of surfaces) assert.equal(f.get(surface).querySelector(".body img"), null);
  for (const [index, surface] of surfaces.entries()) {
    const pane = f.get(surface);
    pane.querySelector(".remote-gate button").click();
    assert.equal(pane.querySelector(".body img").src, remote);
    assert.equal(pane.querySelector(".remote-gate"), null);
    for (const other of surfaces.slice(index + 1)) assert.equal(f.get(other).querySelector(".body img"), null);
  }
  assert.equal(f.run("Object.keys(state.remoteAllowed).sort().join(',')"), "peek,quote,reader");
  assert.equal(f.run("state.prefs.images"), false);
});

test("V25-W2-A: 1-click Send dispatches directly on zero risk and opens Preview send on every risk or opt-in", async t => {
  const f = fixture(t);
  f.context.window.morrowRecipientSuggest = require("../shared/recipient-suggest");
  const tablePasteScript = fs.readFileSync(require.resolve("../renderer/compose-table-paste.js"), "utf8");
  const recipientReviewScript = fs.readFileSync(require.resolve("../renderer/compose-recipient-review.js"), "utf8");
  f.run(tablePasteScript);
  f.run(recipientReviewScript);
  f.get("compose-preview-open").addEventListener("click", () => f.run("openComposePreview(pendingScheduleWhen())"));
  f.get("compose-editor").innerHTML = "<p>Clean update for the team.</p>";
  f.run("syncComposePlainFromEditor()");

  // 0. Guard Node 20 / ES2015 iterable compatibility: recipientRanges() is a generator without Array/Iterator.prototype.map
  const realSuggest = f.context.window.morrowRecipientSuggest;
  f.context.window.morrowRecipientSuggest = {
    ...realSuggest,
    recipientRanges: (...args) => ({ [Symbol.iterator]() { return realSuggest.recipientRanges(...args); } }),
  };
  assert.equal(
    f.run("parseComposeRecipientEntriesForRisk('Ada <ada@fixture.invalid>, bob@fixture.invalid').addresses.map(a => a.address).join(',')"),
    "ada@fixture.invalid,bob@fixture.invalid",
  );
  f.context.window.morrowRecipientSuggest = realSuggest;

  // 1. Clean same-domain email: 1-click Send bypasses Preview send and invokes sendMail directly
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, false, "clean 1-click send must not open Preview send");
  assert.equal(f.run("confirmed.length"), 1);
  assert.equal(f.run("confirmed[0].kind"), "send");

  // 2. Missing attachment phrase opens Preview send
  f.get("compose-editor").innerHTML = "<p>Please see attached report.</p>";
  f.run("syncComposePlainFromEditor()");
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, true, "missing attachment phrase must open Preview send");
  assert.equal(f.run("confirmed.length"), 1);
  await f.run("cancelComposePreview()");

  // 3. External recipient domain opens Preview send
  f.get("compose-editor").innerHTML = "<p>Plain note.</p>";
  f.run("syncComposePlainFromEditor()");
  f.get("compose-to").value = "partner@external.invalid";
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, true, "external recipient must open Preview send");
  await f.run("cancelComposePreview()");
  f.get("compose-to").value = "recipient@fixture.invalid";

  // 4. Large BCC (>= 5 recipients) opens Preview send
  f.get("compose-bcc").value = "u1@fixture.invalid, u2@fixture.invalid, u3@fixture.invalid, u4@fixture.invalid, u5@fixture.invalid";
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, true, "large BCC must open Preview send");
  await f.run("cancelComposePreview()");
  f.get("compose-bcc").value = "hidden@fixture.invalid";

  // 5. Bot draft review ALWAYS opens Preview send even with zero other risks
  f.run("state.botDraftReview = { id: 'bot-1' }");
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, true, "bot draft proposal must always open Preview send");
  await f.run("cancelComposePreview()");
  f.run("state.botDraftReview = null");

  // 6. Always preview before sending preference forces Preview send
  f.run("setAlwaysPreviewSend(true)");
  assert.equal(f.get("pref-always-preview-send").checked, true);
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, true, "alwaysPreviewSend pref must open Preview send");
  await f.run("cancelComposePreview()");
  f.run("setAlwaysPreviewSend(false)");

  // 7. Explicit Preview… button always opens Preview send
  f.get("compose-preview-open").click();
  assert.equal(f.get("compose-preview").open, true, "Preview… button must always open Preview send");
  await f.run("cancelComposePreview()");

  // 8. Reply with newer incoming thread message opens Preview send within <=150ms local check
  f.run(`
    state.composeMeta = { accountId: 'a', fromAddress: 'sender@fixture.invalid', fromDisplayName: 'Fixture Sender', kind: 'reply', sourceMessageId: 'src-1', threadId: 'thr-1' };
    call = async (channel) => {
      if (channel === 'mail:listThreadMessages') return [
        { id: 'src-1', accountId: 'a', threadId: 'thr-1', from: 'other@fixture.invalid', date: '2026-11-01T10:00:00.000Z', listSortTs: 1793527200000 },
        { id: 'new-2', accountId: 'a', threadId: 'thr-1', from: 'other@fixture.invalid', date: '2026-11-01T10:05:00.000Z', listSortTs: 1793527500000 },
      ];
      return null;
    };
  `);
  assert.equal(await f.run("requestSendPreview()"), true);
  assert.equal(f.get("compose-preview").open, true, "newer reply in thread must open Preview send");
  await f.run("cancelComposePreview()");

  // 9. PR #1657 Codex P2: Pasted table gets inline borders + dark th text color in outgoing HTML while local editor DOM keeps zero inline style
  f.get("compose-editor").innerHTML = '<table class="mmail-compose-pasted-table" cellspacing="0" cellpadding="6"><thead><tr><th>Item</th><th>Qty</th></tr></thead><tbody><tr><td>Pen</td><td>3</td></tr></tbody></table>';
  assert.equal(f.get("compose-editor").querySelector("table").hasAttribute("style"), false, "local editor table must stay style-free");
  const outgoing = f.run("composePayload(composeAccount()).body");
  assert.match(outgoing, /<table[^>]*class="mmail-compose-pasted-table"[^>]*style="[^"]*border-collapse:\s*collapse/i);
  assert.match(outgoing, /<th[^>]*style="[^"]*border:\s*1px solid #d5ddd8[^"]*background-color:\s*#f2f6f3[^"]*color:\s*#17231e/i);
  assert.match(outgoing, /<td[^>]*style="[^"]*border:\s*1px solid #d5ddd8[^"]*padding:\s*6px 10px/i);
  // Idempotent on second pass
  assert.equal(f.run("window.morrowComposeTablePaste.inlineOutgoingTableStyles(composePayload(composeAccount()).body)"), outgoing);
  // Single-quoted class/style attributes and self-closing <td/>/<th/> cells remain valid HTML
  const singleAndSelfClose = f.run(
    "window.morrowComposeTablePaste.inlineOutgoingTableStyles(\"<table class='mmail-compose-pasted-table'><tr><th style='text-align: right'>H</th><td/><td class='x' /></tr></table>\")",
  );
  assert.match(singleAndSelfClose, /<table class='mmail-compose-pasted-table' style="border-collapse: collapse; border-spacing: 0;">/i);
  assert.match(singleAndSelfClose, /<th style="text-align: right; border: 1px solid #d5ddd8; padding: 6px 10px; vertical-align: top; background-color: #f2f6f3; color: #17231e; font-weight: 600;">H<\/th>/i);
  assert.match(singleAndSelfClose, /<td style="border: 1px solid #d5ddd8; padding: 6px 10px; text-align: left; vertical-align: top;"\/>/i);
  assert.match(singleAndSelfClose, /<td class='x' style="border: 1px solid #d5ddd8; padding: 6px 10px; text-align: left; vertical-align: top;" \/>/i);

  // 10. initializeComposeIdentity preserves an already-reanchored composeReplyBaseline
  f.run(`
    state.composeSession = 42;
    state.composeInputVersions = { to: 1, cc: 1, bcc: 0 };
    state.composeMeta = { accountId: 'a', fromAddress: 'sender@fixture.invalid', fromDisplayName: 'Fixture Sender', kind: 'reply', sourceMessageId: 'src-1', threadId: 'thr-1' };
    state.composeReplyBaseline = { session: 42, accountId: 'a', accountEpoch: 0, sourceMessageId: 'src-1', to: 'reanchored@fixture.invalid', cc: 'team@fixture.invalid' };
    call = async (channel) => {
      if (channel === 'mail:getComposeContext') return {
        fromAddress: 'sender@fixture.invalid',
        fromDisplayName: 'Fixture Sender',
        sendAs: [{ email: 'sender@fixture.invalid', displayName: 'Fixture Sender' }],
        selfAddresses: ['sender@fixture.invalid'],
        replyTo: ['original@fixture.invalid'],
        defaultCc: '',
        defaultBcc: '',
      };
      return null;
    };
  `);
  await f.run(`initializeComposeIdentity(42, {
    kind: 'reply',
    accountId: 'a',
    sourceMessageId: 'src-1',
    quoteEmail: { id: 'src-1', accountId: 'a', from: 'original@fixture.invalid', to: ['sender@fixture.invalid'], cc: [] },
  }, { to: 0, cc: 0, bcc: 0 })`);
  assert.equal(f.run("state.composeReplyBaseline.to"), "reanchored@fixture.invalid");
  assert.equal(f.run("state.composeReplyBaseline.cc"), "team@fixture.invalid");
});

test("Preview Send paints frozen rich HTML and attachment metadata instead of the plaintext cache", async t => {
  const f = fixture(t);
  f.get("compose-editor").innerHTML = '<h2>Heading</h2><p>Hello <b>Ada</b>, <a href="https://docs.fixture.invalid/plan">review</a>.</p><ul><li>First</li><li>Second</li></ul><table><tr><td>Item</td><td>Cost</td></tr></table><p style="color:#193c34">Signature</p>';
  f.get("compose-body").value = "Stale plaintext cache";
  f.run(`state.composeAttachments = [{ id: 'file', storageUrl: 'local:file', filename: '<script>file</script>.pdf', size: 12 }];
    state.composeQuote = { text: 'Ada wrote:\\n> Previous <literal> & symbols', email: { htmlBody: '<b>Unsent rich original</b>' } }`);
  assert.equal(f.run("openComposePreview(null)"), true);
  const frozen = f.run("JSON.stringify(previewDraftState.payload)");
  assert.equal(f.body().querySelector("b").textContent, "Ada");
  assert.equal(f.body().querySelectorAll("li").length, 2);
  assert.equal(f.body().querySelectorAll("td").length, 2);
  assert.match(f.body().textContent, /Previous <literal> & symbols/);
  assert.doesNotMatch(f.body().textContent, /Stale plaintext|Unsent rich original/);
  const link = f.body().querySelector("a");
  assert.equal(link.href, "https://docs.fixture.invalid/plan");
  assert.equal(link.target, "_blank");
  assert.equal(link.rel, "noopener noreferrer");
  assert.equal(f.get("compose-preview-files").textContent, "<script>file</script>.pdf (12 B)");
  assert.equal(f.get("compose-preview-files").querySelector("script"), null);
  assert.equal(f.get("compose-preview-from").textContent, "Fixture Sender <sender@fixture.invalid>");
  f.get("compose-editor").innerHTML = "Changed while reviewing";
  f.run("paintPreview(previewDraftState)");
  assert.equal(f.body().querySelector("b").textContent, "Ada", "repaint keeps the captured HTML");
  assert.equal(f.run("JSON.stringify(previewDraftState.payload)"), frozen);
  assert.equal(await f.run("confirmComposePreview()"), false);
  assert.equal(f.run("confirmed.length"), 0);
  assert.match(f.get("compose-status").textContent, /Review a new preview/);
  assert.equal(f.run("calls.length"), 0);
});

test("Authored spacing and quote layout survive preview, confirmation and draft reopen", async t => {
  const f = fixture(t);
  const editor = f.get("compose-editor");
  editor.innerHTML = '<p>  Start  now\nNext <strong> step</strong></p><ol><li>Check</li></ol>' +
    '<pre>  raw\n spacing</pre><div data-compose-reply-quote><p>Ada wrote:</p>' +
    '<blockquote data-compose-reply-html><p>Quote  source\n wraps</p>' +
    '<table>\n<tbody>\n<tr><td>One</td> <td>Two</td></tr>\n</tbody></table></blockquote></div>';
  f.run("syncComposePlainFromEditor()");
  const live = editor.innerHTML;
  assert.equal(f.run("openComposePreview(null)"), true);
  assert.equal(editor.innerHTML, live, "Preview does not edit the live draft");
  const body = f.run("previewDraftState.payload.body");
  const sent = f.document.createElement("template");
  sent.innerHTML = body;
  const root = sent.content.firstElementChild;
  const [authored] = root.children;
  assert.equal(root.style.fontSize, "medium");
  assert.equal(root.style.lineHeight, "1.45");
  assert.equal(authored.innerHTML.replaceAll("&nbsp;", " "), '  Start  now<br>Next <strong> step</strong>');
  assert.equal(authored.style.marginBottom, "0.45em");
  assert.equal(root.querySelector("ol").style.paddingLeft, "1.4em");
  assert.equal(root.querySelector("pre").textContent, "  raw\n spacing");
  const quote = root.querySelector("blockquote[type=cite]");
  assert.equal(quote.style.whiteSpace, "normal");
  assert.equal(quote.querySelector("p").innerHTML, "Quote  source\n wraps");
  assert.equal(quote.querySelector("tr").cells.length, 2);
  assert.equal(quote.parentElement.style.borderLeftWidth, "2px");
  assert.equal(quote.parentElement.style.paddingLeft, "10px");
  assert.equal(f.body().querySelector("blockquote[type=cite]").parentElement.style.borderLeftWidth, "2px");
  assert.equal(await f.run("confirmComposePreview()"), true);
  assert.equal(f.run("confirmed[0].payload.body"), body);

  f.context.saved = body;
  f.run('paintComposeEditor("", saved)');
  assert.equal(editor.querySelector("[data-compose-send-body]"), null);
  assert.equal(f.run("composePayload(composeAccount()).body"), body);
  assert.match(f.run("plainFromComposeHtml(saved)"), /Start  now\nNext  step/);
});

test("Saved Compose unwraps a single canonical body regardless of provider attribute order", t => {
  const f = fixture(t);
  const editor = f.get("compose-editor");
  const markup = '<style>.reply{color:#173c44}</style><div class="reply" id="provider-note"><ul><li>A  B</li></ul></div>';
  f.context.markup = markup;
  f.run('paintComposeEditor("", markup)');
  const initial = f.run("composePayload(composeAccount()).body");
  assert.match(initial, /class="mmail-reply" id="mmail-provider-note"/);
  const reordered = initial.replace('<div data-compose-send-body="" style="font-size: medium; line-height: 1.45;">',
    "<DIV STYLE='line-height:1.45; FONT-SIZE: medium' data-compose-send-body>");
  assert.notEqual(initial, reordered);
  for (const draft of [initial, " \n<!-- MIME -->" + reordered + "\n ", initial.replace(/ style="font-size: medium; line-height: 1.45;"/, "")]) {
    f.context.draft = draft;
    f.run('paintComposeEditor("", draft)');
    assert.equal(editor.children.length, 1);
    assert.equal(editor.firstElementChild.id, "mmail-provider-note");
    assert.equal(f.run("composePayload(composeAccount()).body"), initial);
  }

  f.context.draft = '<div data-compose-send-body="" style="font-size: 20px;" dir="rtl"><b>Provider format</b></div>Sibling text';
  f.run('paintComposeEditor("", draft)');
  assert.equal(editor.firstElementChild.style.fontSize, "20px");
  assert.equal(editor.textContent, "Provider formatSibling text");
  f.context.draft = '<div data-compose-send-body="provider" style="font-size: 20px;"><b>Custom marker</b></div>';
  f.run('paintComposeEditor("", draft)');
  assert.equal(editor.firstElementChild.style.fontSize, "20px");
});

test("Only received policy grants remote resources; editable quotes enforce their style budget", t => {
  const f = fixture(t);
  const sanitizer = f.context.window.morrowMailSanitizer;
  const html = '<p class="source" style="background-image:url(https://fixture.invalid/css.png);color:red">Body</p>' +
    '<img src="https://fixture.invalid/image.png" alt="Remote">' +
    '<img src="https://fixture.invalid/Quarter 4.png" alt="Spaced Remote">' +
    '<img src="https://fixture.invalid/Quarter%204.png" alt="Encoded Remote">' +
    '<img src="' + raster + '">' +
    '<table background="https://fixture.invalid/table.png"><tr><td>Body</td></tr></table>';
  for (const policy of ["received", "editable-quote", "editor-input", "editor-readback", "saved-compose", "send-preview"]) {
    for (const remoteImages of [false, true]) {
      const parent = f.document.createElement("div");
      const report = sanitizer.append(parent, html, policy, { remoteImages });
      const permitted = policy === "received" && remoteImages;
      const remoteImgs = Array.from(parent.querySelectorAll('img[src^="https:"]'));
      assert.equal(remoteImgs.length, permitted ? 3 : 0, policy);
      if (permitted) {
        assert.deepEqual(remoteImgs.map((el) => el.getAttribute("src")), [
          "https://fixture.invalid/image.png",
          "https://fixture.invalid/Quarter%204.png",
          "https://fixture.invalid/Quarter%204.png",
        ], policy);
        assert.equal(report.blockedRemoteImages, 0, policy);
      } else {
        assert.equal(report.blockedRemoteImages, 3, policy);
      }
      assert.equal(report.unsupportedImages, 0, policy);
      assert.equal(parent.querySelectorAll('img[src^="data:"]').length, 1, policy);
      assert.equal(Boolean(parent.querySelector("p").style.backgroundImage), permitted, policy);
      assert.equal(parent.querySelector("table").hasAttribute("background"), permitted, policy);
    }
  }
  const blocked = f.document.createElement("div");
  assert.throws(() => sanitizer.append(blocked, html, "unknown", { remoteImages: true }), /Unknown mail HTML policy/);
  assert.equal(blocked.childNodes.length, 0);
  f.context.longQuote = "<style>p{" + "color:red;".repeat(1000) + "}</style>" + '<p style="color:#193c34"><strong>Long quote row</strong></p>'.repeat(30);
  const quote = f.run('composeReplyQuoteMessage({ htmlBody: longQuote, textBody: "Available fallback", from: "Fixture" })');
  assert.equal(quote.quoteFormattingLimited, true);
  assert.equal(quote.querySelectorAll("blockquote p").length, 30);
  assert.equal(quote.querySelector("blockquote strong").textContent, "Long quote row");
  assert.equal(quote.querySelector("blockquote p").style.color, "rgb(25, 60, 52)");
  const emptyFallback = f.run('composeReplyQuoteMessage({ htmlBody: "<style>p{color:red}</style><script>evil()</script>", textBody: "Available fallback", from: "Fixture" })');
  assert.equal(emptyFallback.querySelector("blockquote").textContent, "Available fallback");
});

test("Edited rich reply and signature survive save, undo, and scheduled preview as the same body", async t => {
  const f = fixture(t);
  const editor = f.get("compose-editor");
  f.run(String.raw`
    state.composeMeta.kind = "reply";
    state.signatureText = "Fixture signature";
    state.signatureHtml = '<em class="signature">Fixture signature</em>';
    paintComposeEditor("Reply\n\nFixture signature", "");
    state.composeQuote = { email: { from: "Fixture sender", htmlBody:
      '<table><tr><td style="color:red" class="row">Old  text</td></tr></table><img src="https://fixture.invalid/image.png">' } };
    seedComposeReplyQuote({ kind: "reply" });
    $("compose-editor").querySelector("td").textContent = "Edited  quote";
    syncComposePlainFromEditor();
    call = async (channel, payload) => { calls.push({channel, payload}); return {draftId:"fixture-saved", draftRevision:"1"}; };
  `);
  assert.equal(await f.run("saveDraft()"), true);
  const saved = f.run("calls[0].payload.body");
  assert.match(saved, /Edited  quote/);
  assert.match(saved, /type="cite"/);
  assert.doesNotMatch(saved, /fixture\.invalid/);
  assert.equal((saved.match(/Fixture signature/g) || []).length, 1);
  f.run(`
    const recovered = outboxComposeSeed({ id: "pending", status: "pending" }, calls[0].payload);
    state.composeQuote = quoteStateFromSeed(recovered);
    paintComposeEditor(recovered.body, recovered.htmlBody);
    seedComposeReplyQuote(recovered);
    syncComposePlainFromEditor();
  `);
  assert.equal(editor.querySelectorAll("blockquote").length, 1);
  assert.equal(f.run("composePayload(composeAccount()).body"), saved);
  f.run(`
    ({ sendMail, scheduleMail } = deliveryHandlers);
    state.prefs.undoSend = 0;
    loadList = loadScheduled = async () => {};
    call = async (channel, payload) => {
      calls.push({ channel, payload });
      if (channel !== "mail:send" && channel !== "mail:scheduleSend") throw new Error("Unexpected IPC: " + channel);
      return { success: true };
    };
  `);
  for (const when of ["null", "new Date('2099-01-01T09:00:00Z')"]) {
    assert.equal(f.run("openComposePreview(" + when + ")"), true);
    assert.equal(f.run("previewDraftState.payload.body"), saved);
    assert.equal(f.body().querySelector("td").textContent, "Edited  quote");
    assert.equal(await f.run("confirmComposePreview()"), true);
  }
  assert.deepEqual(Array.from(f.run("calls"), ({channel, payload}) => [channel, payload.body]),
    [["mail:upsertDraft", saved], ["mail:send", saved], ["mail:scheduleSend", saved]]);
});

test("Forward stores escaped source text only and normalizes spacing before recovery", t => {
  const f = fixture(t);
  f.context.source = "Forwarded <b>source</b> & details\n  aligned  text";
  f.run('paintComposeEditor("Author", ""); state.composeQuote = { kind: "forward", text: source }; syncComposePlainFromEditor()');
  const original = f.run("composePayload(composeAccount())");
  f.context.original = original;
  assert.match(original.body, /Forwarded &lt;b&gt;source&lt;\/b&gt; &amp; details/);
  f.run('state.composeQuote = null; paintComposeEditor("", original.body)');
  assert.equal(f.get("compose-editor").querySelector("b"), null);
  assert.equal(f.run("composePayload(composeAccount()).body"), original.body);
});

test("Cancel is inert and send/schedule confirmation retains the captured HTML", async t => {
  const f = fixture(t);
  f.get("compose-editor").innerHTML = "<p><strong>Reviewed</strong></p>";
  f.run("openComposePreview(null); cancelComposePreview()");
  assert.equal(f.get("compose-preview").open, false);
  assert.equal(f.run("previewDraftState"), null);
  assert.equal(f.run("confirmed.length"), 0);
  f.run("openComposePreview(null)");
  const send = f.run("JSON.stringify(previewDraftState.payload)");
  await f.run("confirmComposePreview()");
  assert.equal(f.run("JSON.stringify(confirmed[0].payload)"), send);
  f.run("openComposePreview(new Date('2099-01-01T09:00:00Z'))");
  assert.equal(f.get("compose-preview-title").textContent, "Preview scheduled send");
  assert.equal(f.get("compose-preview-confirm").textContent, "Confirm schedule");
  assert.equal(f.body().querySelector("strong").textContent, "Reviewed");
  const scheduled = f.run("JSON.stringify(previewDraftState.payload)");
  await f.run("confirmComposePreview()");
  assert.equal(f.run("JSON.stringify(confirmed[1].payload)"), scheduled);
  assert.equal(f.run("confirmed[1].sendAt"), "2099-01-01T09:00:00.000Z");
  assert.equal(f.run("calls.length"), 0);
});

test("Review links keeps repeated occurrences and selects only the matching preview anchor", t => {
  const f = fixture(t);
  const repeated = "https://docs.fixture.invalid/a?token=" + "x".repeat(180) + "&part=two#section";
  const other = "http://docs.fixture.invalid/b#details";
  const link = (href, label) => `<a href="${href.replaceAll("&", "&amp;")}">${label}</a>`;
  f.get("compose-editor").innerHTML = "<p>Faraway opening " + "filler ".repeat(60) +
    `<br><i>Alpha</i> ${link(repeated, "<b>Re</b>view")} begins here.<br>` +
    `<span>Beta</span> ${link(other, "Review")} ends here.</p><p>Gamma ${link(repeated, "Review")}.</p>`;
  const location = f.document.defaultView.location.href;
  let opens = 0;
  let submits = 0;
  f.document.defaultView.open = () => { opens++; };
  f.get("compose-preview-form").addEventListener("submit", event => { event.preventDefault(); submits++; });

  assert.equal(f.run("openComposePreview(null)"), true);
  const frozen = f.run("JSON.stringify(previewDraftState.payload)");
  const review = f.get("compose-preview-links");
  assert.equal(review.previousElementSibling, f.body());
  assert.equal(review.hidden, false);
  assert.equal(review.open, false);
  assert.equal(f.document.activeElement, f.get("compose-preview-confirm"));
  assert.equal(review.querySelector("summary").textContent.trim(), "Review links 3");
  review.open = true;
  const rows = [...review.querySelectorAll("button")];
  const anchors = [...f.body().querySelectorAll("a")];
  const rowText = field => rows.map(row => row.querySelector(".preview-link-" + field).textContent);
  assert.deepEqual(rowText("label"), ["Review", "Review", "Review"]);
  assert.deepEqual(rowText("url"), [repeated, other, repeated]);
  assert.deepEqual(rowText("context"), ["Alpha Review begins here.", "Beta Review ends here.", "Gamma Review."]);
  assert.doesNotMatch(rowText("context")[0], /Faraway opening/);
  assert.equal(review.querySelector("a"), null);
  assert.ok(rows.every(row => row.type === "button"));

  const scrolled = [];
  let anchorClicks = 0;
  for (const anchor of anchors) {
    anchor.scrollIntoView = () => scrolled.push(anchor);
    anchor.addEventListener("click", event => { event.preventDefault(); anchorClicks++; });
  }
  rows[1].focus();
  rows[1].click();
  assert.equal(f.document.activeElement, rows[1]);
  assert.equal(f.body().querySelector("[data-preview-link-target]"), anchors[1]);
  rows[2].click();
  assert.deepEqual(scrolled, [anchors[1], anchors[2]]);
  assert.deepEqual([...f.body().querySelectorAll("[data-preview-link-target]")], [anchors[2]]);
  assert.deepEqual([...review.querySelectorAll('[aria-current="true"]')], [rows[2]]);
  assert.equal(anchors[2].href, repeated);
  assert.equal(anchors[2].target, "_blank");
  assert.equal(anchors[2].rel, "noopener noreferrer");
  assert.deepEqual([opens, submits, anchorClicks, f.run("calls.length"), f.run("confirmed.length")], [0, 0, 0, 0, 0]);
  assert.equal(f.document.defaultView.location.href, location);
  assert.equal(f.run("JSON.stringify(previewDraftState.payload)"), frozen);
});

test("Review links describes image targets and lists only real web anchors in the safe body", t => {
  const f = fixture(t);
  f.context.html = '<p>Before <a href="https://docs.fixture.invalid/image"><img alt="Map &amp; routes" src="' + raster + '"></a>' +
    '<br>Directions <a href="https://docs.fixture.invalid/blocked"><img src="https://track.fixture.invalid/pixel.png" width="20" height="20"></a>' +
    ' continue.</p><a href="mailto:help@fixture.invalid">Email</a><a href="javascript:void(0)">Unsafe</a>' +
    '<a href="/relative">Relative</a><a href="#fragment">Fragment</a><a href="https://[invalid">Invalid</a>' +
    '<p>https://docs.fixture.invalid/plain</p>';
  f.run("paintPreview({payload: {body: html}})");
  const list = f.get("compose-preview-link-list");
  assert.deepEqual([...list.querySelectorAll(".preview-link-label")].map(node => node.textContent),
    ["Image link (Map & routes)", "Image link"]);
  assert.match(list.lastElementChild.querySelector(".preview-link-context").textContent, /Directions Image link continue\./);
  assert.equal(f.body().querySelector(".mail-image-hold").getAttribute("role"), "img");
  assert.equal(f.body().querySelectorAll("img").length, 1);
  assert.equal(f.body().querySelector('a[href^="mailto:"]').textContent, "Email");
  assertInert(f.body());

  f.get("compose-editor").innerHTML = '<a href="https://docs.fixture.invalid/blocked"><img width="20" alt="Map" src="https://track.fixture.invalid/map.png"></a>';
  assert.equal(f.run("openComposePreview(null)"), true);
  assert.equal(list.querySelector(".preview-link-label").textContent, "Image link",
    "a blocked image stays recognizable after both compose and preview sanitization");
  assert.equal(f.body().querySelector("img"), null);

  f.context.html = '<p>Public text</p><div style="display:none"><a href="https://docs.fixture.invalid/hidden">Hidden copy</a></div>';
  f.run("paintPreview({payload: {body: html}})");
  list.querySelector("button").click();
  const marker = f.body().querySelector(".preview-link-location");
  assert.equal(marker.nextElementSibling.style.display, "none");
  assert.equal(marker.nextElementSibling.querySelector("a").hasAttribute("data-preview-link-target"), true);
  f.run("cancelComposePreview()");
  assert.equal(f.body().querySelector(".preview-link-location"), null);
});

test("Review links resets on repaint and cancellation and reopens with the scheduled snapshot", async t => {
  const f = fixture(t);
  const editor = f.get("compose-editor");
  const review = f.get("compose-preview-links");
  const list = f.get("compose-preview-link-list");
  const select = () => { review.open = true; list.querySelector("button").click(); };
  editor.innerHTML = '<a href="https://docs.fixture.invalid/original">Original</a>';
  assert.equal(f.run("openComposePreview(null)"), true);
  select();
  const retired = list.querySelector("button");
  retired.focus();
  editor.innerHTML = '<a href="https://docs.fixture.invalid/edited?x=1#new">Edited</a>';
  f.run("paintPreview(previewDraftState)");
  assert.equal(review.open, false);
  assert.equal(f.document.activeElement, review.querySelector("summary"));
  assert.equal(list.querySelector(".preview-link-label").textContent, "Original");
  retired.click();
  assert.equal(list.querySelector("[aria-current]"), null);
  assert.equal(f.body().querySelector("[data-preview-link-target]"), null);
  select();
  f.run("cancelComposePreview()");
  assert.equal(f.get("compose-preview").open, false);
  assert.equal(review.hidden, true);
  assert.equal(list.children.length, 0);
  assert.equal(f.body().querySelector("[data-preview-link-target]"), null);
  assert.equal(f.run("confirmed.length"), 0);

  assert.equal(f.run("openComposePreview(new Date('2099-01-01T09:00:00Z'))"), true);
  assert.equal(review.open, false);
  assert.equal(list.querySelector(".preview-link-url").textContent, "https://docs.fixture.invalid/edited?x=1#new");
  const scheduled = f.run("JSON.stringify(previewDraftState.payload)");
  select();
  await f.run("confirmComposePreview()");
  assert.equal(f.run("confirmed[0].kind"), "schedule");
  assert.equal(f.run("JSON.stringify(confirmed[0].payload)"), scheduled);
  editor.textContent = "A bare URL https://docs.fixture.invalid/plain";
  assert.equal(f.run("openComposePreview(null)"), true);
  assert.equal(review.hidden, true);
  assert.equal(list.children.length, 0);
  assert.equal(f.run("calls.length"), 0);
});

test("Bcc roster distinguishes missing, extra and exposed addresses using every captured recipient field", t => {
  const f = rosterFixture(t);
  f.get("compose-to").value = "Organizer <organizer@fixture.invalid>, Shared <ada@fixture.invalid>";
  f.get("compose-cc").value = "ada@fixture.invalid; bo@fixture.invalid";
  f.get("compose-bcc").value = "Shared <ada@fixture.invalid>, Shared <extra@fixture.invalid>";
  assert.equal(f.run("openComposePreview(null)"), true);
  f.compare("ada@fixture.invalid\nbo@fixture.invalid\nmissing@fixture.invalid");
  assert.equal(f.status.textContent, "1 missing, 1 extra in Bcc, 2 exposed in To or Cc.");
  assert.deepEqual(f.rows("Missing from draft"), ["missing@fixture.invalid"]);
  assert.deepEqual(f.rows("Extra in Bcc"), ["extra@fixture.invalid"]);
  assert.deepEqual(f.rows("Exposed in To or Cc"), ["ada@fixture.invalid — To, Cc, Bcc", "bo@fixture.invalid — Cc"]);
  assert.doesNotMatch(f.findings.textContent, /organizer|Manual review/);
});

test("Bcc roster matches reordered bare addresses and understands quoted and unquoted names in the preview", t => {
  const f = rosterFixture(t);
  f.get("compose-bcc").value = '"Lo, Ada; \\"A\\"" <ada.lo+tag@FIXTURE.invalid>; <bo@fixture.invalid>, Bo Kim <bo@fixture.invalid>, ';
  assert.equal(f.run("openComposePreview(null)"), true);
  f.compare(" bo@FIXTURE.INVALID \r\n\r\n ada.lo+tag@fixture.invalid\r\nbo@fixture.invalid");
  assert.equal(f.status.textContent, "Bcc matches the roster.");
  assert.equal(f.findings.hidden, true);
  assert.equal(f.check.type, "button");

  f.type("ada.lo@fixture.invalid");
  assert.equal(f.status.textContent, "");
  assert.equal(f.findings.childElementCount, 0);
  f.check.click();
  assert.deepEqual(f.rows("Missing from draft"), ["ada.lo@fixture.invalid"]);
  assert.ok(f.rows("Extra in Bcc").includes("ada.lo+tag@fixture.invalid"));
});

test("Bcc roster normalizes IDN domains to Punycode while preserving local-part case checks", t => {
  const f = rosterFixture(t);
  f.get("compose-bcc").value = "Hans <user@xn--mnchen-3ya.de>, Other <other@münchen.de>";
  assert.equal(f.run("openComposePreview(null)"), true);
  f.compare("user@münchen.de\nother@xn--mnchen-3ya.de");
  assert.equal(f.status.textContent, "Bcc matches the roster.");
  assert.equal(f.findings.hidden, true);

  f.get("compose-bcc").value = "User@münchen.de";
  assert.equal(f.run("openComposePreview(null)"), true);
  f.compare("user@xn--mnchen-3ya.de");
  assert.match(f.status.textContent, /^Manual review needed/);
  assert.deepEqual(f.rows("Manual review"), [
    "Local-part case differs: user@xn--mnchen-3ya.de / User@xn--mnchen-3ya.de.",
  ]);

  f.compare("user@münchen.de:8080\nuser@münchen.de/path");
  assert.match(f.status.textContent, /^Manual review needed/);
  assert.deepEqual(f.rows("Manual review"), [
    "Roster row 1 needs one bare email address.",
    "Roster row 2 needs one bare email address.",
  ]);
});

test("Bcc roster requires manual review for ambiguous case, malformed inputs or oversized paste", t => {
  const f = rosterFixture(t);
  f.get("compose-cc").value = 'Broken <cc@fixture.invalid> <still@fixture.invalid>';
  f.get("compose-bcc").value = 'Ada@fixture.invalid, "Unclosed <bad@fixture.invalid>';
  assert.equal(f.run("openComposePreview(null)"), true);
  f.compare(" \r\n\n ");
  assert.equal(f.status.textContent, "");
  assert.equal(f.findings.hidden, true);
  f.compare("Email\nada@FIXTURE.invalid\na@fixture.invalid\tb@fixture.invalid\na@fixture.invalid,b@fixture.invalid");
  assert.match(f.status.textContent, /^Manual review needed/);
  assert.deepEqual(f.rows("Manual review"), [
    "Roster row 1 needs one bare email address.", "Roster row 3 needs one bare email address.",
    "Roster row 4 needs one bare email address.", "Cc recipient 1 could not be read.",
    "Bcc recipient 2 could not be read.", "Local-part case differs: ada@fixture.invalid / Ada@fixture.invalid.",
  ]);
  assert.deepEqual(f.rows("Missing from draft"), []);
  assert.deepEqual(f.rows("Extra in Bcc"), []);
  f.compare("x".repeat(64_001));
  assert.match(f.status.textContent, /Manual review.*exceeds 64,000/);
  assert.equal(f.input.value.length, 64_001);
  assert.equal(f.findings.hidden, true);
});

test("Bcc roster follows preview lifetime and leaves send and schedule confirmation on the captured payload", async t => {
  const f = rosterFixture(t);
  const dialog = f.get("compose-preview");
  const confirm = f.get("compose-preview-confirm");
  const open = when => {
    assert.equal(f.run(`openComposePreview(${when})`), true);
    assert.equal(f.document.activeElement, confirm);
    assert.equal(confirm.disabled, false);
  };
  const empty = () => {
    assert.equal(f.panel.open, false);
    assert.equal(f.input.value, "");
    assert.equal(f.status.textContent, "");
    assert.equal(f.findings.childElementCount, 0);
  };
  const compare = () => f.compare("hidden@fixture.invalid");
  const close = () => dialog.dispatchEvent(new f.window.Event("close"));
  const settled = () => new Promise(resolve => setImmediate(resolve));

  open("null");
  compare();
  const frozen = f.run("JSON.stringify(previewDraftState.payload)");
  f.get("compose-bcc").value = "changed@fixture.invalid";
  f.run("paintPreview(previewDraftState)");
  assert.equal(f.panel.open, true);
  assert.equal(f.input.value, "hidden@fixture.invalid");
  assert.equal(f.status.textContent, "Bcc matches the roster.");
  f.check.click();
  assert.equal(f.status.textContent, "Bcc matches the roster.", "recheck uses the snapshot");
  f.get("compose-bcc").value = "hidden@fixture.invalid";
  f.input.focus();
  assert.equal(f.enter(f.input), true, "plain Enter keeps its textarea default");
  assert.equal(f.enter(f.input, { metaKey: true }), false);
  assert.equal(f.enter(f.check, { ctrlKey: true }), false);
  assert.equal(f.document.activeElement, f.input);
  assert.equal(f.run("confirmed.length"), 0);
  assert.equal(f.enter(confirm, { metaKey: true }), false);
  await settled();
  assert.equal(f.run("confirmed[0].kind"), "send");
  assert.equal(f.run("JSON.stringify(confirmed[0].payload)"), frozen);
  assert.equal(dialog.open, false);
  empty();

  open("new Date('2099-01-01T09:00:00Z')");
  empty();
  f.compare("pasted-only@fixture.invalid");
  const scheduled = f.run("JSON.stringify(previewDraftState.payload)");
  close(); // A prior native close event can arrive after reopening.
  assert.equal(f.input.value, "pasted-only@fixture.invalid");
  assert.equal(f.enter(f.input, { ctrlKey: true }), false);
  assert.equal(f.run("confirmed.length"), 1);
  confirm.click();
  await settled();
  assert.equal(f.run("confirmed[1].kind"), "schedule");
  assert.equal(f.run("confirmed[1].sendAt"), "2099-01-01T09:00:00.000Z");
  assert.equal(f.run("JSON.stringify(confirmed[1].payload)"), scheduled);
  assert.equal(dialog.open, false);
  empty();

  open("null");
  compare();
  f.get("compose-preview-cancel").click();
  empty();
  open("null");
  compare();
  assert.equal(dialog.dispatchEvent(new f.window.Event("cancel", { cancelable: true })), false);
  assert.equal(dialog.open, false);
  empty();
  open("null");
  compare();
  dialog.close();
  close();
  empty();
  assert.equal(f.run("previewDraftState"), null);
  assert.equal(f.run("confirmed.length"), 2);
  assert.equal(f.run("calls.length"), 0);
});

test("Plain text, entities and empty captured bodies stay distinct from HTML", t => {
  const f = fixture(t);
  const literal = "Two < three & four\nLiteral <b>text</b> and &copy;";
  f.context.literal = literal;
  f.run("writeComposeBody(literal); openComposePreview(null)");
  assert.equal(f.body().textContent, literal.replace("\n", ""));
  assert.equal(f.body().querySelectorAll("br").length, 1, "HTML send payload preserves the plain-text line break");
  assert.equal(f.body().querySelector("b"), null);
  f.run("paintPreview({body: literal})");
  assert.equal(f.body().querySelector(".is-plain").textContent, literal);
  f.run("paintPreview({body: 'Stale cache', payload: {body: ''}})");
  assert.equal(f.body().textContent, "(empty message)");
  f.run("paintPreview({body: ''})");
  assert.equal(f.body().textContent, "(empty message)");
  const pane = f.paintOutbox(queue("<p>&copy; &#x1F600; &#8364; &mdash; A&amp;B &lt;b&gt;literal&lt;/b&gt;</p>"));
  assert.equal(pane.querySelector(".body").textContent, "© 😀 € — A&B <b>literal</b>");
  assert.equal(pane.querySelector(".body b"), null);
  assert.equal(f.paintOutbox(queue("")).querySelector(".body").textContent, "(empty message)");
});

test("Outbox uses its saved HTML, keeps queue controls and shows files without mailbox actions", t => {
  const f = fixture(t);
  const row = queue("<h2>Queued</h2><p><b>Reviewed</b></p><table><tr><td>A</td><td>B</td></tr></table>", {
    cc: "copy@fixture.invalid", bcc: "hidden@fixture.invalid", attachments: [{ id: "file", storageUrl: "local:file", filename: "review.pdf", size: 12 }],
  });
  const saved = JSON.stringify(row);
  let pane = f.paintOutbox(row);
  assert.equal(pane.querySelector(".body b").textContent, "Reviewed");
  assert.equal(pane.querySelectorAll(".body td").length, 2);
  assert.equal(pane.querySelector(".outbox-files").textContent, "Files: review.pdf (12 B)");
  assert.match(pane.textContent, /Cc: copy@fixture.invalid/);
  assert.match(pane.textContent, /Bcc: hidden@fixture.invalid/);
  assert.equal(pane.querySelectorAll("button").length, 1);
  assert.equal(pane.querySelector("button").textContent, "Undo send");
  assert.equal(pane.querySelector("button").disabled, false);
  assert.equal(JSON.stringify(row), saved);
  pane = f.paintOutbox(queue("<p><i>Other account</i></p>", { accountId: "b", status: "sending" }));
  assert.equal(pane.querySelector(".body i").textContent, "Other account");
  assert.equal(pane.querySelector("button").textContent, "Sending…");
  assert.equal(pane.querySelector("button").disabled, true);
  assert.doesNotMatch(pane.textContent, /review.pdf|Reviewed/);
  pane = f.paintOutbox(queue("<p>Refreshed content</p>"));
  assert.equal(pane.querySelector(".body").textContent, "Refreshed content");
  assert.equal(f.run("calls.length"), 0);
});

test("Both previews sanitize active content and block external images regardless of reader permissions", t => {
  const f = fixture(t);
  const html = '<style>@import "https://track.fixture.invalid/import.css";p{color:#193c34;background-image:url("https://track.fixture.invalid/css.png")}</style>' +
    '<script>window.attack=1</script><iframe src="https://track.fixture.invalid/frame"></iframe><object data="https://track.fixture.invalid/object"></object>' +
    '<svg onload="window.attack=2"><script>window.attack=3</script></svg><form action="https://track.fixture.invalid/form"><input value="x"><button>fake send</button></form>' +
    '<p onclick="window.attack=4" style="position:fixed">Safe text</p><a href="javascript:window.attack=5">unsafe link</a>' +
    '<img src="https://track.fixture.invalid/pixel.png" onerror="window.attack=6" srcset="https://track.fixture.invalid/another.png 2x" width="1" height="1">' +
    '<table background="https://track.fixture.invalid/table.png"><tr><td>Cell</td></tr></table>' +
    '<img src="file:///fixture/private.png"><img src="data:image/svg+xml;base64,PHN2Zy8+"><img src="cid:unresolved" alt="cid fallback">' +
    '<img alt="Embedded raster" src="' + raster + '">';
  f.context.hostile = html;
  f.run("state.remoteAllowed.queued = true; state.prefs.images = true; paintPreview({payload:{body:hostile}})");
  for (const container of [f.body(), f.paintOutbox(queue(html))]) {
    const body = container.querySelector(".body");
    assertInert(body);
    assert.equal(body.querySelectorAll("img").length, 1);
    assert.equal(body.querySelector("img").src, raster);
    assert.match(body.textContent, /Safe text/);
    assert.match(body.textContent, /cid fallback/);
    assert.match(container.querySelector(".preview-remote-note").textContent, /Remote images are blocked/);
    assert.equal(container.querySelector('[data-action="remote"]'), null);
  }
  f.paintOutbox(queue("<p>Another item</p>", { accountId: "b" }));
  assert.equal(f.get("reader").querySelector(".preview-remote-note"), null);
  assert.equal(f.run("calls.length"), 0);
});

test("Features and preview help disclose formatting, remote blocking and attachment limits", t => {
  const f = fixture(t);
  f.run("paintFeatureCatalog(); showFeaturesTab('catalog')");
  const text = f.get("features-catalog").textContent;
  assert.match(text, /Preview Send and scheduled previews show safe HTML from the reviewed snapshot/);
  assert.match(text, /remote images remain blocked/);
  assert.match(text, /Attachment downloads are unavailable in Outbox/);
  assert.match(text, /Review links before sending/);
  assert.match(text, /highlight that occurrence in the message without opening the destination/);
  assert.match(text, /Check Bcc roster before sending/);
  assert.match(text, /closing the preview clears the roster/);
  const { readScriptManifest, scriptsForRole } = require("../renderer/window-scripts");
  const manifest = readScriptManifest(f.document);
  for (const role of ["main", "compose"]) {
    const scripts = scriptsForRole(role, manifest);
    assert.ok(scripts.indexOf("./compose-bcc-roster.js") >= 0);
    assert.ok(scripts.indexOf("./compose-bcc-roster.js") < scripts.indexOf("./app.js"));
  }
  assert.match(f.get("compose-preview-links").textContent, /highlight its location in the message without opening it/);
  assert.match(f.get("compose-preview").textContent, /Remote images stay blocked/);
});

test("attachment check is exact, bounded and conservative about declarations", () => {
  const names = (text, files = []) => attachmentReview.missing(text, files.map(filename => ({ filename }))).map(row => row.filename);
  assert.deepEqual(names('Attached are "July report.pdf", invoice.csv, and “Café notes.txt”.\n支出明細.xlsx is attached.\nAttached: invoice.csv.',
    ["Café notes.txt", "支出明細.xlsx", "Invoice.csv"]), ["July report.pdf", "invoice.csv"]);
  assert.deepEqual(names("Attached: Invoice.csv.", ["invoice.csv"]), ["Invoice.csv"]);
  assert.deepEqual(names("I’ve attached July.pdf.\nPlease find attached data.csv\nnotes.txt is attached."), ["July.pdf", "data.csv", "notes.txt"]);
  assert.deepEqual(names(String.raw`I will attach future.pdf.
Attached is maybe.pdf if approved.
Attached are data.csv and the photos I will send later.
Attached is the invoice.
Attached: old report.pdf
Please attach requested.pdf.
Please find attached https://example.test/linked.pdf.
Attached: /path/document.pdf.
Attached: document.pdf!
old.pdf is not attached.
On Tuesday, Ada wrote:
Attached: previous.pdf`), []);
  assert.deepEqual(names("> quoted\nAttached: also-quoted.pdf."), []);
  assert.deepEqual(names("Attached: ignored.pdf\n" + "x".repeat(32001)), []);
  assert.deepEqual(names(Array.from({length: 15}, (_, i) => `Attached: example-${i}.zip`).join("\n")).length, 8);
});

test("attachment warning uses the frozen authored body and remains advisory through confirmation", async t => {
  const f = fixture(t);
  f.run("wire()");
  f.get("compose-editor").innerHTML = '<p>Attached are <strong>Handoff-final.csv</strong> and guide.pdf.</p>' +
    '<div data-compose-reply-quote><p>Attached: original.pdf.</p></div><blockquote>Attached: pasted.pdf.</blockquote>' +
    '<div data-compose-signature>Attached: signature.pdf.</div><p hidden>Attached: invisible.pdf.</p><p style="visibility:hidden">Attached: invisible2.pdf.</p>' +
    '<p>I will attach photos.zip next week.</p>';
  f.get("compose-body").value = "Attached: stale.pdf.";
  f.run(`state.composeAttachments = [{id:'f',storageUrl:'local:f', filename:'guide.pdf',size:12}];
    state.composeQuote = {text:'Attached: history.pdf.'}`);
  assert.equal(f.run("openComposePreview(null)"), true);
  const section = f.get("compose-preview-attachment-review");
  assert.equal(section.hidden, false);
  assert.equal(section.textContent.includes("Attached are Handoff-final.csv and guide.pdf."), true);
  const list = f.get("compose-preview-attachment-review-items");
  assert.deepEqual([...list.querySelectorAll("strong")].map(node => node.textContent), ["Handoff-final.csv"]);
  assert.match(f.get("compose-preview-files").textContent, /guide.pdf/);
  const payload = f.run("JSON.stringify(previewDraftState.payload)");
  f.run("paintPreview(previewDraftState)");
  assert.deepEqual([...list.querySelectorAll("strong")].map(node => node.textContent), ["Handoff-final.csv"]);
  assert.equal(f.get("compose-preview-confirm").disabled, false);
  assert.equal(await f.run("confirmComposePreview()"), true);
  assert.equal(f.run("JSON.stringify(confirmed[0].payload)"), payload);
  assert.equal(section.hidden, true);
  assert.equal(list.children.length, 0);
  assert.equal(f.run("calls.length"), 0);
  f.get("compose-editor").innerHTML = '<p>Attached: next.pdf</p>';
  const scheduled = f.run("openComposePreview(new Date(Date.now() + 24*3600*1000))");
  assert.equal(scheduled, true);
  assert.equal(f.get("compose-preview-title").textContent, "Preview scheduled send");
  assert.match(list.textContent, /next.pdf/);
  f.get("compose-editor").innerHTML = '<p>Attached: edited.pdf</p>';
  f.run("paintPreview(previewDraftState)");
  assert.match(list.textContent, /next.pdf/);
  assert.doesNotMatch(list.textContent, /edited.pdf/);
  assert.equal(await f.run("confirmComposePreview()"), false);
  f.run("openComposePreview(null)");
  assert.match(list.textContent, /edited.pdf/);
  f.run("cancelComposePreview()");
  assert.equal(section.hidden, true);
  f.run("state.composeMeta.attachmentReviewUnverified = true; openComposePreview(null)");
  assert.equal(section.hidden, true);
  assert.equal(f.run("confirmed.length"), 1);
});

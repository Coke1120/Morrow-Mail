"use strict";

// Regression & real Headless Chrome CDP verification for SLICE-UX-3:
// 1. Tabular attachment preview (renderer/attachment-data-preview.{js,css}):
//    sticky thead in light/dark mode, row-number gutter, read-only "First row as headers" toggle
//    preserving 1 MiB / 100x32 caps, leading zeros, and formula-looking strings verbatim (zero XSS).
// 2. Compose table paste (renderer/compose-table-paste.{js,css}):
//    sparse-row auto-padding with MAX_CELLS budget enforcement, live "R rows × C columns" badge,
//    "First row is header" (<thead><th> vs <tbody><td>), unicode-bidi: plaintext, clean Cancel
//    cursor restoration, and :root[data-reduced-motion="1"] CSS parity.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const {
  resolveChromiumExecutable,
  launchCdpBrowser,
  waitForDevToolsUrl,
} = require("./lib/test-chromium");

const root = path.resolve(__dirname, "..");
const readLf = rel => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r?\n/g, "\n");

const indexHtml = readLf("renderer/index.html");
const sanitizerJs = readLf("renderer/mail-html-sanitizer.js");
const previewJs = readLf("renderer/attachment-data-preview.js");
const previewCss = readLf("renderer/attachment-data-preview.css");
const pasteJs = readLf("renderer/compose-table-paste.js");
const pasteCss = readLf("renderer/compose-table-paste.css");

function runStaticChecks() {
  // Security & XSS invariants on attachment-data-preview.js
  assert.doesNotMatch(
    previewJs,
    /\binnerHTML\b|\bouterHTML\b|\binsertAdjacentHTML\b/,
    "attachment-data-preview.js must never use HTML injection sinks",
  );
  assert.doesNotMatch(
    previewJs,
    /createElement\(\s*["']a["']\s*\)/,
    "attachment-data-preview.js must not create clickable <a> elements",
  );

  // Sticky header, row-number column, dark-mode opaque surfaces, and bidi isolation
  assert.match(previewCss, /thead th\s*\{[^}]*position:\s*sticky;[^}]*top:\s*0;/s);
  assert.match(previewCss, /counter-reset:\s*tabular-row;/);
  assert.match(previewCss, /content:\s*counter\(tabular-row\);/);
  assert.match(previewCss, /:root\[data-theme="dark"\]\s+#attachment-preview-data/);
  assert.match(previewCss, /unicode-bidi:\s*plaintext;/);

  // Compose paste reduced-motion parity & bidi isolation
  assert.match(
    pasteCss,
    /:root\[data-reduced-motion="1"\]\s+#compose-paste-table,\s*:root\[data-reduced-motion="1"\]\s+#compose-paste-table::backdrop,\s*:root\[data-reduced-motion="1"\]\s+#compose-paste-table-preview\s*\{[^}]*animation:\s*none\s*!important;[^}]*transition:\s*none\s*!important;/s,
    "compose-table-paste.css must align :root[data-reduced-motion='1'] with prefers-reduced-motion",
  );
  assert.match(pasteCss, /unicode-bidi:\s*plaintext;/);

  // Paired feature catalog JSON parity
  for (const id of ["900-tabular-attachment-preview.json", "900-compose-paste-table.json"]) {
    const product = JSON.parse(readLf(path.join("renderer/features", id)));
    const expected = JSON.parse(readLf(path.join("scripts/check-boot-path/features", id)));
    assert.deepEqual(
      [product.id, product.title, product.category, product.blurb],
      expected,
      `Feature manifest mismatch for ${id}`,
    );
  }
}

function runJsdomChecks() {
  // 1. Tabular preview Scenario A: 95-row CSV payout attachment + First row as headers toggle
  {
    const dom = new JSDOM(
      '<!doctype html><html><body><div id="attachment-preview-data" hidden></div><p id="attachment-preview-status" hidden></p></body></html>',
      { url: "http://127.0.0.1/renderer/index.html", runScripts: "outside-only" },
    );
    try {
      const { window } = dom;
      const { document } = window;
      vm.runInContext(previewJs, dom.getInternalVMContext());

      const panel = document.getElementById("attachment-preview-data");
      const status = document.getElementById("attachment-preview-status");

      const rows = [["Invoice", "Vendor", "Amount", "Formula"]];
      for (let i = 1; i < 95; i += 1) {
        rows.push([
          String(i).padStart(5, "0"),
          i === 1 ? "<img src=x onerror=alert(1)>" : `Vendor ${i}`,
          `$${(i * 12.5).toFixed(2)}`,
          `=SUM(A${i}:A${i + 4})`,
        ]);
      }
      const snapshotBefore = JSON.stringify(rows);

      window.morrowAttachmentDataPreview.render(
        { type: "csv", columns: 4, total: 95, rows },
        status,
      );

      assert.equal(panel.hidden, false);
      assert.equal(panel.firstElementChild.tagName, "TABLE");
      assert.equal(panel.querySelectorAll("thead th").length, 4);
      assert.deepEqual(
        Array.from(panel.querySelectorAll("thead th"), el => el.textContent),
        ["1", "2", "3", "4"],
      );
      assert.equal(panel.querySelectorAll("tbody tr").length, 95);
      assert.equal(panel.querySelectorAll("img").length, 0, "XSS payload must remain plain text");

      const toggle = panel.querySelector('input[type="checkbox"][data-tabular-header-toggle="1"]');
      assert.ok(toggle, "First row as headers toggle must be rendered for CSV");
      assert.equal(toggle.checked, false);

      // Toggle ON
      toggle.checked = true;
      toggle.dispatchEvent(new window.Event("change", { bubbles: true }));
      assert.deepEqual(
        Array.from(panel.querySelectorAll("thead th"), el => el.textContent),
        ["Invoice", "Vendor", "Amount", "Formula"],
      );
      assert.equal(panel.querySelectorAll("tbody tr").length, 94);
      const firstBodyCells = Array.from(panel.querySelectorAll("tbody tr")[0].querySelectorAll("td"), el => el.textContent);
      assert.deepEqual(firstBodyCells, ["00001", "<img src=x onerror=alert(1)>", "$12.50", "=SUM(A1:A5)"]);
      assert.equal(panel.querySelectorAll("img").length, 0);
      assert.equal(JSON.stringify(rows), snapshotBefore, "toggle must not mutate original rows");
      assert.match(status.textContent, /Showing 95 of 95 rows · 100-row preview limit\. First row shown as headers/);

      // Toggle OFF restores numeric headers and all 95 rows
      toggle.checked = false;
      toggle.dispatchEvent(new window.Event("change", { bubbles: true }));
      assert.deepEqual(
        Array.from(panel.querySelectorAll("thead th"), el => el.textContent),
        ["1", "2", "3", "4"],
      );
      assert.equal(panel.querySelectorAll("tbody tr").length, 95);
      assert.equal(panel.querySelector("tbody tr td").textContent, "Invoice");

      // 100x32 cap + shortened status preserved
      const wideRows = Array.from({ length: 100 }, (_, r) =>
        Array.from({ length: 32 }, (_, c) => (r === 0 && c === 0 ? "00123" : `R${r}C${c}`)),
      );
      window.morrowAttachmentDataPreview.render(
        { type: "tsv", columns: 32, total: 240, rows: wideRows, shortened: true },
        status,
      );
      assert.equal(panel.querySelector("caption").textContent, "TSV · Delimiter: tab");
      assert.equal(panel.querySelectorAll("thead th").length, 32);
      assert.equal(panel.querySelectorAll("tbody tr").length, 100);
      assert.match(status.textContent, /Showing 100 of 240 rows · 100-row preview limit\./);
      assert.match(status.textContent, /32 columns/);
    } finally {
      dom.window.close();
    }
  }

  // 2. Compose table paste: Scenario A (First row is header <th> vs <td>) & Scenario B (sparse rows + Cancel)
  {
    const dom = new JSDOM(indexHtml, {
      url: "http://127.0.0.1/renderer/index.html",
      runScripts: "outside-only",
    });
    try {
      const { window } = dom;
      const { document } = window;
      const ctx = dom.getInternalVMContext();
      window.TextEncoder = TextEncoder;
      for (const d of document.querySelectorAll("dialog")) {
        d.showModal = () => { d.open = true; };
        d.close = () => { d.open = false; };
      }
      vm.runInContext(sanitizerJs, ctx);
      vm.runInContext(pasteJs, ctx);

      const compose = document.getElementById("compose");
      const editor = document.getElementById("compose-editor");
      const toolbar = document.getElementById("compose-format") || compose;
      const openBtn = document.getElementById("compose-paste-table-open");
      const dialog = document.getElementById("compose-paste-table");
      const textarea = document.getElementById("compose-paste-table-text");
      const preview = document.getElementById("compose-paste-table-preview");
      const status = document.getElementById("compose-paste-table-status");
      const insertBtn = document.getElementById("compose-paste-table-insert");
      const cancelBtn = document.getElementById("compose-paste-table-cancel");
      const form = document.getElementById("compose-paste-table-form");

      compose.open = true;
      editor.innerHTML = "<p>Summary below:</p>";
      const sentinelRange = { id: "cursor-pos-1" };
      const restoredRanges = [];
      let lastInsertedHtml = "";
      document.execCommand = (cmd, _ui, html) => {
        assert.equal(cmd, "insertHTML");
        lastInsertedHtml = html;
        return true;
      };

      window.morrowComposeTablePaste.mount({
        compose,
        editor,
        toolbar,
        available: () => true,
        owner: () => "draft-1",
        authored: () => true,
        rememberRange: () => sentinelRange,
        restoreRange: (_ed, range) => { restoredRanges.push(range); },
        notify: msg => { throw new Error(`Unexpected notify: ${msg}`); },
      });

      const headerToggle = document.getElementById("compose-paste-table-header");
      const summaryBadge = document.getElementById("compose-paste-table-summary");
      assert.ok(headerToggle, "First row is header checkbox must be mounted");
      assert.ok(summaryBadge, "Live summary badge must be mounted");

      // Scenario B: Numbers sparse 6-row roster paste (rows 3 and 5 trimmed trailing tab, row 6 single non-empty cell)
      openBtn.click();
      assert.equal(dialog.open, true);
      const sparseRoster = [
        "Name\tRole\tNotes",
        "Alice\tLead\tVIP",
        "Bob\tEngineer",
        "Carol\tDesigner\t=SUM(A1:A5)",
        "Dave\tPM",
        "Eve",
      ].join("\n");
      const pasteEv = new window.Event("paste", { bubbles: true, cancelable: true });
      pasteEv.clipboardData = { getData: t => (t === "text/plain" ? sparseRoster : "") };
      textarea.dispatchEvent(pasteEv);

      assert.equal(insertBtn.disabled, false, "sparse Numbers roster must be accepted");
      assert.equal(preview.hidden, false);
      assert.equal(summaryBadge.hidden, false);
      assert.equal(summaryBadge.textContent, "6 rows × 3 columns");
      assert.match(status.textContent, /6 rows × 3 columns · Padded 3 shorter rows with empty cells\./);

      const previewRows = preview.querySelectorAll("tbody tr");
      assert.equal(previewRows.length, 6);
      assert.equal(preview.querySelectorAll("thead").length, 0);
      for (const tr of previewRows) {
        assert.equal(tr.querySelectorAll("td").length, 3, "every padded row must have 3 columns");
      }
      assert.equal(previewRows[2].cells[2].textContent, "");
      assert.equal(previewRows[3].cells[2].textContent, "=SUM(A1:A5)");
      assert.equal(previewRows[5].cells[0].textContent, "Eve");
      assert.equal(previewRows[5].cells[1].textContent, "");
      assert.equal(previewRows[5].cells[2].textContent, "");

      // Toggle "First row is header" ON -> preview switches to <thead><tr><th> + <tbody><tr><td>
      headerToggle.checked = true;
      headerToggle.dispatchEvent(new window.Event("change", { bubbles: true }));
      assert.equal(preview.querySelectorAll("thead tr th").length, 3);
      assert.deepEqual(
        Array.from(preview.querySelectorAll("thead tr th"), el => el.textContent),
        ["Name", "Role", "Notes"],
      );
      assert.equal(preview.querySelectorAll("tbody tr").length, 5);

      // Cancel must cleanly restore original cursor range and reset controls
      cancelBtn.click();
      assert.equal(dialog.open, false);
      assert.equal(restoredRanges.length, 1);
      assert.equal(restoredRanges[0], sentinelRange);
      assert.equal(headerToggle.checked, false);
      assert.equal(summaryBadge.hidden, true);

      // Scenario A: 5-row payout summary with "First row is header" enabled -> inserts <thead><th> + <tbody><td>
      openBtn.click();
      const summary5 = [
        "Vendor\tCode\tFormula",
        "Acme\t00123\t=SUM(B2:B5)",
        "Beacon\t00456\t+1+1",
        "Cedar\t00789\t<b>plain</b>",
        "Delta\t00999\t@note",
      ].join("\n");
      textarea.value = summary5;
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
      assert.equal(summaryBadge.textContent, "5 rows × 3 columns");
      assert.equal(status.textContent, "5 rows × 3 columns");
      headerToggle.checked = true;
      headerToggle.dispatchEvent(new window.Event("change", { bubbles: true }));
      form.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));

      assert.match(lastInsertedHtml, /<thead><tr><th>Vendor<\/th><th>Code<\/th><th>Formula<\/th><\/tr><\/thead>/);
      assert.match(lastInsertedHtml, /<tbody><tr><td>Acme<\/td><td>00123<\/td><td>=SUM\(B2:B5\)<\/td><\/tr>/);
      assert.ok(lastInsertedHtml.includes("&lt;b&gt;plain&lt;/b&gt;"), "HTML-looking cell text must be escaped");
      assert.doesNotMatch(lastInsertedHtml, /\sstyle=/i, "inserted table must not emit raw inline style attrs");

      // With "First row is header" OFF -> inserts <tbody><td> only (no <thead>/<th>)
      openBtn.click();
      textarea.value = "A\tB\n1\t2";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
      assert.equal(headerToggle.checked, false);
      form.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
      assert.doesNotMatch(lastInsertedHtml, /<thead|<th\b/i);
      assert.match(lastInsertedHtml, /<tbody><tr><td>A<\/td><td>B<\/td><\/tr><tr><td>1<\/td><td>2<\/td><\/tr><\/tbody>/);

      // Post-padding MAX_CELLS (2000) budget enforcement: 150 rows × 20 cols = 3000 > 2000
      openBtn.click();
      const wideHeader = Array.from({ length: 20 }, (_, i) => `C${i + 1}`).join("\t");
      const sparseBody = Array.from({ length: 149 }, (_, i) => `R${i}\tV${i}`).join("\n");
      textarea.value = `${wideHeader}\n${sparseBody}`;
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
      assert.equal(insertBtn.disabled, true, "padded cell count exceeding 2000 must be rejected");
      assert.match(status.textContent, /2,000 cells/);

      // Blank tabless lines remain rejected
      textarea.value = "a\tb\n\n1\t2";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
      assert.equal(insertBtn.disabled, true);
      assert.equal(status.textContent, "Row 2 has 1 cells. Expected 2.");

      // IME Escape guard
      const imeEsc = new window.KeyboardEvent("keydown", { key: "Escape", cancelable: true });
      Object.defineProperty(imeEsc, "isComposing", { value: true });
      dialog.dispatchEvent(imeEsc);
      assert.equal(imeEsc.defaultPrevented, true, "Escape during IME composition must be ignored");
      cancelBtn.click();
    } finally {
      dom.window.close();
    }
  }
}

async function runCdpChecks() {
  const requireCdp = process.argv.includes("--cdp");
  const chromePath = resolveChromiumExecutable({ required: requireCdp });
  if (!chromePath) {
    console.log("compose-table-paste-ux: Headless Chrome skipped (no Playwright Chromium binary found)");
    return null;
  }

  const server = http.createServer((req, res) => {
    const clean = (req.url || "/").split("?")[0];
    if (clean === "/__ux3_harness.html") {
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end(`<!doctype html>
<html>
<head>
  <meta charset="utf-8" />
  <link rel="stylesheet" href="/renderer/app.css" />
  <link rel="stylesheet" href="/renderer/attachment-data-preview.css" />
  <link rel="stylesheet" href="/renderer/compose-table-paste.css" />
</head>
<body>
  <div id="attachment-preview-stage" style="height: 360px; width: 720px; overflow: auto;">
    <div id="attachment-preview-data" hidden></div>
  </div>
  <p id="attachment-preview-status" hidden></p>
  <dialog id="compose" open>
    <div id="compose-format">
      <button type="button" id="compose-paste-table-open">Paste as table</button>
    </div>
    <div id="compose-editor" contenteditable="true"><p>Hello world</p></div>
  </dialog>
  <dialog id="compose-paste-table" aria-labelledby="compose-paste-table-title">
    <form id="compose-paste-table-form">
      <h2 id="compose-paste-table-title">Paste as table</h2>
      <label for="compose-paste-table-text">Tab-separated text</label>
      <textarea id="compose-paste-table-text" rows="3" spellcheck="false"></textarea>
      <p class="hint" id="compose-paste-table-status" role="status"></p>
      <div id="compose-paste-table-preview" role="region" aria-label="Table preview" tabindex="0" hidden></div>
      <div class="row">
        <button type="submit" class="primary" id="compose-paste-table-insert" disabled>Insert table</button>
        <button type="button" class="ghost" id="compose-paste-table-cancel">Cancel</button>
      </div>
    </form>
  </dialog>
  <script src="/renderer/mail-html-sanitizer.js"></script>
  <script src="/renderer/attachment-data-preview.js"></script>
  <script src="/renderer/compose-table-paste.js"></script>
</body>
</html>`);
      return;
    }
    const fp = path.join(root, clean.replace(/^\/+/, ""));
    if (!fp.startsWith(root) || !fs.existsSync(fp)) {
      res.writeHead(404);
      res.end();
      return;
    }
    const ct = fp.endsWith(".css") ? "text/css" : fp.endsWith(".js") ? "text/javascript" : "text/html";
    res.writeHead(200, { "Content-Type": `${ct}; charset=utf-8` });
    fs.createReadStream(fp).pipe(res);
  });

  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}`;
  const session = launchCdpBrowser({
    executablePath: chromePath,
    args: ["--headless=new", "--disable-gpu", "--no-sandbox", "--remote-debugging-port=0", "about:blank"],
    profilePrefix: "morrow-cdp-ux3-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });

  let ws;
  try {
    const wsUrl = await waitForDevToolsUrl({
      child: session.chrome,
      userDataDir: session.userDataDir,
      timeoutMs: 15000,
    });
    const browserHttp = wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "");
    const targetRes = await fetch(
      `${browserHttp}/json/new?${encodeURIComponent(`${baseUrl}/__ux3_harness.html`)}`,
      { method: "PUT" },
    );
    const target = await targetRes.json();
    ws = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });

    let nextId = 1;
    const pending = new Map();
    const errors = [];
    ws.addEventListener("message", event => {
      const msg = JSON.parse(event.data);
      if (msg.id && pending.has(msg.id)) {
        const { resolve, reject } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else resolve(msg.result);
      } else if (msg.method === "Runtime.exceptionThrown") {
        errors.push(msg.params?.exceptionDetails?.text || "Runtime.exceptionThrown");
      }
    });

    const cdp = (method, params = {}) => new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    await cdp("Page.enable");
    await cdp("Runtime.enable");
    await new Promise(resolve => setTimeout(resolve, 400));

    const runInPage = () => {
      const stage = document.getElementById("attachment-preview-stage");
      const status = document.getElementById("attachment-preview-status");

      // Scenario A: 95-row CSV payout preview in Light & Dark mode
      const rows = [["Invoice", "Vendor", "Amount", "Formula"]];
      for (let i = 1; i < 95; i += 1) {
        rows.push([String(i).padStart(5, "0"), `Vendor ${i}`, `$${(i * 10).toFixed(2)}`, "=SUM(A1:A5)"]);
      }
      window.morrowAttachmentDataPreview.render({ type: "csv", columns: 4, total: 95, rows }, status);

      const headerToggle = document.querySelector('#attachment-preview-data input[data-tabular-header-toggle="1"]');
      headerToggle.click();
      const th0 = document.querySelector("#attachment-preview-data thead th");
      const tr80 = document.querySelectorAll("#attachment-preview-data tbody tr")[79];
      stage.scrollTop = tr80.offsetTop - 40;
      const stageRect = stage.getBoundingClientRect();
      const thRectLight = th0.getBoundingClientRect();
      const thStyleLight = getComputedStyle(th0);
      const thPosition = thStyleLight.position;
      const thBgLight = thStyleLight.backgroundColor;
      const thColorLight = thStyleLight.color;
      const theadBeforeLight = getComputedStyle(document.querySelector("#attachment-preview-data thead tr"), "::before");
      const theadBeforeContent = theadBeforeLight.content;
      const theadBeforeDisplay = theadBeforeLight.display;
      const tbodyBeforeLight = getComputedStyle(tr80, "::before");
      const tbodyBeforeDisplay = tbodyBeforeLight.display;

      // Switch to dark mode and measure opaque surface + contrast
      document.documentElement.dataset.theme = "dark";
      const thStyleDark = getComputedStyle(th0);
      const thBgDark = thStyleDark.backgroundColor;
      const thColorDark = thStyleDark.color;
      const tbodyBeforeDark = getComputedStyle(tr80, "::before");
      const tbodyBeforeBgDark = tbodyBeforeDark.backgroundColor;
      const firstBodyLeadingZero = document.querySelector("#attachment-preview-data tbody tr td").textContent;
      const firstBodyFormula = document.querySelectorAll("#attachment-preview-data tbody tr")[0].querySelectorAll("td")[3].textContent;

      // Scenario B: Compose sparse 6-row paste, header toggle, unicode-bidi, Cancel cursor restore, reduced motion
      const compose = document.getElementById("compose");
      const editor = document.getElementById("compose-editor");
      const toolbar = document.getElementById("compose-format");
      const pNode = editor.querySelector("p").firstChild;
      const origRange = document.createRange();
      origRange.setStart(pNode, 5);
      origRange.setEnd(pNode, 5);
      const sel = window.getSelection();
      sel.removeAllRanges();
      sel.addRange(origRange);
      editor.focus();

      window.morrowComposeTablePaste.mount({
        compose,
        editor,
        toolbar,
        available: () => true,
        owner: () => "draft-cdp-1",
        authored: () => true,
        rememberRange: () => {
          const s = window.getSelection();
          return s && s.rangeCount ? s.getRangeAt(0).cloneRange() : null;
        },
        restoreRange: (ed, r) => {
          ed.focus();
          if (r) {
            const s = window.getSelection();
            s.removeAllRanges();
            s.addRange(r);
          }
        },
        notify: msg => { throw new Error(msg); },
      });

      document.getElementById("compose-paste-table-open").click();
      const ta = document.getElementById("compose-paste-table-text");
      ta.value = [
        "Name\tRole\tNotes",
        "Alice\tLead\tVIP",
        "Bob\tEngineer",
        "Carol\tDesigner\t=SUM(A1:A5)",
        "Dave\tPM",
        "Eve\tQA\t00123",
      ].join("\n");
      ta.dispatchEvent(new Event("input", { bubbles: true }));

      const badgeText = document.getElementById("compose-paste-table-summary").textContent;
      const insertDisabled = document.getElementById("compose-paste-table-insert").disabled;
      const pasteHeaderToggle = document.getElementById("compose-paste-table-header");
      pasteHeaderToggle.click();
      const previewTh = document.querySelector("#compose-paste-table-preview thead th");
      const previewTd = document.querySelector("#compose-paste-table-preview tbody td");
      const previewThBidi = getComputedStyle(previewTh).unicodeBidi;
      const previewTdBidi = getComputedStyle(previewTd).unicodeBidi;

      // Reduced motion parity check
      document.documentElement.dataset.reducedMotion = "1";
      const dialogReducedAnim = getComputedStyle(document.getElementById("compose-paste-table")).animationName;
      const previewReducedAnim = getComputedStyle(document.getElementById("compose-paste-table-preview")).animationName;
      const previewReducedTrans = getComputedStyle(document.getElementById("compose-paste-table-preview")).transitionDuration;

      // Cancel restores cursor offset cleanly
      document.getElementById("compose-paste-table-cancel").click();
      const restoredSel = window.getSelection();
      const restoredOffset = restoredSel && restoredSel.rangeCount ? restoredSel.getRangeAt(0).startOffset : -1;
      const restoredActiveIsEditor = document.activeElement === editor;

      // Submit with First row is header ON inserts <thead><th> + <tbody><td> into editor
      document.getElementById("compose-paste-table-open").click();
      ta.value = "Col1\tCol2\n00123\t=SUM(A1:A5)";
      ta.dispatchEvent(new Event("input", { bubbles: true }));
      document.getElementById("compose-paste-table-header").click();
      document.getElementById("compose-paste-table-form").requestSubmit();

      const insertedTheadTh = editor.querySelectorAll("table thead th").length;
      const insertedTbodyTd = editor.querySelectorAll("table tbody td").length;
      const insertedFormula = editor.querySelectorAll("table tbody td")[1]?.textContent || "";

      return {
        thText: th0.textContent,
        thPosition,
        thDeltaTopAtRow80: Math.round(thRectLight.top - stageRect.top),
        thBgLight,
        thColorLight,
        thBgDark,
        thColorDark,
        theadBeforeContent,
        theadBeforeDisplay,
        tbodyBeforeDisplay,
        tbodyBeforeBgDark,
        firstBodyLeadingZero,
        firstBodyFormula,
        badgeText,
        insertDisabled,
        previewThBidi,
        previewTdBidi,
        dialogReducedAnim,
        previewReducedAnim,
        previewReducedTrans,
        restoredOffset,
        restoredActiveIsEditor,
        insertedTheadTh,
        insertedTbodyTd,
        insertedFormula,
      };
    };

    const evalRes = await cdp("Runtime.evaluate", {
      expression: `(${runInPage.toString()})()`,
      awaitPromise: true,
      returnByValue: true,
    });
    if (evalRes.exceptionDetails) {
      throw new Error(evalRes.exceptionDetails.exception?.description || evalRes.exceptionDetails.text);
    }
    const m = evalRes.result.value;
    assert.deepEqual(errors, [], `Unexpected page runtime errors: ${errors.join("; ")}`);
    assert.equal(m.thText, "Invoice");
    assert.equal(m.thPosition, "sticky");
    assert.ok(m.thDeltaTopAtRow80 >= -2 && m.thDeltaTopAtRow80 <= 4, `sticky header must pin at stage top (got ${m.thDeltaTopAtRow80}px)`);
    assert.equal(m.thBgLight, "rgb(231, 240, 234)");
    assert.equal(m.thBgDark, "rgb(44, 51, 48)");
    assert.equal(m.thColorDark, "rgb(255, 255, 255)");
    assert.equal(m.theadBeforeContent, '"#"');
    assert.equal(m.theadBeforeDisplay, "table-cell");
    assert.equal(m.tbodyBeforeDisplay, "table-cell");
    assert.equal(m.tbodyBeforeBgDark, "rgb(37, 41, 40)");
    assert.equal(m.firstBodyLeadingZero, "00001");
    assert.equal(m.firstBodyFormula, "=SUM(A1:A5)");
    assert.equal(m.badgeText, "6 rows × 3 columns");
    assert.equal(m.insertDisabled, false);
    assert.equal(m.previewThBidi, "plaintext");
    assert.equal(m.previewTdBidi, "plaintext");
    assert.equal(m.dialogReducedAnim, "none");
    assert.equal(m.previewReducedAnim, "none");
    assert.equal(m.previewReducedTrans, "0s");
    assert.equal(m.restoredOffset, 5);
    assert.equal(m.restoredActiveIsEditor, true);
    assert.equal(m.insertedTheadTh, 2);
    assert.equal(m.insertedTbodyTd, 2);
    assert.equal(m.insertedFormula, "=SUM(A1:A5)");
    return m;
  } finally {
    try { ws?.close(); } catch {}
    await session.close();
    server.close();
  }
}

(async () => {
  runStaticChecks();
  runJsdomChecks();
  const cdpMetrics = await runCdpChecks();
  console.log(
    `check-compose-table-paste-ux-ok (static + jsdom${cdpMetrics ? ` + cdp: ${JSON.stringify(cdpMetrics)}` : ""})`,
  );
})().catch(err => {
  console.error(err);
  process.exit(1);
});

(() => {
  "use strict";

  const MAX_BYTES = 128 * 1024;
  const MAX_ROWS = 200;
  const MAX_COLUMNS = 20;
  const MAX_CELLS = 2000;
  const SVG_NS = "http://www.w3.org/2000/svg";
  const noTable = "Copy at least two spreadsheet columns and paste here.";
  const tooLarge = "Limit: 200 rows, 20 columns, 2,000 cells (128 KiB).";

  function createTableIcon() {
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", "ico ico-format");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", "16");
    svg.setAttribute("height", "16");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    const rect = document.createElementNS(SVG_NS, "rect");
    rect.setAttribute("class", "ico-p");
    rect.setAttribute("x", "3");
    rect.setAttribute("y", "4");
    rect.setAttribute("width", "18");
    rect.setAttribute("height", "16");
    rect.setAttribute("rx", "2");
    const rowLine = document.createElementNS(SVG_NS, "path");
    rowLine.setAttribute("class", "ico-p ico-table-line");
    rowLine.setAttribute("d", "M3 10h18M3 15h18");
    const colLine = document.createElementNS(SVG_NS, "path");
    colLine.setAttribute("class", "ico-p");
    colLine.setAttribute("d", "M9 4v16M15 4v16");
    svg.append(rect, rowLine, colLine);
    return svg;
  }

  function parse(text) {
    if (!text?.includes("\t")) return { error: noTable };
    if (text.length > MAX_BYTES || new TextEncoder().encode(text).length > MAX_BYTES) return { error: tooLarge };

    const input = text.replace(/\r\n?/g, "\n");
    const rows = [];
    const pendingBlankRows = [];
    let cells = [];
    let value = "";
    let quoted = false;
    let rowQuoted = false;
    let start = true;
    let cellCount = 0;
    for (let i = 0; i <= input.length; i += 1) {
      const char = input[i];
      const next = input[i + 1];
      if (quoted) {
        if (char === undefined) return { error: "A quoted cell is unfinished. Copy the cells again." };
        if (char === '"' && next === '"') { value += '"'; i += 1; }
        else if (char === '"' && (next === undefined || next === "\t" || next === "\n")) quoted = false;
        else if (char === '"') return { error: "A quoted cell contains unescaped text. Copy the cells again." };
        else value += char;
      } else if (char === '"' && start) {
        quoted = true;
        rowQuoted = true;
        start = false;
      } else if (char === "\t" || char === "\n" || char === undefined) {
        if (char === undefined && start && !cells.length && rows.length) break;
        if (char !== "\t") {
          const isBlankTailLine = rows.length > 0 && !cells.length && !rowQuoted && !value.trim();
          if (isBlankTailLine) {
            if (char === "\n") pendingBlankRows.push(value);
            value = "";
            start = true;
            continue;
          }
          for (const blank of pendingBlankRows) {
            cellCount += 1;
            if (cellCount > MAX_CELLS || rows.length + 1 > MAX_ROWS) return { error: tooLarge };
            rows.push([blank]);
          }
          pendingBlankRows.length = 0;
        }
        cells.push(value);
        cellCount += 1;
        if (cells.length > MAX_COLUMNS || cellCount > MAX_CELLS) return { error: tooLarge };
        value = "";
        start = true;
        if (char !== "\t") {
          rows.push(cells);
          cells = [];
          rowQuoted = false;
          if (rows.length > MAX_ROWS) return { error: tooLarge };
        }
      } else {
        value += char;
        start = false;
      }
    }

    if (!rows.length || (rows[0].length === 1 && !rows[0][0].trim())) {
      return { error: noTable };
    }

    let width = 0;
    for (const row of rows) {
      if (row.length > width) width = row.length;
    }
    if (width < 2) return { error: noTable };

    const blankRow = rows.findIndex(row => row.length === 1 && !row[0].trim());
    if (blankRow !== -1) {
      return { error: `Row ${blankRow + 1} has ${rows[blankRow].length} cells. Expected ${width}.` };
    }

    if (width > MAX_COLUMNS || rows.length * width > MAX_CELLS) {
      return { error: tooLarge };
    }

    let paddedRows = 0;
    const normalized = rows.map(row => {
      if (row.length === width) return row;
      paddedRows += 1;
      return row.concat(Array(width - row.length).fill(""));
    });
    return { rows: normalized, columns: width, paddedRows };
  }

  function fillCell(cell, value) {
    String(value ?? "").split("\n").forEach((line, index) => {
      if (index) cell.append(document.createElement("br"));
      cell.append(line);
    });
  }

  function createTable(rows, options = {}) {
    const firstRowIsHeader = Boolean(options?.firstRowIsHeader);
    const table = document.createElement("table");
    table.className = "compose-pasted-table";
    table.setAttribute("cellspacing", "0");
    table.setAttribute("cellpadding", "6");

    if (firstRowIsHeader && rows.length > 0) {
      const head = table.createTHead();
      const headRow = head.insertRow();
      for (const value of rows[0]) {
        const th = document.createElement("th");
        th.scope = "col";
        fillCell(th, value);
        headRow.append(th);
      }
      if (rows.length > 1) {
        const body = table.createTBody();
        for (let r = 1; r < rows.length; r += 1) {
          const tr = body.insertRow();
          for (const value of rows[r]) {
            fillCell(tr.insertCell(), value);
          }
        }
      }
      return table;
    }

    const body = table.createTBody();
    for (const row of rows) {
      const tr = body.insertRow();
      for (const value of row) {
        fillCell(tr.insertCell(), value);
      }
    }
    return table;
  }

  function restoreQuoteStyles(editor) {
    const apply = window.morrowMailSanitizer?.applyEditorStyle;
    if (!apply || typeof editor.querySelectorAll !== "function") return;
    for (const node of editor.querySelectorAll("[data-compose-reply-quote][data-mail-style], [data-compose-reply-quote] [data-mail-style]")) {
      if (node.hasAttribute("style")) continue;
      const css = node.getAttribute("data-mail-style");
      if (css) apply(node, css);
    }
  }

  function ensureOptionsBar(preview) {
    let optionsRow = document.getElementById("compose-paste-table-options");
    let headerToggle = document.getElementById("compose-paste-table-header");
    let summaryBadge = document.getElementById("compose-paste-table-summary");
    if (optionsRow && headerToggle && summaryBadge) {
      return { optionsRow, headerToggle, summaryBadge };
    }

    optionsRow = document.createElement("div");
    optionsRow.id = "compose-paste-table-options";
    optionsRow.className = "compose-paste-table-options";
    optionsRow.hidden = true;

    const label = document.createElement("label");
    label.className = "compose-paste-table-header-toggle";
    label.htmlFor = "compose-paste-table-header";

    headerToggle = document.createElement("input");
    headerToggle.type = "checkbox";
    headerToggle.id = "compose-paste-table-header";
    headerToggle.checked = false;

    const labelText = document.createElement("span");
    labelText.textContent = "First row is header";
    label.append(headerToggle, labelText);

    summaryBadge = document.createElement("span");
    summaryBadge.id = "compose-paste-table-summary";
    summaryBadge.className = "compose-paste-table-badge";
    summaryBadge.setAttribute("aria-live", "polite");
    summaryBadge.hidden = true;

    optionsRow.append(label, summaryBadge);
    if (preview && preview.parentNode) {
      preview.parentNode.insertBefore(optionsRow, preview);
    }
    return { optionsRow, headerToggle, summaryBadge };
  }

  function mount({ compose, editor, toolbar, available, owner, authored, rememberRange, restoreRange, notify }) {
    const $ = id => document.getElementById(id);
    const trigger = $("compose-paste-table-open");
    const dialog = $("compose-paste-table");
    const input = $("compose-paste-table-text");
    const preview = $("compose-paste-table-preview");
    const message = $("compose-paste-table-status");
    const insert = $("compose-paste-table-insert");
    const title = $("compose-paste-table-title");
    if (title && !title.querySelector("svg.ico")) {
      title.prepend(createTableIcon());
    }
    let busyOverlay = dialog.querySelector(".compose-paste-table-busy");
    if (!busyOverlay) {
      busyOverlay = document.createElement("div");
      busyOverlay.className = "compose-paste-table-busy";
      busyOverlay.setAttribute("role", "status");
      busyOverlay.setAttribute("aria-live", "polite");
      busyOverlay.hidden = true;
      const spinner = document.createElement("span");
      spinner.className = "compose-paste-table-spin";
      spinner.setAttribute("aria-hidden", "true");
      const label = document.createElement("span");
      label.textContent = "Reading clipboard…";
      busyOverlay.append(spinner, label);
      dialog.append(busyOverlay);
    }
    function setBusy(active) {
      busyOverlay.hidden = !active;
      if (active) dialog.setAttribute("aria-busy", "true");
      else dialog.removeAttribute("aria-busy");
    }
    const { optionsRow, headerToggle, summaryBadge } = ensureOptionsBar(preview);
    let remembered = null;
    let operation = null;

    editor.addEventListener("focusout", () => {
      remembered = { range: rememberRange(editor), owner: owner() };
    });
    compose.addEventListener("focusin", event => {
      if (event.target !== editor && !toolbar.contains(event.target)) remembered = null;
    });

    function current(target) {
      return target && target === operation && target.owner === owner() && target.html === editor.innerHTML
        && authored(editor, target.range);
    }

    function resetControls() {
      headerToggle.checked = false;
      optionsRow.hidden = true;
      summaryBadge.textContent = "";
      summaryBadge.hidden = true;
    }

    function renderPreview() {
      if (!operation?.rows) {
        preview.replaceChildren();
        return;
      }
      preview.replaceChildren(createTable(operation.rows, { firstRowIsHeader: headerToggle.checked }));
    }

    function show(text) {
      const result = parse(text);
      operation.rows = result.rows || null;
      operation.paddedRows = result.paddedRows || 0;
      insert.disabled = !result.rows;
      preview.hidden = !result.rows;
      optionsRow.hidden = !result.rows;
      if (result.rows) {
        const rowWord = result.rows.length === 1 ? "row" : "rows";
        const summary = `${result.rows.length} ${rowWord} × ${result.columns} columns`;
        summaryBadge.textContent = summary;
        summaryBadge.hidden = false;
        message.textContent = result.paddedRows
          ? `${summary} · Padded ${result.paddedRows} shorter ${result.paddedRows === 1 ? "row" : "rows"} with empty cells.`
          : summary;
        renderPreview();
      } else {
        summaryBadge.textContent = "";
        summaryBadge.hidden = true;
        preview.replaceChildren();
        message.textContent = result.error;
      }
    }

    function close(options = {}) {
      const op = operation;
      const restore = options.restoreFocus !== false && current(op);
      const range = op?.range;
      const finalize = () => {
        if (operation !== op) return;
        setBusy(false);
        operation = null;
        input.value = "";
        preview.replaceChildren();
        resetControls();
        if (restore) restoreRange(editor, range);
      };
      if (!dialog.open) {
        finalize();
        return Promise.resolve();
      }
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      const closing = motion?.closeModal
        ? motion.closeModal(dialog, options.immediate ? { immediate: true } : undefined)
        : (dialog.close(), Promise.resolve());
      if (!dialog.open) {
        finalize();
        return closing;
      }
      return closing.then(() => {
        if (!dialog.open) finalize();
      });
    }

    headerToggle.addEventListener("change", () => {
      if (!operation?.rows || dialog.dataset.closing === "1") return;
      renderPreview();
    });

    trigger.addEventListener("click", async () => {
      if (!available()) return;
      if (dialog.open && dialog.dataset.closing !== "1") return;
      const range = document.activeElement === editor ? rememberRange(editor)
        : remembered?.owner === owner() ? remembered.range : rememberRange(editor);
      if (!authored(editor, range)) return notify("Click inside the message body to paste a table.");
      const target = { range, owner: owner(), html: editor.innerHTML, edited: false, rows: null, paddedRows: 0 };
      operation = target;
      preview.hidden = true;
      insert.disabled = true;
      resetControls();
      message.textContent = noTable;
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      if (motion?.openModal) motion.openModal(dialog);
      else if (!dialog.open) dialog.showModal();
      input.focus();
      if (typeof navigator !== "undefined" && typeof navigator.clipboard?.readText === "function") {
        setBusy(true);
        try {
          const text = await navigator.clipboard.readText();
          if (current(target) && !target.edited && text?.includes("\t")) {
            if (text.length <= MAX_BYTES) input.value = text;
            show(text);
          }
        } catch { /* The focused field still accepts native plain-text paste. */ }
        finally {
          if (operation === target || !dialog.open) setBusy(false);
        }
      }
    });

    input.addEventListener("input", () => {
      if (!operation || dialog.dataset.closing === "1") return;
      operation.edited = true;
      show(input.value);
    });
    input.addEventListener("paste", event => {
      if (!event.clipboardData || !operation || dialog.dataset.closing === "1") return;
      event.preventDefault();
      const text = event.clipboardData.getData("text/plain");
      operation.edited = true;
      input.value = text.length <= MAX_BYTES ? text : "";
      show(text);
    });
    $("compose-paste-table-form").addEventListener("submit", event => {
      event.preventDefault();
      if (dialog.dataset.closing === "1" || !operation?.rows) return;
      if (!available() || !current(operation)) {
        message.textContent = "Draft changed. Reopen Paste as table.";
        insert.disabled = true;
        return;
      }
      const target = operation;
      const firstRowIsHeader = Boolean(headerToggle.checked);
      const markup = window.morrowMailSanitizer.serialize(
        createTable(target.rows, { firstRowIsHeader }).outerHTML,
        "editor-input",
      );
      const html = typeof window.morrowMailSanitizer.parkStyles === "function"
        ? window.morrowMailSanitizer.parkStyles(markup)
        : markup;
      const afterClose = close({ restoreFocus: false });
      const finishInsert = () => {
        if (dialog.open || !available() || target.owner !== owner() || target.html !== editor.innerHTML
            || !authored(editor, target.range)) {
          notify("Draft changed. Paste the table again.");
          return;
        }
        restoreRange(editor, target.range);
        if (document.execCommand("insertHTML", false, html)) restoreQuoteStyles(editor);
        else notify("Couldn't insert table.");
      };
      if (!dialog.open) finishInsert();
      else void afterClose.then(finishInsert);
    });
    $("compose-paste-table-cancel").addEventListener("click", () => { void close(); });
    dialog.addEventListener("keydown", event => {
      if (event.key === "Escape" && (event.isComposing || event.keyCode === 229)) {
        event.preventDefault();
      }
    });
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      void close();
    });
    dialog.addEventListener("close", () => {
      if (!dialog.open && operation) {
        operation = null;
        input.value = "";
        preview.replaceChildren();
        resetControls();
      }
    });
    compose.addEventListener("close", () => {
      if (compose.open) return;
      remembered = null;
      if (dialog.open) void close({ immediate: true, restoreFocus: false });
    });
  }

  function mergeInlineStyleAttr(attrs, defaults) {
    const stylePattern = /\bstyle\s*=\s*(?:"([^"]*)"|'([^']*)')/i;
    const match = stylePattern.exec(attrs);
    const existingText = match ? (match[1] ?? match[2] ?? "").trim() : "";
    const existingProps = new Set();
    const parts = [];
    if (existingText) {
      for (const rawDecl of existingText.split(";")) {
        const decl = rawDecl.trim();
        if (!decl) continue;
        const colon = decl.indexOf(":");
        if (colon > 0) {
          existingProps.add(decl.slice(0, colon).trim().toLowerCase());
        }
        parts.push(decl);
      }
    }
    const additions = [];
    for (const [prop, val] of defaults) {
      if (!existingProps.has(prop)) additions.push(`${prop}: ${val}`);
    }
    if (!additions.length) return attrs;
    const merged = ([...parts, ...additions].join("; ") + ";").replace(/"/g, "&quot;");
    if (match) {
      return attrs.slice(0, match.index)
        + `style="${merged}"`
        + attrs.slice(match.index + match[0].length);
    }
    return `${attrs} style="${merged}"`;
  }

  function hasPastedTableClass(attrs) {
    const match = /\bclass\s*=\s*(?:"([^"]*)"|'([^']*)')/i.exec(attrs);
    if (!match) return false;
    const value = match[1] ?? match[2] ?? "";
    return value.split(/\s+/).some(token => token === "compose-pasted-table" || token === "mmail-compose-pasted-table");
  }

  const OUTGOING_TABLE_DEFAULTS = [
    ["border-collapse", "collapse"],
    ["border-spacing", "0"],
  ];
  const OUTGOING_TD_DEFAULTS = [
    ["border", "1px solid #d5ddd8"],
    ["padding", "6px 10px"],
    ["text-align", "left"],
    ["vertical-align", "top"],
  ];
  const OUTGOING_TH_DEFAULTS = [
    ...OUTGOING_TD_DEFAULTS,
    ["background-color", "#f2f6f3"],
    ["color", "#17231e"],
    ["font-weight", "600"],
  ];

  function inlineOutgoingTableStyles(html) {
    if (typeof html !== "string" || !/(?:mmail-)?compose-pasted-table/i.test(html)) return html;
    const tableStack = [];
    return html.replace(/<(\/?)(table|th|td)\b([^>]*)>/gi, (full, slash, rawTag, attrs) => {
      const tag = rawTag.toLowerCase();
      const selfCloseMatch = slash ? null : /(\s*\/)\s*$/.exec(attrs);
      const attrBody = selfCloseMatch ? attrs.slice(0, selfCloseMatch.index) : attrs;
      const selfClose = selfCloseMatch ? selfCloseMatch[1] : "";
      if (tag === "table") {
        if (slash) {
          tableStack.pop();
          return full;
        }
        const isPasted = hasPastedTableClass(attrBody);
        if (!selfClose) tableStack.push(isPasted);
        if (!isPasted) return full;
        return `<${rawTag}${mergeInlineStyleAttr(attrBody, OUTGOING_TABLE_DEFAULTS)}${selfClose}>`;
      }
      if (slash || !tableStack.length || !tableStack[tableStack.length - 1]) return full;
      const defaults = tag === "th" ? OUTGOING_TH_DEFAULTS : OUTGOING_TD_DEFAULTS;
      return `<${rawTag}${mergeInlineStyleAttr(attrBody, defaults)}${selfClose}>`;
    });
  }

  window.morrowComposeTablePaste = Object.freeze({ mount, inlineOutgoingTableStyles });
})();

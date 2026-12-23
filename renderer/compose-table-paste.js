(() => {
  "use strict";

  const MAX_BYTES = 128 * 1024;
  const MAX_ROWS = 200;
  const MAX_COLUMNS = 20;
  const MAX_CELLS = 2000;
  const noTable = "Copy at least two spreadsheet columns, then paste the tab-separated text here.";
  const tooLarge = "Use up to 200 rows, 20 columns and 2,000 cells (128 KiB of text).";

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
    const width = rows[0]?.length || 0;
    if (width < 2) return { error: noTable };
    const uneven = rows.findIndex(row => row.length !== width);
    if (uneven !== -1) return { error: `Row ${uneven + 1} has ${rows[uneven].length} cells. Expected ${width}.` };
    return { rows };
  }

  function createTable(rows) {
    const table = document.createElement("table");
    table.setAttribute("border", "1");
    table.setAttribute("cellpadding", "4");
    const body = table.createTBody();
    for (const row of rows) {
      const tr = body.insertRow();
      for (const value of row) {
        const cell = tr.insertCell();
        value.split("\n").forEach((line, index) => {
          if (index) cell.append(document.createElement("br"));
          cell.append(line);
        });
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

  function mount({ compose, editor, toolbar, available, owner, authored, rememberRange, restoreRange, notify }) {
    const $ = id => document.getElementById(id);
    const trigger = $("compose-paste-table-open");
    const dialog = $("compose-paste-table");
    const input = $("compose-paste-table-text");
    const preview = $("compose-paste-table-preview");
    const message = $("compose-paste-table-status");
    const insert = $("compose-paste-table-insert");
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

    function show(text) {
      const result = parse(text);
      operation.rows = result.rows;
      insert.disabled = !result.rows;
      preview.hidden = !result.rows;
      preview.replaceChildren(...(result.rows ? [createTable(result.rows)] : []));
      message.textContent = result.error || `${result.rows.length} rows × ${result.rows[0].length} columns`;
    }

    function close(options = {}) {
      const op = operation;
      const restore = options.restoreFocus !== false && current(op);
      const range = op?.range;
      const finalize = () => {
        if (operation !== op) return;
        operation = null;
        input.value = "";
        preview.replaceChildren();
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

    trigger.addEventListener("click", async () => {
      if (!available()) return;
      if (dialog.open && dialog.dataset.closing !== "1") return;
      const range = document.activeElement === editor ? rememberRange(editor)
        : remembered?.owner === owner() ? remembered.range : rememberRange(editor);
      if (!authored(editor, range)) return notify("Place the cursor in the message body to paste a table.");
      const target = { range, owner: owner(), html: editor.innerHTML, edited: false, rows: null };
      operation = target;
      preview.hidden = true;
      insert.disabled = true;
      message.textContent = noTable;
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      if (motion?.openModal) motion.openModal(dialog);
      else if (!dialog.open) dialog.showModal();
      input.focus();
      try {
        const text = await navigator.clipboard.readText();
        if (current(target) && !target.edited && text?.includes("\t")) {
          if (text.length <= MAX_BYTES) input.value = text;
          show(text);
        }
      } catch { /* The focused field still accepts native plain-text paste. */ }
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
        message.textContent = "The draft changed. Cancel and choose Paste as table again.";
        insert.disabled = true;
        return;
      }
      const target = operation;
      const markup = window.morrowMailSanitizer.serialize(createTable(target.rows).outerHTML, "editor-input");
      const html = typeof window.morrowMailSanitizer.parkStyles === "function"
        ? window.morrowMailSanitizer.parkStyles(markup)
        : markup;
      const afterClose = close({ restoreFocus: false });
      const finishInsert = () => {
        if (dialog.open || !available() || target.owner !== owner() || target.html !== editor.innerHTML
            || !authored(editor, target.range)) {
          notify("The draft changed. Choose Paste as table again.");
          return;
        }
        restoreRange(editor, target.range);
        if (document.execCommand("insertHTML", false, html)) restoreQuoteStyles(editor);
        else notify("Could not insert the table.");
      };
      if (!dialog.open) finishInsert();
      else void afterClose.then(finishInsert);
    });
    $("compose-paste-table-cancel").addEventListener("click", () => { void close(); });
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      void close();
    });
    dialog.addEventListener("close", () => {
      if (!dialog.open && operation) {
        operation = null;
        input.value = "";
        preview.replaceChildren();
      }
    });
    compose.addEventListener("close", () => {
      if (compose.open) return;
      remembered = null;
      if (dialog.open) void close({ immediate: true, restoreFocus: false });
    });
  }

  window.morrowComposeTablePaste = Object.freeze({ mount });
})();

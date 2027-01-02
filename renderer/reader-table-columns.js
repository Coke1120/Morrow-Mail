"use strict";

window.morrowReaderTableColumns = (() => {
  const MAX_ROWS = 500;
  const MAX_COLUMNS = 24;
  const MAX_CELLS = 6000;
  const MAX_TEXT = 250000;
  const PREVIEW_ROWS = 10;
  const SVG_NS = "http://www.w3.org/2000/svg";
  const unsafeText = /[\p{Cc}\p{Cf}\u2028\u2029]/u;
  const hiddenMarkup = '[hidden], [aria-hidden="true" i], [role="presentation" i], [role="none" i]';
  const inlineText = "a,b,code,em,font,i,s,small,span,strong,sub,sup,u";

  function makeIcon(doc, familyClass, shapes, size = 13) {
    if (!doc || typeof doc.createElementNS !== "function") return null;
    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", `ico ${familyClass}`);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    for (const shape of shapes) {
      const node = doc.createElementNS(SVG_NS, shape.tag);
      if (shape.part) node.setAttribute("class", `ico-p ${shape.part}`);
      for (const [k, v] of Object.entries(shape.attrs || {})) {
        node.setAttribute(k, String(v));
      }
      if (Array.isArray(shape.children)) {
        for (const child of shape.children) {
          const childNode = doc.createElementNS(SVG_NS, child.tag);
          if (child.part) childNode.setAttribute("class", `ico-p ${child.part}`);
          for (const [ck, cv] of Object.entries(child.attrs || {})) {
            childNode.setAttribute(ck, String(cv));
          }
          node.appendChild(childNode);
        }
      }
      svg.appendChild(node);
    }
    return svg;
  }

  function setButtonIconLabel(doc, btn, svg, label) {
    if (svg && doc && typeof doc.createTextNode === "function") {
      btn.replaceChildren(svg, doc.createTextNode(label));
    } else {
      btn.textContent = label;
    }
  }

  function failedSpan(cell) {
    return ["colspan", "rowspan"].some(name =>
      cell.hasAttribute(name) && !/^0*1$/.test(cell.getAttribute(name).trim()));
  }

  function sourceCheck(wrapper, html, parkStyles, count) {
    if (!/\b(?:colspan|rowspan|hidden|role|scope|headers)\b/i.test(html)) return () => true;
    let sourceTables;
    return index => {
      if (!sourceTables) {
        // The sanitizer drops some structural attributes, including oversized
        // spans. Inspect attributes in an inert template, never source text or
        // a live mail tree. Pair tables only if sanitizing kept their inventory.
        const template = wrapper.ownerDocument.createElement("template");
        template.innerHTML = parkStyles(html);
        sourceTables = template.content.querySelectorAll("table");
      }
      if (sourceTables.length !== count) return false;
      const table = sourceTables[index];
      return !table.closest(hiddenMarkup) && !table.querySelector(hiddenMarkup) &&
        Array.from(table.querySelectorAll("th,td")).every(cell =>
          !failedSpan(cell) && !cell.hasAttribute("headers") &&
          (!cell.hasAttribute("scope") || cell.getAttribute("scope").trim().toLowerCase() === "col"));
    };
  }

  function layout(wrapper) {
    const view = wrapper.ownerDocument.defaultView;
    const cache = new WeakMap();
    const style = node => {
      if (!cache.has(node)) cache.set(node, view.getComputedStyle(node));
      return cache.get(node);
    };
    function hidden(node) {
      const css = style(node);
      return node.matches(hiddenMarkup) || css.display === "none" ||
        /^(hidden|collapse)$/.test(css.visibility) || parseFloat(css.opacity) === 0;
    }
    function text(cell, limit = MAX_TEXT) {
      let value = "";
      function read(node) {
        const css = style(node);
        if (hidden(node) || parseFloat(css.fontSize) === 0 ||
            /^(?:transparent|rgba\(.*[,/]\s*0(?:\.0+)?\s*\))$/i.test(css.color) ||
            (css.textTransform && css.textTransform !== "none")) return false;
        for (const child of node.childNodes) {
          if (child.nodeType === 3) {
            if (child.length > limit - value.length || unsafeText.test(child.data)) return false;
            // Offscreen rows are still copyable. Reject text clipped by mail
            // markup itself, when layout rectangles are available.
            if (child.data.trim() && isClipped(child, wrapper, style)) return false;
            value += child.data;
          } else if (child.nodeType === 1 &&
              (!child.matches(inlineText) || !["", "inline"].includes(style(child).display) || !read(child))) {
            return false;
          }
        }
        return true;
      }
      return read(cell) ? value : null;
    }
    return { hidden, text, style };
  }

  function isClipped(text, wrapper, style) {
    let range;
    for (let node = text.parentElement; node && node !== wrapper; node = node.parentElement) {
      const css = style(node);
      const clipX = (css.overflowX || css.overflow) === "hidden";
      const clipY = (css.overflowY || css.overflow) === "hidden";
      if ((!clipX && !clipY) || css.display === "inline") continue;
      if (!range) {
        range = text.ownerDocument.createRange();
        if (typeof range.getClientRects !== "function") return false;
        range.selectNodeContents(text);
      }
      const box = node.getBoundingClientRect();
      const left = box.left + node.clientLeft;
      const top = box.top + node.clientTop;
      if (Array.from(range.getClientRects()).some(rect =>
        (clipX && (rect.left < left - 1 || rect.right > left + node.clientWidth + 1)) ||
        (clipY && (rect.top < top - 1 || rect.bottom > top + node.clientHeight + 1)))) return true;
    }
    return false;
  }

  function headersOf(table, wrapper, { hidden, text, style }) {
    // Run pure DOM structural checks before any getComputedStyle or layout read
    // so newsletter layout tables exit without forcing synchronous reflow.
    if (table.closest(hiddenMarkup)) return null;
    const children = table.children;
    let theadCount = 0;
    for (let i = 0; i < children.length; i++) {
      const tag = children[i].localName;
      if (tag !== "caption" && tag !== "thead" && tag !== "tbody") return null;
      if (tag === "thead" && ++theadCount > 1) return null;
    }
    if (table.tHead && table.tHead.rows.length > 1) return null;
    const row = table.rows[0];
    if (!row || (table.tHead && row.parentElement !== table.tHead)) return null;
    const cells = row.cells;
    if (cells.length < 1 || cells.length > MAX_COLUMNS) return null;
    for (let i = 0; i < cells.length; i++) {
      const cell = cells[i];
      if (cell.localName !== "th" || failedSpan(cell)) return null;
    }
    if (!["table", "inline-table"].includes(style(table).display)) return null;
    for (let node = table; node; node = node.parentElement) {
      if (hidden(node)) return null;
    }
    if (hidden(row) || hidden(row.parentElement) || style(row).display !== "table-row" ||
        style(row.parentElement).display !== (table.tHead ? "table-header-group" : "table-row-group")) return null;
    const labels = Array.from(cells, cell =>
      style(cell).display === "table-cell" ? text(cell, 160)?.trim().replace(/ +/g, " ") : null);
    if (labels.some(label => !label) ||
        new Set(labels.map(label => label.normalize("NFKC").toLowerCase())).size !== labels.length) return null;
    return labels;
  }

  function readRows(table, labels, wrapper) {
    const tableRows = table.rows;
    const dataCount = tableRows.length - 1;
    if (dataCount < 1 || dataCount > MAX_ROWS || dataCount * labels.length > MAX_CELLS) return null;
    const current = layout(wrapper);
    if (JSON.stringify(headersOf(table, wrapper, current)) !== JSON.stringify(labels)) return null;
    const { hidden, text, style } = current;
    const rows = [];
    let size = 0;
    for (let i = 1; i < tableRows.length; i++) {
      const row = tableRows[i];
      if (row.cells.length !== labels.length || row.childElementCount !== labels.length ||
          Array.from(row.cells).some(cell => cell.localName !== "td" || failedSpan(cell))) return null;
      if (hidden(row.parentElement) || hidden(row)) continue;
      if (style(row.parentElement).display !== "table-row-group" || style(row).display !== "table-row") return null;
      const values = [];
      for (const cell of row.cells) {
        if (style(cell).display !== "table-cell") return null;
        const value = text(cell);
        if (value !== null && (size += value.length) > MAX_TEXT) return null;
        values.push(value === null || /^\s*[=+@"'-]/u.test(value) ? null : value);
      }
      rows.push(values);
    }
    return rows.length ? rows : null;
  }

  function mount(wrapper, html, parkStyles) {
    // Fast-path: tables without any <th> cannot pass headersOf(). Short-circuit
    // before scanning tables, running regexes over 1MB+ newsletter HTML, or
    // setting up inert <template> parkStyles(html) source checks.
    if (!wrapper || !wrapper.querySelector("table th")) return;
    const doc = wrapper.ownerDocument;
    const make = (tag, text) => {
      const node = doc.createElement(tag);
      if (text !== undefined) node.textContent = text;
      return node;
    };
    const tables = Array.from(wrapper.querySelectorAll("table"));
    if (!tables.length) return;
    const nested = new Set();
    for (const table of tables) {
      const outer = table.parentElement.closest("table");
      if (outer) { nested.add(outer); nested.add(table); }
    }
    const isCleanTable = typeof doc.defaultView?.morrowMailSanitizer?.isCleanTable === "function"
      ? doc.defaultView.morrowMailSanitizer.isCleanTable
      : (typeof window !== "undefined" && typeof window.morrowMailSanitizer?.isCleanTable === "function"
        ? window.morrowMailSanitizer.isCleanTable
        : null);
    const originalIsSimple = sourceCheck(wrapper, html, parkStyles, tables.length);
    // Hidden attributes may have been dropped by the sanitizer. Avoid
    // repeating their text in an entry before checking the original structure.
    const labelHeaders = !/\bhidden\b/i.test(html);
    const controls = make("div");
    controls.className = "meta reader-table-picker-bar";
    const initial = layout(wrapper);

    for (const [index, table] of tables.entries()) {
      if (nested.has(table) || !table.rows[1]) continue;
      const labels = headersOf(table, wrapper, initial);
      if (!labels) continue;
      const details = make("details");
      details.className = "reader-table-picker";
      details.dataset.readerTableColumns = "";
      const summary = labels.slice(0, 3).join(", ") + (labels.length > 3 ? ", …" : "");
      const summaryNode = make("summary");
      const tableIcon = makeIcon(doc, "ico-grid", [
        { tag: "rect", part: "ico-tile-1", attrs: { x: 3, y: 3, width: 7, height: 7, rx: 1 } },
        { tag: "rect", part: "ico-tile-2", attrs: { x: 14, y: 3, width: 7, height: 7, rx: 1 } },
        { tag: "rect", part: "ico-tile-3", attrs: { x: 3, y: 14, width: 7, height: 7, rx: 1 } },
        { tag: "rect", part: "ico-tile-4", attrs: { x: 14, y: 14, width: 7, height: 7, rx: 1 } },
      ], 13);
      const summaryText = make("span", `Table ${index + 1} · Choose columns` + (labelHeaders ? ` (${summary})` : ""));
      summaryText.className = "reader-table-picker-label";
      const chevronIcon = makeIcon(doc, "ico-chev-r reader-table-picker-chevron", [
        { tag: "polyline", part: "ico-head", attrs: { points: "9 18 15 12 9 6" } },
      ], 12);
      if (tableIcon && chevronIcon) summaryNode.append(tableIcon, summaryText, chevronIcon);
      else summaryNode.append(summaryText);
      details.append(summaryNode);
      const panel = make("div");
      panel.className = "reader-table-picker-panel";
      details.append(panel);
      controls.append(details);

      const selected = [];
      details.addEventListener("toggle", () => {
        panel.replaceChildren();
        if (!details.open) return;
        const rows = readRows(table, labels, wrapper);
        if (!rows || !(isCleanTable?.(table) || originalIsSimple(index))) {
          panel.append(make("p", "This table can’t be copied as columns. Select text to copy it manually."));
          return;
        }
        const fields = make("fieldset");
        fields.className = "reader-table-picker-fields";
        fields.append(make("legend", "Select columns in paste order"));
        const checks = [];
        for (const [column, name] of labels.entries()) {
          const label = make("label");
          label.className = "check";
          const check = make("input");
          check.type = "checkbox";
          check.checked = selected.includes(column);
          check.addEventListener("change", () => {
            if (check.checked) {
              if (!selected.includes(column)) selected.push(column);
            } else {
              const idx = selected.indexOf(column);
              if (idx >= 0) selected.splice(idx, 1);
            }
            update();
          });
          checks.push(check);
          label.append(check, make("span", name));
          fields.append(label);
        }
        const actions = make("div");
        actions.className = "reader-table-picker-actions";
        const copy = make("button");
        copy.type = "button";
        copy.className = "ghost reader-table-copy";
        copy.dataset.tableAction = "copy";
        setButtonIconLabel(doc, copy, makeIcon(doc, "ico-copy", [
          { tag: "rect", part: "ico-front", attrs: { x: 9, y: 9, width: 13, height: 13, rx: 2, ry: 2 } },
          { tag: "path", part: "ico-back", attrs: { d: "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" } },
        ], 13), "Copy visible data rows");
        const selectAll = make("button");
        selectAll.type = "button";
        selectAll.className = "ghost reader-table-select-all";
        selectAll.dataset.tableAction = "select-all";
        setButtonIconLabel(doc, selectAll, makeIcon(doc, "ico-check", [
          { tag: "polyline", part: "ico-tick", attrs: { points: "20 6 9 17 4 12" } },
        ], 13), "Select all");
        selectAll.addEventListener("click", () => {
          for (let column = 0; column < labels.length; column++) {
            if (!selected.includes(column)) selected.push(column);
            checks[column].checked = true;
          }
          update();
        });
        const clearSelection = make("button");
        clearSelection.type = "button";
        clearSelection.className = "ghost reader-table-clear";
        clearSelection.dataset.tableAction = "clear";
        setButtonIconLabel(doc, clearSelection, makeIcon(doc, "ico-close", [{
          tag: "g",
          part: "ico-cross",
          children: [
            { tag: "line", attrs: { x1: 18, y1: 6, x2: 6, y2: 18 } },
            { tag: "line", attrs: { x1: 6, y1: 6, x2: 18, y2: 18 } },
          ],
        }], 13), "Clear");
        clearSelection.addEventListener("click", () => {
          selected.length = 0;
          for (const check of checks) check.checked = false;
          update();
        });
        actions.append(copy, selectAll, clearSelection);

        const order = make("p");
        order.className = "reader-table-order";
        order.setAttribute("aria-live", "polite");
        const preview = make("div");
        preview.className = "reader-table-preview";
        preview.tabIndex = 0;
        preview.setAttribute("role", "region");
        preview.setAttribute("aria-label", "Table data preview");
        preview.style.overflow = "auto";
        preview.style.maxHeight = "240px";
        const note = make("p", "Paste into Text-formatted cells to keep leading zeros.");
        note.className = "reader-table-note";
        const status = make("p");
        status.className = "reader-table-status";
        status.setAttribute("role", "status");
        panel.append(fields, actions, order, preview, note, status);

        let value;
        function update() {
          status.textContent = "";
          preview.replaceChildren();
          preview.hidden = !selected.length;
          selectAll.disabled = selected.length === labels.length;
          clearSelection.disabled = selected.length === 0;
          order.textContent = selected.length
            ? "Paste order: " + selected.map((column, i) => `${i + 1}. ${labels[column]}`).join(" → ")
            : "Pick columns to preview.";
          const projected = rows.map(row => selected.map(column => row[column]));
          if (projected.some(row => row.some(cell => cell === null))) {
            value = "";
            copy.disabled = true;
            status.textContent = "Selected column cannot be copied as plain rows. Deselect it or copy manually.";
            return;
          }
          const blankRecords = selected.length === 1 && projected.some(([cell]) => !cell.trim());
          value = selected.length && !blankRecords ? projected.map(row => row.join("\t")).join("\n") : "";
          copy.disabled = !value;
          if (!selected.length) return;
          if (blankRecords) status.textContent = "Blank cell in one column may drop on paste. Add another column or copy manually.";
          const grid = make("table");
          grid.className = "reader-table-preview-grid";
          grid.append(make("caption", rows.length > PREVIEW_ROWS
            ? `Preview · first ${PREVIEW_ROWS} of ${rows.length} rows` : `Preview · ${rows.length} data rows`));
          const head = grid.createTHead().insertRow();
          for (const column of selected) {
            const cell = make("th", labels[column]);
            cell.scope = "col";
            cell.style.position = "sticky";
            cell.style.top = "0";
            head.append(cell);
          }
          const content = grid.createTBody();
          for (const values of projected.slice(0, PREVIEW_ROWS)) {
            const row = content.insertRow();
            for (const text of values) {
              const cell = row.insertCell();
              cell.style.whiteSpace = "pre-wrap";
              cell.textContent = text;
            }
          }
          preview.append(grid);
        }

        copy.addEventListener("click", async () => {
          if (!value || !details.open || !copy.isConnected || !table.isConnected) return;
          if (JSON.stringify(readRows(table, labels, wrapper)) !== JSON.stringify(rows)) {
            copy.disabled = true;
            status.textContent = "The table changed. Reopen preview before copying.";
            return;
          }
          const text = value;
          const count = rows.length;
          try {
            await doc.defaultView.navigator.clipboard.writeText(text);
            if (value === text) status.textContent = `Copied ${count} data rows without headers.`;
          } catch {
            if (value === text) status.textContent = "Clipboard unavailable. Select text to copy it manually.";
          }
        });
        update();
      });
    }
    if (controls.childElementCount) wrapper.before(controls);
  }

  return { mount };
})();

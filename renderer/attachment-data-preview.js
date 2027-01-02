(function () {
  const SVG_NS = "http://www.w3.org/2000/svg";
  const panel = () => document.getElementById("attachment-preview-data");
  let renderToken = 0;

  function setAttr(el, name, value) {
    if (el && typeof el.setAttribute === "function") {
      el.setAttribute(name, value);
    }
  }

  function removeAttr(el, name) {
    if (el && typeof el.removeAttribute === "function") {
      el.removeAttribute(name);
    }
  }

  function createIcon(className, parts) {
    if (typeof document.createElementNS !== "function") return null;
    const svg = document.createElementNS(SVG_NS, "svg");
    setAttr(svg, "class", `ico ${className}`);
    setAttr(svg, "viewBox", "0 0 24 24");
    setAttr(svg, "width", "15");
    setAttr(svg, "height", "15");
    setAttr(svg, "fill", "none");
    setAttr(svg, "stroke", "currentColor");
    setAttr(svg, "stroke-width", "2");
    setAttr(svg, "stroke-linecap", "round");
    setAttr(svg, "stroke-linejoin", "round");
    setAttr(svg, "aria-hidden", "true");
    for (const [tag, attrs] of parts) {
      const node = document.createElementNS(SVG_NS, tag);
      for (const [key, val] of Object.entries(attrs)) {
        setAttr(node, key, String(val));
      }
      svg.append(node);
    }
    return svg;
  }

  function tableMetaIcon() {
    return createIcon("ico-grid", [
      ["rect", { class: "ico-p ico-tile-1", x: 3, y: 3, width: 7, height: 7, rx: 1 }],
      ["rect", { class: "ico-p ico-tile-2", x: 14, y: 3, width: 7, height: 7, rx: 1 }],
      ["rect", { class: "ico-p ico-tile-3", x: 3, y: 14, width: 7, height: 7, rx: 1 }],
      ["rect", { class: "ico-p ico-tile-4", x: 14, y: 14, width: 7, height: 7, rx: 1 }],
    ]);
  }

  function calendarIcon() {
    return createIcon("ico-calendar", [
      ["rect", { class: "ico-p ico-body", x: 3, y: 4, width: 18, height: 18, rx: 2, ry: 2 }],
      ["line", { class: "ico-p ico-body", x1: 16, y1: 2, x2: 16, y2: 6 }],
      ["line", { class: "ico-p ico-body", x1: 8, y1: 2, x2: 8, y2: 6 }],
      ["line", { class: "ico-p ico-body", x1: 3, y1: 10, x2: 21, y2: 10 }],
    ]);
  }

  function showLoading(labelText) {
    const container = panel();
    if (!container) return;
    const loader = document.createElement("div");
    loader.className = "data-preview-loader";
    setAttr(loader, "role", "status");
    setAttr(loader, "aria-live", "polite");
    setAttr(loader, "data-data-preview-loader", "1");

    const spinner = document.createElement("div");
    spinner.className = "data-preview-spinner";
    setAttr(spinner, "aria-hidden", "true");

    const label = document.createElement("p");
    label.className = "data-preview-loader-label";
    label.textContent = typeof labelText === "string" && labelText.trim()
      ? labelText.trim()
      : "Loading preview…";

    loader.append(spinner, label);
    container.className = "is-loading";
    setAttr(container, "aria-busy", "true");
    container.replaceChildren(loader);
    container.hidden = false;
    const hostStage = container.parentElement;
    if (hostStage && hostStage.id === "attachment-preview-stage") {
      hostStage.scrollLeft = 0;
      hostStage.scrollTop = 0;
    }
  }

  function setLoading(on, labelText) {
    if (on) {
      showLoading(labelText);
      return;
    }
    const container = panel();
    if (!container) return;
    removeAttr(container, "aria-busy");
    if (container.className === "is-loading") {
      container.replaceChildren();
      container.className = "";
      container.hidden = true;
    }
  }

  function clear() {
    renderToken += 1;
    const container = panel();
    if (!container) return;
    removeAttr(container, "aria-busy");
    container.replaceChildren();
    container.className = "";
    container.hidden = true;
  }

  function resolvedLocalTimeZone(options) {
    if (options && typeof options.timeZone === "string" && options.timeZone.trim()) {
      return options.timeZone.trim();
    }
    try {
      return Intl.DateTimeFormat().resolvedOptions().timeZone || "";
    } catch {
      return "";
    }
  }

  function parseDateParts(iso) {
    const m = /^(\d{4})-(\d{2})-(\d{2})(?:T(\d{2}):(\d{2}):(\d{2})(Z)?)?$/.exec(String(iso || ""));
    if (!m) return null;
    return {
      year: Number(m[1]),
      month: Number(m[2]),
      day: Number(m[3]),
      hour: m[4] ? Number(m[4]) : 0,
      minute: m[5] ? Number(m[5]) : 0,
      second: m[6] ? Number(m[6]) : 0,
      hasTime: Boolean(m[4]),
      utc: Boolean(m[7]),
    };
  }

  function utcMsFromParts(year, month, day, hour = 0, minute = 0, second = 0) {
    const date = new Date(0);
    date.setUTCFullYear(year, month - 1, day);
    date.setUTCHours(hour, minute, second, 0);
    return date.getTime();
  }

  function zoneOffsetMs(utcMs, timeZone) {
    const formatter = new Intl.DateTimeFormat("en-US", {
      timeZone,
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
      hourCycle: "h23",
    });
    const parts = Object.create(null);
    for (const part of formatter.formatToParts(new Date(utcMs))) {
      if (part.type !== "literal") parts[part.type] = Number(part.value);
    }
    const hour = parts.hour === 24 ? 0 : parts.hour;
    const asUtc = utcMsFromParts(parts.year, parts.month, parts.day, hour, parts.minute, parts.second);
    return asUtc - utcMs;
  }

  function resolveIcsInstant(dt) {
    if (!dt || !dt.iso || dt.dateOnly) return null;
    const parts = parseDateParts(dt.iso);
    if (!parts || !parts.hasTime) return null;
    const wallUtc = utcMsFromParts(parts.year, parts.month, parts.day, parts.hour, parts.minute, parts.second);
    if (dt.utc || parts.utc) return new Date(wallUtc);
    const tzid = typeof dt.tzid === "string" ? dt.tzid.trim() : "";
    if (!tzid) return null;
    try {
      const guess1 = wallUtc - zoneOffsetMs(wallUtc, tzid);
      const guess2 = wallUtc - zoneOffsetMs(guess1, tzid);
      return new Date(guess2);
    } catch {
      return null;
    }
  }

  function formatDateOnly(iso, locale) {
    const parts = parseDateParts(iso);
    if (!parts) return String(iso || "");
    try {
      const date = new Date(utcMsFromParts(parts.year, parts.month, parts.day));
      return new Intl.DateTimeFormat(locale || undefined, {
        timeZone: "UTC",
        dateStyle: "medium",
      }).format(date);
    } catch {
      return String(iso || "");
    }
  }

  function formatInstant(date, timeZone, locale) {
    try {
      const opts = { dateStyle: "medium", timeStyle: "short" };
      if (timeZone) opts.timeZone = timeZone;
      return new Intl.DateTimeFormat(locale || undefined, opts).format(date);
    } catch {
      return date.toISOString();
    }
  }

  function formatWallClock(dt) {
    if (!dt || !dt.iso) return dt?.raw || "";
    return dt.iso.replace("T", " ").replace(/Z$/, " UTC");
  }

  function timezoneLabel(dt) {
    if (!dt) return "";
    if (dt.utc || /Z$/.test(String(dt.iso || ""))) return "UTC";
    return typeof dt.tzid === "string" ? dt.tzid.trim() : "";
  }

  function describeTiming(event, options) {
    const start = event?.start || null;
    const end = event?.end || null;
    const localTz = resolvedLocalTimeZone(options);
    const locale = options?.locale;

    if (!start) {
      return { primary: "Time not specified", original: "" };
    }

    if (event.allDay || start.dateOnly) {
      const startText = formatDateOnly(start.iso, locale);
      let primary = `All day · ${startText}`;
      if (end && end.iso) {
        const startParts = parseDateParts(start.iso);
        const endParts = parseDateParts(end.iso);
        if (end.dateOnly && startParts && endParts) {
          const startMs = utcMsFromParts(startParts.year, startParts.month, startParts.day);
          const endMs = utcMsFromParts(endParts.year, endParts.month, endParts.day);
          if (endMs > startMs) {
            const inclusiveEndMs = endMs - 86_400_000;
            if (inclusiveEndMs > startMs) {
              const inclusiveIso = new Date(inclusiveEndMs).toISOString().slice(0, 10);
              primary = `All day · ${startText} – ${formatDateOnly(inclusiveIso, locale)}`;
            }
          } else if (endMs < startMs) {
            primary = `All day · ${startText} – ${formatDateOnly(end.iso, locale)}`;
          }
        } else if (end.iso !== start.iso) {
          primary = `All day · ${startText} – ${formatDateOnly(end.iso, locale)}`;
        }
      }
      return { primary, original: "All-day date (no timezone)" };
    }

    const startInstant = resolveIcsInstant(start);
    const endInstant = end ? resolveIcsInstant(end) : null;
    const startTz = timezoneLabel(start);
    const endTz = timezoneLabel(end);
    const origRange = end ? `${formatWallClock(start)} – ${formatWallClock(end)}` : formatWallClock(start);
    const localSuffix = localTz ? ` (${localTz})` : "";

    if (startInstant && (!end || endInstant)) {
      let primary = formatInstant(startInstant, localTz, locale);
      if (endInstant) {
        primary += ` – ${formatInstant(endInstant, localTz, locale)}`;
      }
      let original;
      if (!end || endTz === startTz || !endTz) {
        original = startTz
          ? `Original timezone: ${startTz} · ${origRange}`
          : `Original: ${origRange}`;
      } else {
        original = `Original timezones: ${startTz || "Floating"} → ${endTz || "Floating"} · ${origRange}`;
      }
      return { primary: `${primary}${localSuffix}`, original };
    }

    if (end && Boolean(startInstant) !== Boolean(endInstant)) {
      const startText = startInstant
        ? `${formatInstant(startInstant, localTz, locale)}${localSuffix}`
        : `${formatWallClock(start)} (${startTz || "floating"})`;
      const endText = endInstant
        ? `${formatInstant(endInstant, localTz, locale)}${localSuffix}`
        : `${formatWallClock(end)} (${endTz || "floating"})`;
      const original = startTz && endTz && startTz === endTz
        ? `Original timezone: ${startTz} · ${origRange}`
        : `Original timezones: ${startTz || "Floating"} → ${endTz || "Floating"} · ${origRange}`;
      return { primary: `${startText} – ${endText}`, original };
    }

    let original;
    if (end && startTz !== endTz && (startTz || endTz)) {
      original = `Original timezones: ${startTz || "Floating"} → ${endTz || "Floating"} (not converted locally)`;
    } else if (startTz) {
      original = `Original timezone: ${startTz} (not converted locally)`;
    } else {
      original = "Floating local time (no timezone specified)";
    }
    return { primary: origRange, original };
  }

  function statusLabelAndClass(rawStatus) {
    const normalized = String(rawStatus || "").trim().toUpperCase();
    if (normalized === "CANCELLED") return { label: "Cancelled", cls: "is-cancelled" };
    if (normalized === "TENTATIVE") return { label: "Tentative", cls: "is-tentative" };
    if (normalized === "CONFIRMED") return { label: "Confirmed", cls: "is-confirmed" };
    return null;
  }

  function appendMetaRow(dl, label, value, extraClass) {
    if (!value) return;
    const dt = document.createElement("dt");
    dt.textContent = label;
    const dd = document.createElement("dd");
    if (extraClass) dd.className = extraClass;
    dd.textContent = value;
    dl.append(dt, dd);
  }

  function renderIcs(container, data, status, options) {
    const wrapper = document.createElement("div");
    wrapper.className = "ics-preview";

    const events = Array.isArray(data.events) ? data.events : [];
    const total = typeof data.total === "number" ? data.total : events.length;

    if (data.calendarName || data.method) {
      const heading = document.createElement("div");
      heading.className = "ics-preview-header";
      const parts = [];
      if (data.calendarName) parts.push(data.calendarName);
      if (data.method) parts.push(`Method: ${data.method}`);
      heading.textContent = parts.join(" · ");
      wrapper.append(heading);
    }

    if (!events.length) {
      const empty = document.createElement("p");
      empty.className = "ics-empty";
      empty.textContent = "No calendar events found in this file.";
      wrapper.append(empty);
    } else {
      const canPrepare = typeof options?.onPrepareCalendarEvent === "function";
      events.forEach((event, index) => {
        const card = document.createElement("article");
        card.className = "ics-event-card";

        const header = document.createElement("div");
        header.className = "ics-event-header";

        const title = document.createElement("h3");
        title.className = "ics-event-title";
        title.textContent = event?.summary || "Untitled event";
        header.append(title);

        const badgeInfo = statusLabelAndClass(event?.status);
        if (badgeInfo) {
          const badge = document.createElement("span");
          badge.className = `ics-status-badge ${badgeInfo.cls}`;
          badge.textContent = badgeInfo.label;
          header.append(badge);
        }
        card.append(header);

        const dl = document.createElement("dl");
        dl.className = "ics-event-meta";

        const timing = describeTiming(event, options);
        const whenDt = document.createElement("dt");
        whenDt.textContent = "When";
        const whenDd = document.createElement("dd");
        const whenMain = document.createElement("div");
        whenMain.className = "ics-event-time";
        whenMain.textContent = timing.primary;
        whenDd.append(whenMain);
        if (timing.original) {
          const whenTz = document.createElement("div");
          whenTz.className = "ics-event-tz";
          whenTz.textContent = timing.original;
          whenDd.append(whenTz);
        }
        dl.append(whenDt, whenDd);

        appendMetaRow(dl, "Location", event?.location || "");

        const organizerText = event?.organizer && event?.organizerEmail && event.organizer !== event.organizerEmail
          ? `${event.organizer} <${event.organizerEmail}>`
          : (event?.organizer || event?.organizerEmail || "");
        appendMetaRow(dl, "Organizer", organizerText);

        // URLs remain plain non-interactive text in the read-only preview.
        appendMetaRow(dl, "Link", event?.url || "", "ics-plain-url");

        card.append(dl);

        if (event?.description) {
          const notesWrap = document.createElement("div");
          notesWrap.className = "ics-event-notes-wrap";
          const notesLabel = document.createElement("div");
          notesLabel.className = "ics-event-notes-label";
          notesLabel.textContent = "Notes";
          const notes = document.createElement("div");
          notes.className = "ics-event-notes";
          notes.textContent = event.description;
          notesWrap.append(notesLabel, notes);
          card.append(notesWrap);
        }

        if (canPrepare) {
          const actions = document.createElement("div");
          actions.className = "ics-event-actions";
          const button = document.createElement("button");
          button.type = "button";
          button.className = "ghost ics-prepare-btn";
          const icon = calendarIcon();
          if (icon) {
            const label = document.createElement("span");
            label.textContent = "Prepare calendar event…";
            button.append(icon, label);
          } else {
            button.textContent = "Prepare calendar event…";
          }
          button.addEventListener("click", () => {
            options.onPrepareCalendarEvent(event, index, data);
          });
          actions.append(button);
          card.append(actions);
        }

        wrapper.append(card);
      });
    }

    removeAttr(container, "aria-busy");
    container.className = "";
    container.replaceChildren(wrapper);
    container.hidden = false;

    if (!status) return;
    status.hidden = false;
    const noun = total === 1 ? "event" : "events";
    status.textContent = `Showing ${events.length} of ${total} ${noun} · 50-event preview limit. Read-only preview.`;
    if (data.shortened) {
      status.textContent += " Extra events or long fields were shortened for preview.";
    }
  }

  function render(data, status, options) {
    const container = panel();
    if (!container) return;
    if (data && typeof data.then === "function") {
      const token = ++renderToken;
      showLoading(options?.loadingLabel || "Loading preview…");
      return Promise.resolve(data).then(
        (resolved) => {
          if (token !== renderToken) return;
          render(resolved, status, options);
        },
        (error) => {
          if (token !== renderToken) return;
          clear();
          if (status) {
            status.hidden = false;
            status.textContent = error && typeof error.message === "string" && error.message
              ? error.message
              : "Preview could not be loaded.";
          }
        },
      );
    }
    renderToken += 1;
    removeAttr(container, "aria-busy");
    if (!data || typeof data !== "object") {
      clear();
      return;
    }
    if (data && data.type === "ics") {
      renderIcs(container, data, status, options);
      return;
    }

    const zip = data.type === "zip";
    const values = zip
      ? (Array.isArray(data.entries) ? data.entries.map(entry => [entry.name, String(entry.bytes)]) : [])
      : (Array.isArray(data.rows) ? data.rows : []);
    const columnCount = zip ? 2 : Math.max(0, Number(data.columns) || 0);
    const useFragment = typeof document.createDocumentFragment === "function";

    const tabular = document.createElement("table");
    const caption = document.createElement("caption");
    caption.textContent = zip ? "ZIP directory"
      : data.type === "tsv" ? "TSV · Delimiter: tab"
      : data.type === "json" ? "JSON"
      : data.type === "xlsx" ? "Spreadsheet"
      : "CSV · Delimiter: comma";
    tabular.append(caption);

    const thead = document.createElement("thead");
    const tbody = document.createElement("tbody");
    tabular.append(thead, tbody);

    function populateTable(useFirstRowHeader, isUpdate) {
      const hasHeaderRow = !zip && useFirstRowHeader && values.length > 0;
      const headerSource = hasHeaderRow && Array.isArray(values[0]) ? values[0] : [];
      const headings = zip
        ? ["Entry path", "Uncompressed bytes"]
        : Array.from({ length: columnCount }, (_, index) => (
          hasHeaderRow ? String(headerSource[index] ?? "") : String(index + 1)
        ));
      const bodyRows = hasHeaderRow ? values.slice(1) : values;

      tabular.className = zip
        ? "zip-preview-table"
        : (hasHeaderRow ? "tabular-preview-table has-first-row-headers" : "tabular-preview-table");

      const headerRow = document.createElement("tr");
      const headerTarget = useFragment ? document.createDocumentFragment() : headerRow;
      for (let index = 0; index < headings.length; index += 1) {
        const label = headings[index];
        const column = document.createElement("th");
        column.scope = "col";
        column.textContent = label;
        if (hasHeaderRow && !label) {
          setAttr(column, "aria-label", `Column ${index + 1}`);
        }
        headerTarget.append(column);
      }
      if (useFragment) headerRow.append(headerTarget);
      if (isUpdate) thead.replaceChildren(headerRow);
      else thead.append(headerRow);

      if (isUpdate && !useFragment) tbody.replaceChildren();
      const bodyTarget = useFragment ? document.createDocumentFragment() : tbody;
      for (const fields of bodyRows) {
        const row = document.createElement("tr");
        for (let column = 0; column < headings.length; column += 1) {
          const cell = document.createElement("td");
          cell.textContent = fields[column] ?? "";
          row.append(cell);
        }
        bodyTarget.append(row);
      }
      if (useFragment) {
        if (isUpdate) tbody.replaceChildren(bodyTarget);
        else tbody.append(bodyTarget);
      }
    }

    function updateStatus(useFirstRowHeader) {
      if (!status) return;
      status.hidden = false;
      if (zip) {
        status.textContent = `${values.length} entries · 250-entry preview limit.`;
        return;
      }
      const headerNote = useFirstRowHeader && values.length > 0
        ? " First row shown as headers (read-only)."
        : "";
      status.textContent = `Showing ${values.length} of ${data.total} rows · 100-row preview limit.${headerNote}`;
      if (data.shortened) {
        status.textContent += " Truncated at 32 columns or 4,096 chars per cell.";
      }
    }

    let toolbar = null;
    if (!zip && values.length > 0) {
      toolbar = document.createElement("div");
      toolbar.className = "tabular-preview-toolbar";

      const toggleLabel = document.createElement("label");
      toggleLabel.className = "tabular-header-toggle";

      const checkbox = document.createElement("input");
      checkbox.type = "checkbox";
      checkbox.className = "tabular-header-toggle-input";
      checkbox.checked = false;
      setAttr(checkbox, "data-tabular-header-toggle", "1");

      const toggleText = document.createElement("span");
      toggleText.textContent = "First row as headers";
      toggleLabel.append(checkbox, toggleText);

      const meta = document.createElement("span");
      meta.className = "tabular-preview-meta";
      const metaIcon = tableMetaIcon();
      const metaText = document.createElement("span");
      metaText.className = "tabular-preview-meta-text";
      if (metaIcon) meta.append(metaIcon, metaText);
      else meta.append(metaText);

      function updateMeta(useFirstRowHeader) {
        const shownRows = useFirstRowHeader ? Math.max(0, values.length - 1) : values.length;
        const rowNoun = shownRows === 1 ? "row" : "rows";
        const colNoun = columnCount === 1 ? "column" : "columns";
        metaText.textContent = useFirstRowHeader
          ? `${shownRows} data ${rowNoun} × ${columnCount} ${colNoun} · Read-only`
          : `${values.length} ${values.length === 1 ? "row" : "rows"} × ${columnCount} ${colNoun} · Read-only`;
      }

      updateMeta(false);
      toolbar.append(toggleLabel, meta);

      if (typeof checkbox.addEventListener === "function") {
        checkbox.addEventListener("change", () => {
          const useHeaders = Boolean(checkbox.checked);
          populateTable(useHeaders, true);
          updateMeta(useHeaders);
          updateStatus(useHeaders);
        });
      }
    }

    populateTable(false, false);

    container.className = zip ? "is-zip-preview" : "is-tabular-preview";
    if (useFragment) {
      const fragment = document.createDocumentFragment();
      fragment.append(tabular);
      if (toolbar) fragment.append(toolbar);
      container.replaceChildren(fragment);
    } else if (toolbar) {
      container.replaceChildren(tabular, toolbar);
    } else {
      container.replaceChildren(tabular);
    }
    container.hidden = false;
    updateStatus(false);
  }

  window.morrowAttachmentDataPreview = { clear, render, showLoading, setLoading };
})();

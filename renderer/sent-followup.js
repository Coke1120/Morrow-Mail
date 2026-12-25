/* Bundled first-party controls for local follow-ups. */
(function () {
  function make(tag, text, className) {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (className) node.className = className;
    return node;
  }

  function button(text, run, className = "ghost") {
    const node = make("button", text, className);
    node.type = "button";
    node.addEventListener("click", run);
    return node;
  }

  function localDateTime(ms) {
    const date = new Date(ms);
    const local = new Date(ms - date.getTimezoneOffset() * 60_000);
    return local.toISOString().slice(0, 16);
  }

  function closeCompactPopovers() {
    if (typeof window !== "undefined" && window.morrowCompactMail?.closePanels) {
      window.morrowCompactMail.closePanels();
      return;
    }
    if (typeof HTMLElement === "undefined" || !HTMLElement.prototype.hidePopover) return;
    for (const node of document.querySelectorAll(".compact-menu:popover-open")) {
      node.hidePopover();
    }
  }

  function mountSettings(request, refresh) {
    const anchor = document.getElementById("mail-notifications");
    const panel = document.getElementById("settings-mail-panel");
    if (!anchor || !panel || document.getElementById("mail-followup-settings")) return;
    const settingsDialog = panel.closest("dialog");
    const group = make("div", "", "settings-group");
    group.id = "mail-followup-settings";
    const details = make("details", "", "settings-disclosure");
    details.id = "pref-followup-details";
    details.append(make("summary", "Timing, filtering and optional AI check"));
    const reserved = make("div");
    reserved.id = "mail-followup-notification-slot";
    reserved.dataset.reservedFor = "proactive-notifications";
    reserved.hidden = true;
    const status = make("p", "", "hint");
    status.id = "mail-followup-settings-status";
    status.setAttribute("role", "status");
    group.append(make("h4", "Follow-up detection"));
    const controls = new Map();
    let saved, busy = false;
    const notificationSettings = () => saved?.proactiveNotifications && {
      dueRemindersEnabled: true,
      unownedThreadsEnabled: true,
      dailyCap: 2,
      quietHoursEnabled: false,
      quietHoursStart: "22:00",
      quietHoursEnd: "08:00",
      ...saved.proactiveNotifications,
    };
    function field(parent, key, id, title, hint, choices, inputType = "checkbox") {
      const row = make("div");
      const isCheck = !choices && inputType === "checkbox";
      const label = make("label", isCheck ? "" : title, isCheck ? "check" : "");
      label.htmlFor = id;
      const control = make(choices ? "select" : "input");
      control.id = id;
      control.disabled = true;
      if (choices) {
        for (const [value, text] of choices) control.append(new Option(text, value));
      } else {
        control.type = inputType;
      }
      if (!isCheck) {
        row.append(label, control);
      } else {
        label.append(control, document.createTextNode(" " + title));
        row.append(label);
      }
      const help = make("p", hint, "hint");
      help.id = id + "-help";
      control.setAttribute("aria-describedby", help.id);
      row.append(help);
      parent.append(row);
      const notification = parent === reserved;
      controls.set(key, { control, notification });
      control.addEventListener("change", async () => {
        if (busy || !saved) return;
        const value = choices ? Number(control.value) : isCheck ? control.checked : control.value;
        if (notification) {
          const next = { ...notificationSettings(), [key]: value };
          if ((inputType === "time" && !value) ||
              (next.quietHoursEnabled && next.quietHoursStart === next.quietHoursEnd)) {
            status.textContent = "Choose different start and end times for Quiet Hours.";
            paint();
            return;
          }
        }
        const patch = { [key]: value };
        busy = true;
        paint();
        status.textContent = "Saving follow-up settings…";
        try {
          saved = await request("saveSettings", { settings: notification ? { proactiveNotifications: patch } : patch });
          status.textContent = "Follow-up settings saved.";
          refresh();
        } catch (error) {
          status.textContent = error?.message || "Could not save follow-up settings.";
        } finally {
          busy = false;
          paint();
        }
      });
    }
    field(group, "proactiveEnabled", "pref-followup-proactive", "Detect unanswered conversations in Follow-ups",
      "Review downloaded conversations in your connected mailboxes.");
    field(details, "awaitingReplyHours", "pref-followup-awaiting-hours", "Awaiting your reply after",
      "How long a direct request can wait before it appears.", [12, 24, 48, 72].map(n => [n, n + " hours"]));
    field(details, "waitingOnOthersDays", "pref-followup-waiting-days", "Waiting on others after",
      "How long an unanswered sent conversation can wait before it appears.", [3, 5, 7, 14].map(n => [n, n + " days"]));
    field(details, "hideHandledAndCc", "pref-followup-hide-handled", "Hide threads where a colleague replied or you were only Cc’d",
      "Cc-only copies and local forwards move into the low-priority drawer when enabled. Replies from other participants stay in the drawer.");
    field(details, "semanticCheckEnabled", "pref-followup-semantic", "Review top candidates with configured AI (optional)",
      "When off, only local rules run and no mail text is sent to AI. The check requires permission to run background AI for the saved destination.");
    group.append(details, reserved, status);
    anchor.after(group);

    function mountNotificationFields() {
      reserved.append(make("h4", "Proactive notifications"));
      field(reserved, "dueRemindersEnabled", "pref-proactive-notif-due",
        "Notify when snoozed mail wakes or a manual follow-up is due",
        "Includes Sent reminders and private incoming follow-ups.");
      field(reserved, "unownedThreadsEnabled", "pref-proactive-notif-unowned",
        "Notify for overdue direct-To conversations with no one else handling",
        "Requires unanswered conversation detection above.");
      field(reserved, "dailyCap", "pref-proactive-notif-cap", "Daily proactive notification limit",
        "Use Off to pause all proactive notifications.", [[0, "Off"], [1, "1 per day"], [2, "2 per day (default)"],
          ...[3, 4, 5].map(count => [count, `${count} per day`])]);
      field(reserved, "quietHoursEnabled", "pref-proactive-quiet-enabled", "Pause proactive notifications during Quiet Hours",
        "Reminders still due afterward merge into one notification using the Notification preview setting above.");
      field(reserved, "quietHoursStart", "pref-proactive-quiet-start", "Quiet Hours start",
        "Local time on this device.", undefined, "time");
      field(reserved, "quietHoursEnd", "pref-proactive-quiet-end", "Quiet Hours end",
        "Local time on this device.", undefined, "time");
      reserved.hidden = false;
    }

    function paint() {
      const notices = notificationSettings();
      if (reserved.hidden && notices) mountNotificationFields();
      for (const [key, { control, notification }] of controls) {
        const prefs = notification ? notices : saved;
        if (prefs) {
          if (control.type === "checkbox") control.checked = prefs[key] === true;
          else control.value = prefs[key];
        }
        control.disabled = busy || !prefs || (control.type === "time" && !notices.quietHoursEnabled);
      }
    }
    async function hydrate() {
      if (busy || panel.hidden || (settingsDialog && !settingsDialog.open)) return;
      busy = true;
      paint();
      try {
        saved = await request("getSettings");
        status.textContent = "";
      } catch (error) {
        status.textContent = error?.message || "Could not load follow-up settings.";
      } finally {
        busy = false;
        paint();
      }
    }
    const observer = new MutationObserver(hydrate);
    observer.observe(panel, { attributes: true, attributeFilter: ["hidden"] });
    if (settingsDialog) observer.observe(settingsDialog, { attributes: true, attributeFilter: ["open"] });
    hydrate();
  }

  function create({ call, paintOriginal }) {
    const request = (action, fields) => call("mail:sentFollowups", { action, ...fields });
    const dialog = make("dialog");
    const panel = make("div", "", "dialog-body");
    const heading = make("h2");
    heading.id = "sent-followups-heading";
    dialog.id = "sent-followups-dialog";
    dialog.setAttribute("aria-labelledby", heading.id);
    const status = make("p", "", "hint");
    status.setAttribute("role", "status");
    const content = make("div");
    panel.append(heading, content, status);
    dialog.appendChild(panel);
    document.body.appendChild(dialog);
    const FOCUS_COOLDOWN_MS = 15_000;
    const SYNC_DEBOUNCE_MS = 250;
    let timer, debounceTimer, revision = 0, page = "", listSignature;
    let rows = [], personal = [], history = [], accounts = [], selectedAccount = "";
    let awaitingReply = [], waitingOnOthers = [], handledByOthers = [], settings, semanticStatus;
    let running, rerun = false, rerunSemantic = false, shortcut;
    let lastRefreshAt = 0;
    const expanded = new Set();

    let subpage = "";
    let originalReturnFocusId = "";
    function show(title, next) {
      const wasOpen = dialog.open && dialog.dataset.closing !== "1";
      const switched = wasOpen && subpage !== next;
      subpage = next;
      ++revision;
      page = next;
      heading.textContent = title;
      status.textContent = "";
      content.replaceChildren();
      closeCompactPopovers();
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      if (!dialog.open || dialog.dataset.closing === "1") {
        if (motion?.openModal) motion.openModal(dialog);
        else if (!dialog.open) dialog.showModal();
      }
      return switched;
    }
    function close() {
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      if (motion?.closeModal) return motion.closeModal(dialog);
      if (dialog.open) dialog.close();
      return Promise.resolve();
    }
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      if (page === "original") {
        const returnFocusId = originalReturnFocusId;
        originalReturnFocusId = "";
        showList(returnFocusId);
        return;
      }
      void close();
    });
    dialog.addEventListener("close", () => { if (!dialog.open) { ++revision; page = ""; subpage = ""; originalReturnFocusId = ""; } });
    function fail(error) { status.textContent = error?.message || "The reminder could not be checked."; }
    function target(row) {
      return { accountId: row.accountId, messageId: row.messageId, expectedDueAt: row.dueAt };
    }

    function personalTarget(row) {
      return { accountId: row.accountId, emailId: row.emailId, expectedDueAt: row.dueAt, expectedLabel: row.label };
    }

    function edit(row, privateDate = false) {
      const title = privateDate ? "Private follow-up" : row.dueAt == null ? "Remind me if there’s no reply" : "Change reminder";
      const switched = show(title, "edit");
      const form = make("form");
      const label = make("label", "Date and time on this device");
      const date = make("input");
      date.type = "datetime-local";
      date.required = true;
      date.value = localDateTime(row.dueAt > Date.now() ? row.dueAt : Date.now() + 86_400_000);
      label.appendChild(date);
      const save = make("button", privateDate ? "Save follow-up" : "Save reminder", "primary");
      save.type = "submit";
      const controls = make("div", "", "row");
      controls.append(button("Cancel", close), save);
      form.append(label);
      const caption = make("input");
      if (privateDate) {
        caption.maxLength = 120;
        caption.value = row.label || "";
        const captionLabel = make("label", "Short label (optional)");
        captionLabel.appendChild(caption);
        form.append(captionLabel);
      }
      form.append(controls);
      content.append(make("p", row.subject));
      if (row.recipient) content.append(make("p", row.recipient, "hint"));
      content.append(form);
      if (switched && typeof window !== "undefined") window.morrowMotion?.swapContent?.(content);
      const editing = revision;
      form.addEventListener("submit", async event => {
        event.preventDefault();
        const dueAt = new Date(date.value).getTime();
        if (!Number.isFinite(dueAt) || localDateTime(dueAt) !== date.value || dueAt <= Date.now()) {
          fail(new Error("Choose a valid future date and time."));
          return;
        }
        save.disabled = true;
        try {
          if (privateDate) await request("savePersonal", { ...personalTarget(row), dueAt, label: caption.value });
          else await request("save", { ...target(row), emailId: row.emailId, dueAt,
            ...(row.threadReminder ? { threadReminder: true } : {}) });
          if (editing === revision) close();
          runRefresh(false);
        } catch (error) {
          if (editing === revision) { fail(error); save.disabled = false; }
        }
      });
      date.focus();
    }

    async function openOriginal(action, fields) {
      const viewing = revision;
      const openerId = content.contains(document.activeElement) ? document.activeElement.id : "";
      try {
        let data = await request(action, fields);
        if (viewing !== revision) return;
        if (!data?.email && data?.accountId && data?.emailId) {
          data = await call("mail:openEmail", { accountId: data.accountId, emailId: data.emailId, cacheOnly: true });
          if (viewing !== revision) return;
        }
        const email = data?.email;
        if (!email) throw new Error("The original message could not be loaded.");
        show(email.subject || "(No subject)", "original");
        originalReturnFocusId = openerId;
        content.append(make("p", `From ${email.from || ""}`, "meta"), make("p", `To ${(email.to || []).join(", ")}`, "meta"));
        paintOriginal(content, email);
        const back = button("Back to follow-ups", () => {
          const returnFocusId = originalReturnFocusId;
          originalReturnFocusId = "";
          showList(returnFocusId);
        });
        back.id = "sent-followups-back";
        content.append(back, button("Close", close));
        if (typeof window !== "undefined") window.morrowMotion?.swapContent?.(content);
        back.focus();
      } catch (error) { if (viewing === revision) fail(error); }
    }

    function listSection(title, items, render, compact = true, container = make("section")) {
      if (container.tagName !== "DETAILS") container.append(make("h3", title));
      if (!items.length) {
        container.append(make("p", "No items.", "hint"));
        return container;
      }
      const list = make("ul");
      list.id = "followups-items-" + title.toLowerCase().replace(/[^a-z]+/g, "-");
      list.setAttribute("aria-label", title);
      items.slice(0, compact ? 5 : items.length).forEach(row => list.append(render(row)));
      container.append(list);
      if (compact && items.length > 5) {
        const extra = make("ul");
        extra.id = list.id + "-more";
        extra.setAttribute("aria-label", "More " + title.toLowerCase());
        const toggle = button("", () => {
          if (expanded.has(title)) expanded.delete(title);
          else expanded.add(title);
          showMore();
        });
        toggle.id = list.id + "-toggle";
        toggle.setAttribute("aria-controls", extra.id);
        const showMore = () => {
          const open = expanded.has(title);
          if (open && !extra.children.length) items.slice(5).forEach(row => extra.append(render(row)));
          extra.hidden = !open;
          toggle.textContent = open ? "Show fewer" : `+${items.length - 5} more`;
          toggle.setAttribute("aria-label", `${toggle.textContent} · ${title}`);
          toggle.setAttribute("aria-expanded", String(open));
        };
        showMore();
        container.append(toggle, extra);
      }
      return container;
    }

    function ownershipItem(row) {
      const item = make("li");
      const waiting = row.bucket === "waiting_on_others";
      const reason = {
        cc_only: "Cc only", forwarded: "Forwarded locally", participant_replied: "Another participant replied",
        ai_handled: "AI found a reply from another participant",
      }[row.ownershipReason];
      const checked = row.verificationMode === "ai_checked";
      const verification = checked ? (row.semanticVerdict === "uncertain" ? "AI uncertain" : "AI checked")
        : row.verificationMode === "ai_unavailable" ? "AI unverified" : "Local rules";
      item.append(make("strong", row.subject), make("p", [row.mailbox, row.participant,
        new Date(row.receivedAt).toLocaleString(), reason, verification].filter(Boolean).join(" · "), "hint"));
      const actions = make("div", "", "row");
      const fields = { accountId: row.accountId, emailId: row.emailId };
      const open = button(waiting ? "Open sent message" : "Open message", () => openOriginal("openThread", fields));
      open.disabled = !row.canOpen;
      actions.append(open);
      if (row.bucket !== "handled_by_others") {
        const date = button(waiting ? "Set reminder date" : "Set follow-up date", async () => {
          const viewing = revision;
          date.disabled = true;
          try {
            const inspected = await request("inspectThread", fields);
            if (viewing === revision) {
              if (!inspected || (waiting && !inspected.messageId)) throw new Error("The message could not be verified.");
              edit({ ...inspected, threadReminder: waiting }, !waiting);
            }
          } catch (error) {
            if (viewing === revision) { fail(error); date.disabled = false; }
          }
        });
        date.disabled = waiting && !row.messageId;
        actions.append(date);
      }
      for (const [closedReason, label] of [["done", "Done"], ["handled_by_other", "Someone else is handling"]]) {
        actions.append(button(label, async () => {
          const viewing = revision;
          const buttons = [...actions.querySelectorAll("button")].filter(node => !node.disabled);
          for (const node of buttons) node.disabled = true;
          try {
            await request("closeThread", { accountId: row.accountId, threadKey: row.threadKey,
              closedReason, closedLastTs: row.closedLastTs, closedMessageId: row.closedMessageId });
            if (viewing === revision) runRefresh(false);
          } catch (error) {
            if (viewing === revision) {
              fail(error);
              for (const node of buttons) node.disabled = false;
            }
          }
        }));
      }
      const key = encodeURIComponent(JSON.stringify([row.accountId, row.threadKey]));
      [...actions.children].forEach((action, position) => { action.id = `ownership-${key}-${position}`; });
      item.append(actions);
      return item;
    }

    function personalItem(row) {
      const item = make("li");
      item.append(make("strong", row.subject),
        make("p", [row.mailbox, row.label, row.state === "due" ? "Due" : "Upcoming",
          new Date(row.dueAt).toLocaleString()].filter(Boolean).join(" · "), "hint"));
      const actions = make("div", "", "row");
      const open = button("Open incoming message", () => openOriginal("openPersonal", personalTarget(row)));
      open.disabled = !row.canOpen;
      if (!row.canOpen) item.append(make("p", "The complete original is unavailable in this mailbox cache.", "hint"));
      const change = button("Change date", () => edit(row, true));
      change.disabled = !row.canEdit;
      const done = button("Complete follow-up", async () => {
        const viewing = revision;
        done.disabled = true;
        try { await request("completePersonal", personalTarget(row)); runRefresh(false); }
        catch (error) { if (viewing === revision) { fail(error); done.disabled = false; } }
      });
      const key = encodeURIComponent(JSON.stringify([row.accountId, row.emailId]));
      [open, change, done].forEach((action, position) => { action.id = `personal-followup-${key}-${position}`; });
      actions.append(open, change, done);
      item.append(actions);
      return item;
    }

    function historyItem(row) {
      const item = make("li");
      const open = button("Open reply", () => openOriginal("openReceipt", {
        accountId: row.accountId, messageId: row.messageId, expectedClearedAt: row.clearedAt,
      }));
      open.id = `followup-reply-${encodeURIComponent(JSON.stringify([row.accountId, row.messageId]))}`;
      open.disabled = !row.canOpen;
      item.append(make("strong", row.subject), make("p", row.mailbox + " · Cleared " + new Date(row.clearedAt).toLocaleString(), "hint"), open);
      if (!row.canOpen) item.append(make("p", "The exact reply is unavailable in this mailbox cache.", "hint"));
      return item;
    }

    function paintList() {
      const signature = JSON.stringify([rows, personal, history, accounts, selectedAccount,
        awaitingReply, waitingOnOthers, handledByOthers, settings, semanticStatus]);
      if (signature === listSignature) return;
      listSignature = signature;
      const focus = content.contains(document.activeElement) ? document.activeElement.id : "";
      const selected = row => !selectedAccount || row.accountId === selectedAccount;
      const sent = listSection("Sent follow-up reminders", rows.filter(selected), row => {
        const item = make("li");
        const label = row.state === "due" ? "Due · No reply seen" : row.state === "check" ? "Check mailbox" : "Upcoming";
        item.append(make("strong", row.subject), make("p", `${row.mailbox} · ${row.recipient} · ${label} · ${new Date(row.dueAt).toLocaleString()}`, "hint"));
        const actions = make("div", "", "row");
        const open = button("Open sent message", () => openOriginal("open", target(row)));
        open.disabled = !row.canOpen;
        if (!row.canOpen) item.append(make("p", "The complete original is not available in the cache.", "hint"));
        const change = button("Change date", () => edit(row));
        const dismiss = button("Dismiss reminder", async () => {
          const viewing = revision;
          dismiss.disabled = true;
          try { await request("dismiss", target(row)); runRefresh(false); }
          catch (error) { if (viewing === revision) { fail(error); dismiss.disabled = false; } }
        });
        const key = encodeURIComponent(JSON.stringify([row.accountId, row.messageId]));
        [open, change, dismiss].forEach((action, position) => { action.id = `sent-followup-${key}-${position}`; });
        actions.append(open, change, dismiss);
        item.append(actions);
        return item;
      });
      const incoming = listSection("Private incoming follow-ups", personal.filter(selected), personalItem);
      const cleared = listSection("Cleared by a reply", history.filter(selected), historyItem, false);
      const ownership = [];
      if (settings?.proactiveEnabled) {
        ownership.push(listSection("Awaiting your reply", awaitingReply.filter(selected), ownershipItem),
          listSection("Waiting on others", waitingOnOthers.filter(selected), ownershipItem));
        const handled = handledByOthers.filter(selected);
        const drawer = make("details");
        drawer.id = "followups-handled-drawer";
        drawer.open = content.querySelector("#followups-handled-drawer")?.open ?? false;
        drawer.append(make("summary", `Handled by others / low priority (${handled.length})`));
        ownership.push(listSection("Handled by others / low priority", handled, ownershipItem, true, drawer));
        if (semanticStatus?.enabled) ownership.unshift(make("p", semanticStatus.note, "hint"));
      }
      const filterLabel = make("label", "Mailbox");
      const filter = make("select");
      filter.id = "followups-mailbox";
      filter.append(new Option("All mailboxes", ""));
      for (const account of accounts) filter.append(new Option(account.label, account.id));
      filter.value = selectedAccount;
      filter.addEventListener("change", () => { selectedAccount = filter.value; paintList(); });
      filterLabel.appendChild(filter);
      const done = button("Close", close);
      done.id = "sent-followups-close";
      content.replaceChildren(filterLabel, sent, incoming, ...ownership, cleared, done);
      if (focus) (document.getElementById(focus) || done).focus();
    }

    async function runRefresh(checkSemantic = false) {
      if (!shortcut) return;
      const semantic = checkSemantic === true;
      if (running) {
        rerun = true;
        rerunSemantic ||= semantic;
        return;
      }
      running = true;
      lastRefreshAt = Date.now();
      clearTimeout(timer);
      clearTimeout(debounceTimer);
      debounceTimer = null;
      try {
        const viewing = revision;
        if (dialog.open && page === "list") {
          const overview = await request("overview", { semanticCheck: semantic });
          if (viewing === revision) {
            ({ sent: rows, personal, history, accounts, settings, semanticStatus,
              awaitingReply = [], waitingOnOthers = [], handledByOthers = [] } = overview);
            if (!accounts.some(account => account.id === selectedAccount)) selectedAccount = "";
            status.textContent = "";
          }
        } else {
          const result = await request("list", { includePersonal: true });
          rows = Array.isArray(result) ? result : Array.isArray(result?.sent) ? result.sent : [];
          personal = Array.isArray(result?.personal) ? result.personal : [];
        }
        const reminders = [...rows, ...personal];
        const attention = reminders.filter(row => row.state !== "waiting").length;
        shortcut.textContent = attention ? `Follow-ups (${attention})` : "Follow-ups";
        if (dialog.open && page === "list") paintList();
        const next = reminders.reduce((deadline, row) => row.state === "waiting" && Number.isFinite(row.dueAt)
          ? Math.min(deadline, row.dueAt) : deadline, Infinity);
        if (Number.isFinite(next)) {
          timer = setTimeout(() => { void runRefresh(false); }, Math.max(100, Math.min(2 ** 31 - 1, next - Date.now() + 20)));
        }
      } catch (error) { if (dialog.open && page === "list") fail(error); }
      finally {
        running = false;
        if (rerun) {
          const check = rerunSemantic;
          rerun = false;
          rerunSemantic = false;
          void runRefresh(check);
        }
      }
    }

    function scheduleRefresh(options = {}) {
      if (!shortcut) return;
      const semantic = options?.checkSemantic === true;
      if (options?.source === "focus") {
        if (Date.now() - lastRefreshAt < FOCUS_COOLDOWN_MS) return;
        void runRefresh(false);
        return;
      }
      if (semantic) {
        void runRefresh(true);
        return;
      }
      clearTimeout(debounceTimer);
      debounceTimer = setTimeout(() => {
        debounceTimer = null;
        void runRefresh(false);
      }, SYNC_DEBOUNCE_MS);
    }

    function refresh(checkSemantic = false) {
      if (checkSemantic === true) return runRefresh(true);
      scheduleRefresh({ source: "sync", checkSemantic: false });
    }

    function showList(restoreFocusId = "") {
      const switched = show("Follow-up reminders", "list");
      listSignature = undefined;
      expanded.clear();
      paintList();
      if (typeof restoreFocusId === "string" && restoreFocusId) {
        (document.getElementById(restoreFocusId) || document.getElementById("sent-followups-close"))?.focus();
      }
      if (switched && typeof window !== "undefined") window.morrowMotion?.swapContent?.(content);
      void runRefresh(true);
    }

    function installList(parent) {
      shortcut = button("Follow-ups", showList);
      shortcut.setAttribute("aria-haspopup", "dialog");
      shortcut.setAttribute("aria-controls", dialog.id);
      parent.appendChild(shortcut);
      window.addEventListener("focus", () => scheduleRefresh({ source: "focus", checkSemantic: false }));
      mountSettings(request, () => { void runRefresh(false); });
      void runRefresh(false);
    }

    function addReaderAction(parent, email, privateDate = false) {
      const label = privateDate ? "Set private follow-up…" : "Remind me if there’s no reply";
      const open = button(label, async () => {
        closeCompactPopovers();
        try {
          open.disabled = true;
          const row = await request(privateDate ? "inspectPersonal" : "inspect", { accountId: email.accountId, emailId: email.id });
          if (!open.isConnected) return;
          if (!row) throw new Error(privateDate ? "This incoming message could not be verified." : "Choose a confirmed Sent message to one recipient.");
          edit(row, privateDate);
        } catch (error) {
          if (open.isConnected) { show("Follow-up reminder", "error"); content.append(button("Close", close)); fail(error); }
        } finally { open.disabled = false; }
      });
      open.setAttribute("aria-haspopup", "dialog");
      parent.appendChild(open);
    }

    return { installList, addReaderAction, refresh };
  }

  window.morrowSentFollowups = { create };
})();

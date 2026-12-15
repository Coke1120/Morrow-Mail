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
    let timer, revision = 0, page = "", listSignature;
    let rows = [], personal = [], history = [], accounts = [], selectedAccount = "";
    let running, rerun = false, shortcut;

    let subpage = "";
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
      void close();
    });
    dialog.addEventListener("close", () => { if (!dialog.open) { ++revision; page = ""; subpage = ""; } });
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
          else await request("save", { ...target(row), emailId: row.emailId, dueAt });
          if (editing === revision) close();
          refresh();
        } catch (error) {
          if (editing === revision) { fail(error); save.disabled = false; }
        }
      });
      date.focus();
    }

    async function openOriginal(action, fields) {
      const viewing = revision;
      try {
        let data = await request(action, fields);
        if (viewing !== revision) return;
        if (!data?.email && data?.accountId && data?.emailId) {
          data = await call("mail:openEmail", { accountId: data.accountId, emailId: data.emailId, cacheOnly: true });
          if (viewing !== revision) return;
        }
        const email = data?.email;
        if (!email) throw new Error("The original sent message could not be loaded.");
        show(email.subject || "(No subject)", "original");
        content.append(make("p", `From ${email.from || ""}`, "meta"), make("p", `To ${(email.to || []).join(", ")}`, "meta"));
        paintOriginal(content, email);
        content.append(button("Back to follow-ups", showList), button("Close", close));
        if (typeof window !== "undefined") window.morrowMotion?.swapContent?.(content);
      } catch (error) { if (viewing === revision) fail(error); }
    }

    function listSection(title, items, render) {
      const section = make("section");
      section.append(make("h3", title));
      if (!items.length) {
        section.append(make("p", "No items.", "hint"));
        return section;
      }
      const list = make("ul");
      list.setAttribute("aria-label", title);
      items.forEach(row => list.append(render(row)));
      section.append(list);
      return section;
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
        try { await request("completePersonal", personalTarget(row)); refresh(); }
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
      const signature = JSON.stringify([rows, personal, history, accounts, selectedAccount]);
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
          try { await request("dismiss", target(row)); refresh(); }
          catch (error) { if (viewing === revision) { fail(error); dismiss.disabled = false; } }
        });
        const key = encodeURIComponent(JSON.stringify([row.accountId, row.messageId]));
        [open, change, dismiss].forEach((action, position) => { action.id = `sent-followup-${key}-${position}`; });
        actions.append(open, change, dismiss);
        item.append(actions);
        return item;
      });
      const incoming = listSection("Private incoming follow-ups", personal.filter(selected), personalItem);
      const cleared = listSection("Cleared by a reply", history.filter(selected), historyItem);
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
      content.replaceChildren(filterLabel, sent, incoming, cleared, done);
      if (focus) (document.getElementById(focus) || done).focus();
    }

    async function refresh() {
      if (!shortcut) return;
      if (running) { rerun = true; return; }
      running = true;
      clearTimeout(timer);
      try {
        const viewing = revision;
        if (dialog.open && page === "list") {
          const overview = await request("overview");
          if (viewing === revision) {
            ({ sent: rows, personal, history, accounts } = overview);
            if (!accounts.some(account => account.id === selectedAccount)) selectedAccount = "";
          }
        } else {
          rows = await request("list");
        }
        const attention = rows.filter(row => row.state !== "waiting").length;
        shortcut.textContent = attention ? `Follow-ups (${attention})` : "Follow-ups";
        if (dialog.open && page === "list") paintList();
        const waiting = rows.find(row => row.state === "waiting")?.dueAt ?? Infinity;
        const personalDue = dialog.open && page === "list" ? personal.find(row => row.state === "waiting")?.dueAt : undefined;
        const next = Math.min(waiting, personalDue ?? Infinity);
        if (Number.isFinite(next)) timer = setTimeout(refresh, Math.max(100, Math.min(2 ** 31 - 1, next - Date.now() + 20)));
      } catch (error) { if (dialog.open && page === "list") fail(error); }
      finally {
        running = false;
        if (rerun) { rerun = false; refresh(); }
      }
    }

    function showList() {
      const switched = show("Follow-up reminders", "list");
      listSignature = undefined;
      paintList();
      if (switched && typeof window !== "undefined") window.morrowMotion?.swapContent?.(content);
      refresh();
    }

    function installList(parent) {
      shortcut = button("Follow-ups", showList);
      shortcut.setAttribute("aria-haspopup", "dialog");
      shortcut.setAttribute("aria-controls", dialog.id);
      parent.appendChild(shortcut);
      window.addEventListener("focus", refresh);
      refresh();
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

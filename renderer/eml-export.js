(() => {
  "use strict";

  const channel = "mail:exportLocalMessage";
  const request = (action, payload) => call(channel, { action, ...payload });
  const identity = email => ({ accountId: email.accountId, emailId: email.id });
  const dialogId = "eml-export-dialog";
  const message = error => error?.message || String(error);

  async function reveal(token, status) {
    try {
      await request("reveal", { token });
    } catch (error) {
      status(message(error));
    }
  }

  async function saveSingle(email) {
    const result = await request("saveSingle", {
      ...identity(email), filename: (email.subject || "Untitled message") + ".eml",
    });
    if (!result?.saved) return;
    showStatus("Original message saved as EML.");
    const button = document.getElementById("eml-export-show");
    const token = result.savedLocation?.token;
    if (button && token) {
      button.hidden = false;
      button.onclick = () => reveal(token, error => showStatus(error, true));
    }
  }

  function element(tag, text, className) {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (className) node.className = className;
    return node;
  }

  function button(text, className) {
    const node = element("button", text, className);
    node.type = "button";
    return node;
  }

  async function openBatchExport(messages, selectionGuard) {
    if (document.getElementById(dialogId)) return;
    selectionGuard();
    const dialog = element("dialog");
    dialog.id = dialogId;
    const title = element("h2", "Export selected as EML files");
    title.id = "eml-export-title";
    dialog.setAttribute("aria-labelledby", title.id);
    const status = element("p", "Checking the selected originals…", "hint");
    status.setAttribute("role", "status");
    const list = element("ol");
    list.setAttribute("aria-label", "Messages to export");
    const progress = element("progress");
    progress.hidden = true;
    progress.setAttribute("aria-label", "Messages processed");
    const actions = element("div", "", "row");
    const choose = button("Choose folder & export…", "primary");
    choose.disabled = true;
    const close = button("Cancel", "ghost");
    close.autofocus = true;
    const isWindows = /^Win/i.test(navigator.userAgentData?.platform || navigator.platform);
    const show = button(isWindows ? "Show in File Explorer" : "Show in Finder", "ghost");
    show.hidden = true;
    actions.append(choose, show, close);
    const body = element("div", "", "dialog-body");
    body.append(title, status, progress, list, actions);
    dialog.append(body);
    document.body.append(dialog);

    let running = false;
    let picking = false;
    let stopping = false;
    function cancel() {
      if (running) {
        stopping = true;
        close.disabled = true;
        status.textContent = "Stopping after this message…";
      } else if (!picking) {
        closeDialog(dialogId);
      }
    }
    close.onclick = cancel;
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      cancel();
    });
    dialog.addEventListener("close", () => dialog.remove(), { once: true });
    openDialog(dialogId);

    try {
      const review = await request("reviewBatch", { items: messages.map(identity) });
      if (!dialog.open) return;
      selectionGuard();
      const { sessionId, items } = review;
      const rows = items.map(item => {
        const date = item.date ? new Date(item.date) : null;
        const when = date && !Number.isNaN(date.getTime()) ? shownWhen(date, true) : "Date unknown";
        const size = item.cachedSize == null ? "Size unknown" : fileSize(item.cachedSize);
        const row = element("li");
        row.append(element("div", `${item.subject || "Untitled message"} · ${item.from || "Unknown sender"} · ${when} · ${size}`),
          element("div", `${item.accountLabel} · ${item.proposedFilename}`, "hint"));
        list.append(row);
        const outcome = element("div", "", "hint");
        row.append(outcome);
        return outcome;
      });
      const ready = `Review ${items.length} originals before choosing an export folder.`;
      status.textContent = ready;
      choose.disabled = false;
      choose.onclick = async () => {
        if (picking || running) return;
        picking = true;
        choose.disabled = close.disabled = true;
        try {
          selectionGuard();
          const folder = await request("chooseBatchFolder", { sessionId });
          if (!folder?.ready) return;
          selectionGuard();
          running = true;
        } catch (error) {
          status.textContent = message(error);
        } finally {
          picking = false;
          if (!running) choose.disabled = close.disabled = false;
        }
        if (!running) return;

        choose.hidden = true;
        close.textContent = "Stop after this message";
        close.disabled = false;
        close.focus();
        progress.max = items.length;
        progress.value = 0;
        progress.hidden = false;
        let saved = 0;
        let failed = 0;
        let latestToken;
        for (const [position, item] of items.entries()) {
          if (stopping) {
            rows[position].textContent = "Skipped";
            continue;
          }
          status.textContent = `Exporting message ${position + 1} of ${items.length}…`;
          try {
            const exported = await request("exportBatchItem", { sessionId, index: item.index });
            if (exported?.status !== "saved") throw new Error("The file could not be saved.");
            rows[position].textContent = `Saved ${exported.filename}`;
            latestToken = exported.savedLocation?.token || latestToken;
            saved++;
          } catch (error) {
            rows[position].textContent = `Failed. ${message(error)}`;
            failed++;
          }
          progress.value = saved + failed;
        }

        running = false;
        close.textContent = "Close";
        close.disabled = false;
        close.focus();
        const skipped = items.length - saved - failed;
        status.textContent = `${saved} saved${failed ? `, ${failed} failed` : ""}${skipped ? `, ${skipped} skipped` : ""}.`;
        if (latestToken) {
          show.hidden = false;
          show.onclick = () => reveal(latestToken, error => { status.textContent = error; });
        }
      };
    } catch (error) {
      if (dialog.open) status.textContent = message(error);
    }
  }

  window.morrowEmlExport = { saveSingle, openBatchExport };
})();

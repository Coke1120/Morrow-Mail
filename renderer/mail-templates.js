(() => {
  "use strict";

  let pageMailbox;
  let pageRequest = 0;
  let selected = null;
  let edit = null;
  let picker = null;

  const activeMailbox = () => {
    const account = selectedAccount();
    return account && !account.isLocal && !state.allInbox && !state.outbox ? account : null;
  };
  const mailboxLabel = account => account.displayEmail || account.email;
  const status = (id, message = "", error = false) => {
    const node = $(id);
    node.textContent = message;
    node.classList.toggle("error", error);
  };

  function renderTemplateBody(target, html, preview = false) {
    const body = document.createDocumentFragment();
    window.morrowMailSanitizer.append(body, html, "mail-template");
    if (preview) for (const link of body.querySelectorAll("a[href]")) link.removeAttribute("href");
    target.replaceChildren(body);
  }

  function selectTemplate(row, focus = true) {
    const previousId = selected?.id || "";
    selected = row;
    $("template-detail").hidden = !row;
    $("templates-panel").classList.toggle("template-detail-open", !!row);
    for (const button of $("templates-list").querySelectorAll("button")) {
      button.setAttribute("aria-current", String(button.dataset.templateId === row?.id));
    }
    $("template-preview").replaceChildren();
    if (!row) {
      $("template-title").textContent = "";
      $("template-subject").textContent = "";
      return;
    }
    $("template-title").textContent = row.name;
    $("template-subject").textContent = row.subject || "(no subject)";
    try {
      renderTemplateBody($("template-preview"), row.htmlBody, true);
      status("templates-status");
    } catch (error) {
      const message = error?.message || "Could not preview template.";
      const notice = document.createElement("p");
      notice.className = "hint";
      notice.textContent = message;
      $("template-preview").replaceChildren(notice);
      status("templates-status", message, true);
    }
    if (row.id !== previousId && typeof window !== "undefined") {
      window.morrowMotion?.swapContent?.($("template-detail"));
    }
    if (focus) $("template-title").focus();
  }

  function clearPending(list = $("templates-list"), resetMailbox = true) {
    if (list) list.replaceChildren();
    if ($("templates-status")?.textContent === "Loading templates…") status("templates-status");
    if (resetMailbox) pageMailbox = undefined;
  }

  function cancelPending() {
    const list = $("templates-list");
    if (!list?.querySelector(":scope > .body-pending")) return;
    pageRequest += 1;
    clearPending(list, true);
  }

  async function refresh(force = false, selectId = "", focus = false) {
    if (state.view !== "templates") {
      cancelPending();
      return;
    }
    const account = activeMailbox();
    const accountId = account?.id || "";
    if (!force && accountId === pageMailbox) return;
    pageMailbox = accountId;
    const request = ++pageRequest;
    const list = $("templates-list");
    $("templates-new").disabled = !account;
    $("templates-mailbox").textContent = account ? mailboxLabel(account) : "Choose a connected mailbox in Mail.";
    list.replaceChildren();
    selectTemplate(null);
    status("templates-status", account ? "Loading templates…" : "");
    if (!account) return;
    const pending = document.createElement("li");
    pending.className = "body-pending";
    const spin = document.createElement("div");
    spin.className = "page-busy-spin";
    spin.setAttribute("aria-hidden", "true");
    const pendingLabel = document.createElement("p");
    pendingLabel.className = "body-pending-label";
    pendingLabel.textContent = "Loading templates…";
    pending.append(spin, pendingLabel);
    list.append(pending);
    const current = () => request === pageRequest && state.view === "templates" && activeMailbox()?.id === accountId;
    try {
      const rows = await call("mail:listTemplates", { accountId });
      if (!current()) {
        if (request === pageRequest) clearPending(list, true);
        return;
      }
      list.replaceChildren();
      for (const row of rows) {
        const item = document.createElement("li");
        const button = document.createElement("button");
        button.type = "button";
        button.className = "ghost";
        button.dataset.templateId = row.id;
        button.textContent = row.name;
        button.setAttribute("aria-current", "false");
        button.onclick = () => selectTemplate(row);
        item.append(button);
        list.append(item);
      }
      if (rows.length && typeof window !== "undefined") {
        window.morrowMotion?.swapContent?.(list);
      }
      status("templates-status", rows.length ? "" : "No saved templates yet.");
      const row = rows.find(item => item.id === selectId);
      if (row) selectTemplate(row, focus);
      else if (focus) (list.querySelector("button") || $("templates-new")).focus();
    } catch (error) {
      if (current()) {
        list.replaceChildren();
        status("templates-status", error.message, true);
      } else if (request === pageRequest) {
        clearPending(list, true);
      }
    }
  }

  function editSnapshot() {
    return JSON.stringify([$("template-name").value, $("template-email-subject").value, $("template-body").innerHTML]);
  }

  function openEditor(row, opener) {
    const account = activeMailbox();
    if (!account || account.id !== pageMailbox || $("template-edit").open || edit?.busy) return;
    $("template-body").replaceChildren();
    try {
      renderTemplateBody($("template-body"), row?.htmlBody || "");
    } catch (error) {
      $("template-name").value = "";
      $("template-email-subject").value = "";
      $("template-body").replaceChildren();
      status("templates-status", error?.message || "Could not edit template.", true);
      return;
    }
    $("template-edit-title").textContent = row ? "Edit template" : "New template";
    $("template-edit-mailbox").textContent = mailboxLabel(account);
    $("template-name").value = row?.name || "";
    $("template-email-subject").value = row?.subject || "";
    status("template-edit-status");
    // The modal keeps the edit bound to the mailbox where it was opened.
    edit = { accountId: account.id, id: row?.id, opener, baseline: editSnapshot() };
    openDialog("template-edit");
  }

  async function cancelEditor() {
    const current = edit;
    if (!current || current.busy || current.confirming) return;
    if (editSnapshot() !== current.baseline) {
      current.confirming = true;
      const confirmation = askConfirm({
        title: "Discard template changes?",
        body: "Your unsaved template changes will be lost.",
        confirm: "Discard changes", cancel: "Keep editing",
      });
      $("confirm-cancel").focus();
      const result = await confirmation;
      current.confirming = false;
      if (!result.ok || edit !== current) return;
    }
    current.busy = true;
    await confirmSettled();
    await closeDialog("template-edit");
    if (edit === current) {
      edit = null;
      current.opener.focus();
    }
  }

  async function saveEditor(event) {
    event.preventDefault();
    const current = edit;
    if (!current || current.busy || current.confirming) return;
    const save = $("template-save");
    const editor = $("template-body");
    current.busy = true;
    save.disabled = true;
    $("template-edit-cancel").disabled = true;
    $("template-name").readOnly = $("template-email-subject").readOnly = true;
    editor.contentEditable = "false";
    try {
      if (editor.innerHTML.length > 100000) throw new Error("Keep the formatted message under 100,000 characters.");
      const saved = await call("mail:saveTemplate", {
        accountId: current.accountId, id: current.id,
        name: $("template-name").value.trim(), subject: $("template-email-subject").value,
        htmlBody: window.morrowComposeFormat.capture(editor, "mail-template"),
      });
      await closeDialog("template-edit");
      if (edit === current) edit = null;
      if (state.view === "templates" && activeMailbox()?.id === current.accountId) await refresh(true, saved.id, true);
    } catch (error) {
      status("template-edit-status", error.message, true);
    } finally {
      current.busy = false;
      save.disabled = false;
      $("template-edit-cancel").disabled = false;
      $("template-name").readOnly = $("template-email-subject").readOnly = false;
      editor.contentEditable = "true";
    }
  }

  async function deleteTemplate() {
    const row = selected;
    const accountId = pageMailbox;
    if (!row || activeMailbox()?.id !== accountId) return;
    const confirmation = askConfirm({
      title: "Delete template?",
      body: `Delete “${row.name}” from ${$("templates-mailbox").textContent}?`,
      confirm: "Delete template", cancel: "Cancel",
    });
    $("confirm-cancel").focus();
    const answer = await confirmation;
    await confirmSettled();
    if (!answer.ok) {
      if (selected === row) $("template-delete").focus();
      return;
    }
    try {
      await call("mail:deleteTemplate", { accountId, id: row.id });
      if (state.view === "templates" && activeMailbox()?.id === accountId) await refresh(true, "", true);
    } catch (error) {
      if (state.view === "templates" && activeMailbox()?.id === accountId) status("templates-status", error.message, true);
    }
  }

  async function writeEmail() {
    const row = selected;
    const accountId = pageMailbox;
    if (!row || activeMailbox()?.id !== accountId) return;
    const holder = document.createElement("div");
    try {
      renderTemplateBody(holder, row.htmlBody);
      await presentCompose({
        kind: "new", accountId, subject: row.subject,
        body: plainFromComposeHtml(holder.innerHTML), htmlBody: holder.innerHTML,
        skipRecipientDefaults: true, fromMailTemplate: true,
      });
    } catch (error) {
      status("templates-status", error?.message || "Could not open template.", true);
    }
  }

  const reload = () => refresh(true, selected?.id);

  function wirePage() {
    $("rail-templates").onclick = () => {
      showPrimary("templates", "templates-panel");
      reload();
    };
    $("templates-new").onclick = event => openEditor(null, event.currentTarget);
    $("template-edit-open").onclick = event => openEditor(selected, event.currentTarget);
    $("template-delete").onclick = deleteTemplate;
    $("template-write").onclick = writeEmail;
    $("templates-back").onclick = () => {
      const id = selected?.id;
      selectTemplate(null);
      ([...$("templates-list").querySelectorAll("button")].find(button => button.dataset.templateId === id) || $("templates-new")).focus();
    };
    const toolbar = $("template-format");
    for (const command of ["bold", "italic", "underline", "insertUnorderedList", "insertOrderedList"]) {
      const button = $("compose-format").querySelector(`button[data-command="${command}"]`);
      if (button) toolbar.append(button.cloneNode(true));
    }
    const editor = $("template-body");
    bindRichEditor(toolbar, editor, null, "mail-template");
    editor.addEventListener("drop", event => event.preventDefault());
    $("template-form").onsubmit = saveEditor;
    $("template-edit-cancel").onclick = cancelEditor;
    $("template-edit").oncancel = event => {
      event.preventDefault();
      cancelEditor();
    };
  }

  function composeTemplateOwner() {
    const account = composeAccount();
    const meta = state.composeMeta;
    if (!$("compose").open || !account || meta.kind !== "new" || meta.ordinaryDraftResume || state.botDraftReview
        || state.composeInitializing || state.composeIdentityError || !state.composeIdentity
        || state.composePending || state.composeQueued || state.draftWrite?.pending) return "";
    return JSON.stringify([state.composeSession, account.id, account.bodyEpoch, meta.fromAddress]);
  }

  function syncComposeButton() {
    const button = $("compose-template-open");
    if (!button) return;
    button.hidden = state.composeMeta?.kind !== "new" || !!state.composeMeta?.ordinaryDraftResume || !!state.botDraftReview;
    button.disabled = !composeTemplateOwner();
  }

  function previewPickerSelection() {
    const row = picker?.rows.find(item => item.id === $("compose-template-select").value);
    $("compose-template-apply").disabled = !row;
    $("compose-template-preview").hidden = !row;
    if (picker?.rows.length && $("compose-template-status").classList.contains("error") && composeTemplateOwner() === picker.owner) {
      status("compose-template-status");
    }
    if (!row) return;
    const body = [...plainFromComposeHtml(row.htmlBody).replace(/\s+/g, " ")];
    const excerpt = body.slice(0, 240).join("");
    $("compose-template-subject").textContent = row.subject || "(no subject)";
    $("compose-template-excerpt").textContent = excerpt ? excerpt + (body.length > 240 ? "…" : "") : "(no body)";
  }

  async function openPicker() {
    const owner = composeTemplateOwner();
    if (!owner || $("compose-template-picker").open) return;
    const account = composeAccount();
    const current = { owner, rows: [] };
    picker = current;
    $("compose-template-mailbox").textContent = mailboxLabel(account);
    const select = $("compose-template-select");
    select.replaceChildren(option("", "Choose a template"));
    select.disabled = true;
    previewPickerSelection();
    status("compose-template-status", "Loading templates…");
    openDialog("compose-template-picker");
    try {
      const rows = await call("mail:listTemplates", { accountId: account.id });
      if (picker !== current || !$("compose-template-picker").open) return;
      if (composeTemplateOwner() !== owner) throw new Error("The sender changed. Close this picker and choose a template again.");
      current.rows = rows;
      for (const row of rows) select.append(option(row.id, row.name));
      select.disabled = !rows.length;
      status("compose-template-status", rows.length ? "" : "No saved templates for this mailbox.");
    } catch (error) {
      if (picker === current) status("compose-template-status", error.message, true);
    }
  }

  function closePicker() {
    picker = null;
    releaseClosingDialog($("compose-template-picker"));
    $("compose-template-open").focus();
  }

  function applyPicker() {
    if (!picker || !$("compose-template-picker").open) return;
    if (composeTemplateOwner() !== picker.owner) {
      status("compose-template-status", "The sender changed. Close this picker and choose a template again.", true);
      return;
    }
    const row = picker.rows.find(item => item.id === $("compose-template-select").value);
    if (!row) return;
    try {
      renderTemplateBody($("compose-editor"), row.htmlBody);
    } catch (error) {
      status("compose-template-status", error?.message || "Could not apply template.", true);
      return;
    }
    $("compose-subject").value = row.subject;
    const signature = $("signature");
    const chosen = !signature.hidden && state.signatures.find(item => String(item.id) === signature.value);
    state.signatureText = signaturePlain(chosen);
    state.signatureHtml = signatureMarkup(chosen);
    updateComposeSignatureNode(state.signatureText, state.signatureHtml);
    state.composeInputVersions.subject += 1;
    state.composeInputVersions.body += 1;
    syncComposePlainFromEditor();
    if (typeof syncComposeWindowTitle === "function") syncComposeWindowTitle();
    closePicker();
  }

  function wireCompose() {
    $("compose-template-open").onclick = openPicker;
    $("compose-template-select").onchange = previewPickerSelection;
    $("compose-template-apply").onclick = applyPicker;
    $("compose-template-cancel").onclick = closePicker;
    $("compose-template-picker").addEventListener("cancel", event => {
      event.preventDefault();
      closePicker();
    });
  }

  window.morrowMailTemplates = { refresh, reload, wirePage, wireCompose, syncComposeButton, closePicker, cancelPending };
})();

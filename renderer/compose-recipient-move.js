(function () {
  "use strict";

  const roles = { to: "To", cc: "Cc", bcc: "Bcc" };
  const fields = Object.keys(roles);
  let refresh = () => {};

  function mailboxKey(mailbox) {
    if (/[<>\p{Cc}\p{Cf}]/u.test(mailbox)) return "";
    const policy = window.morrowComposePolicy;
    const address = mailbox.trim();
    const at = address.lastIndexOf("@");
    const domain = address.slice(at + 1).toLowerCase();
    // Compare IDN spellings using the same host mapping as MIME. Only a domain
    // can enter the URL parser, so URL delimiters cannot change its meaning.
    if (at > 0 && /[^\x00-\x7f]/.test(domain) && /^[a-z0-9.\-\u0080-\u{10ffff}]+$/u.test(domain)) {
      try {
        const hostname = new URL("https://" + domain).hostname;
        if (policy.domain(hostname)) return policy.address(address.slice(0, at + 1) + hostname);
      } catch {
        // Leave an unmappable domain to the existing address validation.
      }
    }
    return policy.address(address);
  }

  function mailboxes(value) {
    // MIME treats comments as whitespace. Mask them without moving any offsets
    // so edits still use the exact original text, including display names.
    let malformed = false;
    const header = value.replace(/"(?:[^"\\]|\\.)*"|\((?:[^()\\]|\\.)*\)|["()\\]/g, token => {
      if (token.length === 1) malformed = true;
      return token.startsWith("(") ? " ".repeat(token.length) : token;
    });
    if (malformed) return null;

    const rows = [];
    for (const range of window.morrowRecipientSuggest.recipientRanges(header)) {
      const text = value.slice(range.start, range.end).trim();
      if (!text) continue;
      const prefix = header.slice(range.start, range.end).trim();
      const named = /^(?:[^"<>()@:;]|"(?:[^"\\]|\\.)*")*<([^<>]+)>$/.exec(prefix);
      const mailbox = named ? named[1] : prefix;
      const email = mailboxKey(mailbox);
      if (!email) return null;
      rows.push({ ...range, text, email });
    }
    return rows;
  }

  function remove(value, row) {
    if (row.start) return value.slice(0, row.start - 1) + value.slice(row.end);
    return value.slice(row.end + 1).trimStart();
  }

  function mount({ owner, update, notify }) {
    const get = id => document.getElementById("compose-recipient-move-" + id);
    const dialog = document.getElementById("compose-recipient-move");
    if (!dialog) return;
    const compose = document.getElementById("compose");
    const inputs = Object.fromEntries(fields.map(id => [id, document.getElementById("compose-" + id)]));
    const open = get("open");
    const undo = get("undo");
    const source = get("source");
    const address = get("address");
    const destination = get("destination");
    const confirm = get("confirm");
    const status = get("status");
    let draft;
    let lastMove;

    const current = () => Object.fromEntries(fields.map(id => [id, inputs[id].value]));
    const matches = values => Object.keys(values).every(id => inputs[id].value === values[id]);
    const owns = entry => entry && entry.owner === owner() && matches(entry.values);
    const fill = (select, placeholder, choices = []) => {
      select.replaceChildren(new Option(placeholder, ""), ...choices.map(([value, label]) => new Option(label, value)));
    };

    refresh = () => {
      if (dialog.open && !owns(draft)) dialog.close();
      open.disabled = !owner();
      undo.hidden = !owns(lastMove);
    };

    function plan() {
      const from = source.value;
      const to = destination.value;
      const rows = from && mailboxes(draft.values[from]);
      const selected = address.value && rows?.[Number(address.value)];
      if (!selected || !to || from === to) return {};
      const existing = mailboxes(draft.values[to]);
      if (!existing) return { note: "Complete or correct the addresses in " + roles[to] + " first." };
      const duplicates = existing.filter(row => row.email === selected.email);
      if (duplicates.length > 1) return { note: "Resolve repeated addresses in " + roles[to] + " first." };
      const target = draft.values[to];
      const duplicate = duplicates[0];
      const leading = duplicate ? target.slice(duplicate.start, duplicate.end).match(/^\s*/)[0] : "";
      const trailing = duplicate ? target.slice(duplicate.start + leading.length, duplicate.end).match(/\s*$/)[0] : "";
      const next = duplicate
        ? target.slice(0, duplicate.start) + leading + selected.text + trailing + target.slice(duplicate.end)
        : target.trimEnd() + (/[;,]$/.test(target.trimEnd()) ? " " : existing.length ? ", " : "") + selected.text;
      return {
        before: { [from]: draft.values[from], [to]: target },
        after: { [from]: remove(draft.values[from], selected), [to]: next },
        note: duplicate ? roles[to] + " already contains this address. Replace that entry with the selected recipient, or cancel." : "",
        label: (duplicate ? "Replace in " : "Move to ") + roles[to],
      };
    }

    function review() {
      const move = draft && plan();
      confirm.disabled = !move?.after;
      confirm.textContent = move?.label || "Move recipient";
      status.textContent = move?.note || "";
    }

    function write(values) {
      for (const [id, value] of Object.entries(values)) inputs[id].value = value;
      for (const id of Object.keys(values)) {
        inputs[id].dispatchEvent(new Event("input", { bubbles: true }));
        inputs[id].dispatchEvent(new Event("change", { bubbles: true }));
      }
      update();
    }

    open.addEventListener("click", () => {
      const scope = owner();
      if (!scope) return;
      draft = { owner: scope, values: current() };
      fill(source, "Choose a field", fields.map(id => [id, roles[id]]));
      fill(address, "Choose a recipient");
      fill(destination, "Choose a destination");
      address.disabled = destination.disabled = true;
      review();
      dialog.showModal();
    });
    source.addEventListener("change", () => {
      const from = source.value;
      const rows = from && mailboxes(draft.values[from]);
      fill(address, "Choose a recipient", (rows || []).map(({ text }, index) => [
        String(index), text.replace(/^"((?:[^"\\]|\\.)*)"\s*(?=<)/, "$1 "),
      ]));
      address.disabled = !rows?.length;
      fill(destination, "Choose a destination", fields.filter(id => id !== from).map(id => [id, roles[id]]));
      destination.disabled = true;
      review();
      if (from && !rows) status.textContent = "Complete or correct the addresses in " + roles[from] + " first.";
      else if (from && !rows.length) status.textContent = "There are no recipients in " + roles[from] + ".";
    });
    address.addEventListener("change", () => {
      destination.disabled = !address.value;
      if (destination.disabled) destination.value = "";
      review();
    });
    destination.addEventListener("change", review);
    get("cancel").addEventListener("click", () => dialog.close());
    dialog.addEventListener("close", () => {
      if (dialog.open) return;
      draft = null;
      fill(address, "Choose a recipient");
      status.textContent = "";
    });
    get("form").addEventListener("submit", event => {
      event.preventDefault();
      if (!dialog.open || !owns(draft)) {
        if (dialog.open) dialog.close();
        notify("The draft changed. Open Move recipient again.", true);
        return;
      }
      const move = plan();
      if (!move.after) return;
      const scope = draft.owner;
      dialog.close();
      write(move.after);
      lastMove = { owner: scope, before: move.before, values: move.after };
      refresh();
      notify("Recipient moved. You can undo the move in Compose.");
    });
    undo.addEventListener("click", () => {
      if (!owns(lastMove)) return;
      const { before } = lastMove;
      lastMove = null;
      open.focus();
      write(before);
      notify("Recipient move undone.");
    });
    compose.addEventListener("close", refresh);
    for (const id of fields) inputs[id].addEventListener("input", () => {
      if (lastMove && Object.hasOwn(lastMove.values, id) && !matches(lastMove.values)) lastMove = null;
      refresh();
    });
    refresh();
  }

  window.morrowComposeRecipientMove = { mount, refresh: () => refresh() };
})();

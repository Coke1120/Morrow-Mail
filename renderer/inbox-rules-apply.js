/* Issue #1349 Slice 2: Create rule from message + read-only preview & bounded batch apply to downloaded Inbox.
   Standalone UMD module (zero new IPC channels, zero inline styles, Window::Main scoped). */
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowInboxRulesApply = api;
})(typeof window === "object" ? window : globalThis, function () {
  "use strict";

  const CANCEL_SURFACE = "inboxRulesApply";
  const MAX_BATCH_LIMIT = 200;
  const CHUNK_SIZE = 25;
  const MAX_PREVIEW_REQUEST_BYTES = 4096;
  const SVG_NS = "http://www.w3.org/2000/svg";
  const IMAP_GUIDANCE_MESSAGE =
    "Local rules run on new Inbox mail. Retroactive apply requires Gmail API and Outlook Graph accounts.";

  let host = null;
  let wired = false;
  let activeSessionToken = 0;
  let cancelEpoch = 0;
  let requestSeq = 0;
  let activeSession = null;
  let prefillState = null;
  let postSaveState = null;
  const wiredDialogs = new WeakSet();

  function doc() {
    return typeof document !== "undefined" ? document : null;
  }

  function el(id) {
    const d = doc();
    return d && typeof d.getElementById === "function" ? d.getElementById(id) : null;
  }

  function makeIcon(familyClass, shapes, size = 14) {
    const d = doc();
    if (!d || typeof d.createElementNS !== "function") return null;
    const svg = d.createElementNS(SVG_NS, "svg");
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
      const node = d.createElementNS(SVG_NS, shape.tag);
      if (shape.part) node.setAttribute("class", `ico-p ${shape.part}`);
      for (const [k, v] of Object.entries(shape.attrs || {})) {
        node.setAttribute(k, String(v));
      }
      if (Array.isArray(shape.children)) {
        for (const child of shape.children) {
          const childNode = d.createElementNS(SVG_NS, child.tag);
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

  function filterIcon(size = 14) {
    return makeIcon("ico-filter", [
      { tag: "polygon", part: "ico-funnel", attrs: { points: "22 3 2 3 10 12.46 10 19 14 21 14 12.46 22 3" } },
    ], size);
  }

  function plusIcon(size = 13) {
    return makeIcon("ico-plus", [
      {
        tag: "g",
        part: "ico-cross",
        children: [
          { tag: "line", attrs: { x1: 12, y1: 5, x2: 12, y2: 19 } },
          { tag: "line", attrs: { x1: 5, y1: 12, x2: 19, y2: 12 } },
        ],
      },
    ], size);
  }

  function checkIcon(size = 13) {
    return makeIcon("ico-check", [
      { tag: "polyline", part: "ico-tick", attrs: { points: "20 6 9 17 4 12" } },
    ], size);
  }

  function closeIcon(size = 13) {
    return makeIcon("ico-close", [
      {
        tag: "g",
        part: "ico-cross",
        children: [
          { tag: "line", attrs: { x1: 18, y1: 6, x2: 6, y2: 18 } },
          { tag: "line", attrs: { x1: 6, y1: 6, x2: 18, y2: 18 } },
        ],
      },
    ], size);
  }

  function setButtonIconLabel(btn, svg, label) {
    const d = doc();
    if (!btn) return;
    if (svg && d && typeof d.createTextNode === "function") {
      btn.replaceChildren(svg, d.createTextNode(label));
    } else {
      btn.textContent = label;
    }
  }

  function isReaderWindow() {
    if (host && typeof host.isReaderWindow === "function") return !!host.isReaderWindow();
    const d = doc();
    return d?.documentElement?.dataset?.window === "reader";
  }

  function accountList() {
    return Array.isArray(host?.state?.accounts) ? host.state.accounts : [];
  }

  function findAccount(accountId) {
    const id = String(accountId || "").trim();
    if (!id) return null;
    return accountList().find(item => item && item.id === id) || null;
  }

  function accountDisplayLabel(account) {
    if (!account) return "Mailbox";
    if (host && typeof host.accountLabel === "function") return host.accountLabel(account);
    return account.label || account.name || account.email || account.id || "Mailbox";
  }

  function isLocalMessage(email) {
    if (!email) return false;
    if (host && typeof host.isLocalMail === "function") return !!host.isLocalMail(email);
    return email.accountId === "__local__" || email.accountId === "local" || !!email.localOnly;
  }

  function getAccountGen() {
    return host && typeof host.getAccountGen === "function" ? host.getAccountGen() : 0;
  }

  function utf8ByteLength(text) {
    const str = String(text || "");
    if (typeof TextEncoder !== "undefined") return new TextEncoder().encode(str).length;
    if (typeof Buffer !== "undefined") return Buffer.byteLength(str, "utf8");
    return str.length;
  }

  function splitAddressTokens(input) {
    const tokens = [];
    let cur = "";
    let inQuotes = false;
    let escaped = false;
    let angleDepth = 0;
    for (let i = 0; i < input.length; i += 1) {
      const ch = input[i];
      if (escaped) {
        cur += ch;
        escaped = false;
        continue;
      }
      if (inQuotes && ch === "\\") {
        cur += ch;
        escaped = true;
        continue;
      }
      if (ch === '"') {
        inQuotes = !inQuotes;
        cur += ch;
        continue;
      }
      if (!inQuotes) {
        if (ch === "<") angleDepth += 1;
        else if (ch === ">" && angleDepth > 0) angleDepth -= 1;
        else if (angleDepth === 0 && (ch === "," || ch === ";")) {
          if (cur.trim()) tokens.push(cur.trim());
          cur = "";
          continue;
        }
      }
      cur += ch;
    }
    if (cur.trim()) tokens.push(cur.trim());
    return tokens;
  }

  function normalizeBareEmail(raw) {
    const cleaned = String(raw || "").replace(/[\u0000-\u001f\u007f]/g, " ").trim();
    if (!cleaned) return "";
    const emailRe = /^[^\s@<>",;:\\/()[\]]+@[^\s@<>",;:\\/()[\]]+\.[^\s@<>",;:\\/()[\]]+$/;
    for (const token of splitAddressTokens(cleaned)) {
      const angle = token.match(/<([^<>]+)>/);
      const candidate = (angle ? angle[1] : token).replace(/^["'\s]+|["'\s]+$/g, "").trim().toLowerCase();
      if (candidate && candidate.length <= 254 && emailRe.test(candidate)) return candidate;
    }
    return "";
  }

  function extractSenderAddress(email) {
    if (!email || typeof email !== "object") return "";
    if (host && typeof host.bareSenderAddress === "function") {
      const fromHost = normalizeBareEmail(host.bareSenderAddress(email));
      if (fromHost) return fromHost;
    }
    return normalizeBareEmail(email.fromAddress || email.from || "");
  }

  function extractRecipientAddress(email) {
    if (!email || typeof email !== "object") return "";
    if (email.toAddress) {
      const parsed = normalizeBareEmail(email.toAddress);
      if (parsed) return parsed;
    }
    const rawTo = email.to;
    if (Array.isArray(rawTo)) {
      for (const entry of rawTo) {
        const value = typeof entry === "string" ? entry : (entry?.address || entry?.email || "");
        const parsed = normalizeBareEmail(value);
        if (parsed) return parsed;
      }
      return "";
    }
    return normalizeBareEmail(rawTo || "");
  }

  function normalizeRuleSubject(raw) {
    const cleaned = String(raw || "")
      .replace(/[\u0000-\u001f\u007f]+/g, " ")
      .replace(/\s+/g, " ")
      .trim();
    if (!cleaned) return "";
    const stripped = cleaned.replace(/^(?:(?:re|fwd|fw)\s*:\s*)+/i, "").trim();
    return (stripped || cleaned).slice(0, 200);
  }

  function rulesBackend(account) {
    if (!account || typeof account !== "object") return "imap";
    const authKind = String(account.authKind || account.auth_kind || "").trim().toLowerCase();
    const profile = String(account.imapSmtpProfile || account.profile || account.platform || "").trim().toLowerCase();
    if (authKind === "oauth2" && (profile === "gmail" || profile === "google")) return "gmail";
    if (authKind === "oauth2" && (profile === "outlook" || profile === "microsoft" || profile === "graph")) return "microsoft";
    if (profile === "microsoft" || profile === "graph") return "microsoft";
    return "imap";
  }

  function supportsRemoteBatchApply(account, backend) {
    if (!account || typeof account !== "object") return false;
    const resolved = String(backend || rulesBackend(account) || "").trim().toLowerCase();
    const transport = String(account.mailTransport || account.mail_transport || "").trim().toLowerCase();
    if (resolved === "gmail") return transport === "gmail_api";
    if (resolved === "microsoft") return transport !== "" && transport !== "imap";
    return false;
  }

  function isBlockedSenderRule(rule) {
    return !!(rule && typeof rule === "object" && String(rule.kind || "").trim().toLowerCase() === "block_sender");
  }

  function hasPermanentDelete(rule) {
    if (!rule || typeof rule !== "object") return false;
    const actions = rule.actions && typeof rule.actions === "object" ? rule.actions : {};
    return rule.permanentDelete === true
      || rule.deletePermanently === true
      || rule.hardDelete === true
      || actions.permanentDelete === true
      || actions.deletePermanently === true
      || actions.hardDelete === true;
  }

  function createRuleEligibility(email, account) {
    if (isReaderWindow()) {
      return { allowed: false, reason: "Switch to the main window to create a rule.", sender: "", subject: "", to: "" };
    }
    if (!email || typeof email !== "object") {
      return { allowed: false, reason: "Select a message first.", sender: "", subject: "", to: "" };
    }
    if (email.isDraft) {
      return { allowed: false, reason: "Save or send this draft first.", sender: "", subject: "", to: "" };
    }
    if (email.outbox) {
      return { allowed: false, reason: "Not available for Outbox messages.", sender: "", subject: "", to: "" };
    }
    if (isLocalMessage(email) || !account || account.id === "__local__" || account.id === "local") {
      return { allowed: false, reason: "Connect an account to create rules.", sender: "", subject: "", to: "" };
    }
    const sender = extractSenderAddress(email);
    if (!sender) {
      return { allowed: false, reason: "No valid sender address.", sender: "", subject: "", to: "" };
    }
    return {
      allowed: true,
      reason: "",
      sender,
      subject: normalizeRuleSubject(email.subject || ""),
      to: extractRecipientAddress(email),
    };
  }

  function compactRulePayload(rule) {
    if (!rule || typeof rule !== "object") {
      throw new Error("Choose an inbox rule first.");
    }
    if (hasPermanentDelete(rule)) {
      throw new Error("Permanent delete is not allowed.");
    }
    const match = rule.match && typeof rule.match === "object" ? rule.match : {};
    const actions = rule.actions && typeof rule.actions === "object" ? rule.actions : {};
    const out = {
      name: String(rule.name || "").trim().slice(0, 200),
      enabled: rule.enabled !== false,
      match: {
        from: String(match.from || "").trim().slice(0, 200),
        to: String(match.to || "").trim().slice(0, 200),
        subject: String(match.subject || "").trim().slice(0, 200),
        text: String(match.text || "").trim().slice(0, 200),
        hasAttachment: match.hasAttachment === true ? true : match.hasAttachment === false ? false : null,
      },
      actions: {
        markRead: actions.markRead === true,
        star: actions.star === true,
        archive: actions.archive === true,
        trash: actions.trash === true,
        moveToId: String(actions.moveToId || "").trim().slice(0, 200),
        addLabelIds: Array.isArray(actions.addLabelIds)
          ? actions.addLabelIds.map(id => String(id || "").trim()).filter(Boolean).slice(0, 10)
          : [],
        stopProcessing: actions.stopProcessing !== false,
      },
    };
    const ruleId = String(rule.id || "").trim();
    if (ruleId) out.id = ruleId.slice(0, 200);
    return out;
  }

  function nextRequestId() {
    requestSeq += 1;
    return `ira-${requestSeq}`;
  }

  function makeCancelMeta(epoch) {
    const safeEpoch = Number.isInteger(epoch) && epoch >= 1 ? epoch : 1;
    return {
      surface: CANCEL_SURFACE,
      epoch: safeEpoch,
      requestId: nextRequestId(),
    };
  }

  function buildPreviewRequest({ accountId, rule, ruleId, batchLimit, cancel }) {
    const cleanAccountId = String(accountId || "").trim();
    if (!cleanAccountId) throw new Error("Choose a connected mailbox first.");
    if (hasPermanentDelete(rule)) {
      throw new Error("Permanent delete is not allowed.");
    }
    const boundedLimit = Math.min(MAX_BATCH_LIMIT, Math.max(1, Number(batchLimit) || MAX_BATCH_LIMIT));
    const cleanRuleId = String(ruleId || rule?.id || "").trim();
    const payload = {
      action: "preview_apply_rule",
      accountId: cleanAccountId,
      batchLimit: boundedLimit,
    };
    if (cleanRuleId) {
      payload.ruleId = cleanRuleId;
    } else {
      payload.rule = compactRulePayload(rule);
    }
    if (cancel && typeof cancel === "object") {
      payload.cancel = cancel;
    }
    const encodedSize = utf8ByteLength(JSON.stringify(payload));
    if (encodedSize >= MAX_PREVIEW_REQUEST_BYTES) {
      throw new Error("Rule preview request exceeded the safe payload limit.");
    }
    return payload;
  }

  function summarizeRule(rule) {
    if (host && typeof host.getInboxRuleSummary === "function") {
      const text = host.getInboxRuleSummary(rule);
      if (text) return text;
    }
    const match = rule?.match || {};
    const parts = [];
    if (match.from) parts.push("From " + match.from);
    if (match.to) parts.push("To " + match.to);
    if (match.subject) parts.push("Subject " + match.subject);
    if (match.text) parts.push("Text " + match.text);
    const name = String(rule?.name || "").trim();
    return name || parts.join(", ") || "Inbox rule";
  }

  function formatMatchDate(dateIso) {
    const raw = String(dateIso || "").trim();
    if (!raw) return "";
    const dt = new Date(raw);
    if (Number.isNaN(dt.getTime())) return raw.slice(0, 16);
    try {
      return dt.toLocaleDateString(undefined, { month: "short", day: "numeric" });
    } catch {
      return raw.slice(0, 10);
    }
  }

  function fireIngressCancel(nextEpoch) {
    if (!host || typeof host.call !== "function") return;
    const cancel = makeCancelMeta(nextEpoch);
    Promise.resolve(host.call("mail:listInboxRules", { accountId: "", cancel })).catch(() => {});
  }

  function isSessionCurrent(session) {
    if (!session || activeSession !== session) return false;
    if (session.token !== activeSessionToken) return false;
    if (getAccountGen() !== session.accountGen) return false;
    const currentRulesAcct = host?.getInboxRulesAccountId?.();
    if (currentRulesAcct && currentRulesAcct !== session.accountId) return false;
    return true;
  }

  // --- Prefill bar inside #inbox-rule-form ---

  function clearPrefill() {
    prefillState = null;
    const bar = el("inbox-rule-prefill-bar");
    if (!bar) return;
    bar.replaceChildren();
    bar.hidden = true;
  }

  function renderPrefillBar() {
    const bar = el("inbox-rule-prefill-bar");
    const d = doc();
    if (!bar || !d) return;
    bar.replaceChildren();
    if (!prefillState || !prefillState.sender) {
      bar.hidden = true;
      return;
    }
    bar.hidden = false;

    const head = d.createElement("div");
    head.className = "inbox-rule-prefill-head";

    const note = d.createElement("p");
    note.className = "inbox-rule-prefill-note";
    note.append("From ");
    const addrSpan = d.createElement("strong");
    addrSpan.className = "inbox-rule-bidi";
    addrSpan.textContent = prefillState.sender;
    note.appendChild(addrSpan);

    const dismiss = d.createElement("button");
    dismiss.type = "button";
    dismiss.className = "ghost inbox-rule-icon-btn";
    setButtonIconLabel(dismiss, closeIcon(13), "Dismiss");
    dismiss.addEventListener("click", () => clearPrefill());

    head.append(note, dismiss);
    bar.appendChild(head);

    if (prefillState.subject || prefillState.to) {
      const chips = d.createElement("div");
      chips.className = "inbox-rule-prefill-chips";

      if (prefillState.subject) {
        const subjectChip = d.createElement("button");
        subjectChip.type = "button";
        subjectChip.id = "inbox-rule-include-subject";
        subjectChip.className = "inbox-rule-chip";
        const subjectInput = el("inbox-rule-subject");
        const active = !!(subjectInput && subjectInput.value.trim() === prefillState.subject);
        subjectChip.setAttribute("aria-pressed", active ? "true" : "false");
        subjectChip.title = prefillState.subject;
        setButtonIconLabel(subjectChip, active ? checkIcon(13) : plusIcon(13), "Include subject");
        subjectChip.addEventListener("click", () => {
          const input = el("inbox-rule-subject");
          if (!input || !prefillState) return;
          const isCurrentlyApplied = input.value.trim() === prefillState.subject;
          input.value = isCurrentlyApplied ? "" : prefillState.subject;
          const nextActive = !isCurrentlyApplied;
          subjectChip.setAttribute("aria-pressed", nextActive ? "true" : "false");
          setButtonIconLabel(subjectChip, nextActive ? checkIcon(13) : plusIcon(13), "Include subject");
          if (typeof input.focus === "function") input.focus();
        });
        chips.appendChild(subjectChip);
      }

      if (prefillState.to) {
        const toChip = d.createElement("button");
        toChip.type = "button";
        toChip.id = "inbox-rule-include-to";
        toChip.className = "inbox-rule-chip";
        const toInput = el("inbox-rule-to");
        const active = !!(toInput && toInput.value.trim().toLowerCase() === prefillState.to);
        toChip.setAttribute("aria-pressed", active ? "true" : "false");
        toChip.title = prefillState.to;
        setButtonIconLabel(toChip, active ? checkIcon(13) : plusIcon(13), "Include To");
        toChip.addEventListener("click", () => {
          const input = el("inbox-rule-to");
          if (!input || !prefillState) return;
          const isCurrentlyApplied = input.value.trim().toLowerCase() === prefillState.to;
          input.value = isCurrentlyApplied ? "" : prefillState.to;
          const nextActive = !isCurrentlyApplied;
          toChip.setAttribute("aria-pressed", nextActive ? "true" : "false");
          setButtonIconLabel(toChip, nextActive ? checkIcon(13) : plusIcon(13), "Include To");
          if (typeof input.focus === "function") input.focus();
        });
        chips.appendChild(toChip);
      }

      bar.appendChild(chips);
    }
  }

  async function openCreateRuleFromMessage(email) {
    const account = findAccount(email?.accountId);
    const elig = createRuleEligibility(email, account);
    if (!elig.allowed || !account) {
      host?.showInboxRuleStatus?.(elig.reason || "Cannot create a rule from this message.", true);
      return false;
    }

    const startGen = getAccountGen();
    if (host?.getInboxRulesAccountId?.() !== account.id) {
      await host?.changeInboxRulesAccount?.(account.id);
      if (getAccountGen() !== startGen || host?.getInboxRulesAccountId?.() !== account.id) {
        return false;
      }
    } else {
      const st = host?.getInboxRulesState?.();
      const destMissing = Array.isArray(st?.destinations) && st.destinations.length > 0
        && (el("inbox-rule-label")?.options?.length || 0) <= 1
        && (el("inbox-rule-move")?.options?.length || 0) <= 1;
      const loaded = !!(st && st.accountId === account.id && st.api && !st.loading && !destMissing);
      if (!loaded) {
        host?.clearInboxRuleForm?.();
        await host?.loadInboxRules?.();
        if (getAccountGen() !== startGen || host?.getInboxRulesAccountId?.() !== account.id) {
          return false;
        }
      }
    }

    if (host?.state?.view !== "brain") host?.openBrain?.("rules", { skipRulesLoad: true });
    else host?.showBrainPane?.("rules", { skipRulesLoad: true });

    host?.clearInboxRuleForm?.();

    const fromInput = el("inbox-rule-from");
    if (fromInput) fromInput.value = elig.sender;

    prefillState = {
      accountId: account.id,
      sender: elig.sender,
      subject: elig.subject,
      to: elig.to,
    };
    renderPrefillBar();

    const form = el("inbox-rule-form");
    if (form && typeof form.scrollIntoView === "function") {
      form.scrollIntoView({ block: "nearest" });
    }
    if (fromInput && typeof fromInput.focus === "function") fromInput.focus();
    return true;
  }

  // --- Post-save prompt & generic IMAP guidance ---

  function clearPostSavePrompt() {
    postSaveState = null;
    const banner = el("inbox-rule-post-save");
    if (!banner) return;
    banner.replaceChildren();
    banner.classList.remove("is-guidance");
    banner.hidden = true;
  }

  function renderPostSavePrompt() {
    const banner = el("inbox-rule-post-save");
    const d = doc();
    if (!banner || !d) return;
    banner.replaceChildren();
    banner.classList.remove("is-guidance");
    if (!postSaveState || !postSaveState.account) {
      banner.hidden = true;
      return;
    }

    banner.hidden = false;
    const copy = d.createElement("p");
    copy.className = "inbox-rule-post-save-copy";

    const actions = d.createElement("div");
    actions.className = "inbox-rule-post-save-actions";

    if (postSaveState.canApply) {
      copy.append("Rule saved: ");
      const sum = d.createElement("span");
      sum.className = "inbox-rule-bidi";
      sum.textContent = summarizeRule(postSaveState.rule);
      copy.appendChild(sum);
      copy.append(".");

      const applyBtn = d.createElement("button");
      applyBtn.type = "button";
      applyBtn.id = "inbox-rule-post-save-apply";
      applyBtn.className = "primary inbox-rule-icon-btn";
      setButtonIconLabel(applyBtn, filterIcon(14), "Apply to downloaded Inbox…");
      applyBtn.setAttribute("aria-haspopup", "dialog");
      applyBtn.addEventListener("click", () => {
        const current = postSaveState;
        if (!current) return;
        openApplyDialog({
          account: current.account,
          backend: current.backend,
          rule: current.rule,
          opener: applyBtn,
        }).catch(() => {});
      });
      actions.appendChild(applyBtn);
    } else {
      banner.classList.add("is-guidance");
      copy.textContent = IMAP_GUIDANCE_MESSAGE;
    }

    const dismiss = d.createElement("button");
    dismiss.type = "button";
    dismiss.className = "ghost inbox-rule-icon-btn";
    setButtonIconLabel(dismiss, closeIcon(13), "Dismiss");
    dismiss.addEventListener("click", () => clearPostSavePrompt());
    actions.appendChild(dismiss);

    banner.append(copy, actions);
  }

  function notifyRuleSaved({ account, backend, rule } = {}) {
    clearPrefill();
    if (!account || !rule || isBlockedSenderRule(rule)) {
      clearPostSavePrompt();
      return;
    }
    postSaveState = {
      accountId: account.id,
      account,
      backend: backend || rulesBackend(account),
      rule,
      canApply: supportsRemoteBatchApply(account, backend),
    };
    renderPostSavePrompt();
  }

  function syncPanelState({ account, state } = {}) {
    const guidance = el("inbox-rules-apply-guidance");
    if (guidance) {
      const showGuidance = !!(account && state && state.api && !supportsRemoteBatchApply(account, state.backend));
      guidance.hidden = !showGuidance;
      guidance.textContent = showGuidance ? IMAP_GUIDANCE_MESSAGE : "";
    }
    if (postSaveState) {
      if (!account || postSaveState.accountId !== account.id) {
        clearPostSavePrompt();
      } else if (state && state.api && !state.loading && Array.isArray(state.rules)) {
        const savedId = String(postSaveState.rule?.id || "").trim();
        if (savedId && !state.rules.some(row => row && String(row.id || "").trim() === savedId)) {
          clearPostSavePrompt();
        }
      }
    }
    if (prefillState && (!account || prefillState.accountId !== account.id)) {
      clearPrefill();
    }
  }

  function decorateRuleRow(line, row, { account, backend, isBlockedRule } = {}) {
    const d = doc();
    if (!line || !row || !d) return false;
    if (isBlockedRule || isBlockedSenderRule(row) || row.unsupported) return false;
    if (!supportsRemoteBatchApply(account, backend)) return false;

    const btn = d.createElement("button");
    btn.type = "button";
    btn.className = "ghost inbox-rule-apply-btn inbox-rule-icon-btn";
    setButtonIconLabel(btn, filterIcon(14), "Apply to downloaded Inbox…");
    btn.setAttribute("aria-haspopup", "dialog");
    btn.setAttribute("aria-label", "Apply " + summarizeRule(row) + " to downloaded Inbox");
    btn.addEventListener("click", () => {
      openApplyDialog({ account, backend, rule: row, opener: btn }).catch(() => {});
    });
    line.appendChild(btn);
    return true;
  }

  function appendOrganizeActions(menu, email, context, helpers) {
    if (!menu || !email || !helpers || typeof helpers.appendMenuAction !== "function") return;
    if (isReaderWindow()) return;
    const account = findAccount(email.accountId);
    const elig = createRuleEligibility(email, account);
    helpers.appendMenuAction(
      menu,
      "Create rule from message…",
      context.run(rows => openCreateRuleFromMessage(rows[0])),
      elig.allowed ? "" : elig.reason
    );
  }

  // --- Review & Apply Modal Dialog ---

  function paintApplyDialog() {
    const d = doc();
    const dialog = el("inbox-rule-apply-dialog");
    if (!d || !dialog) return;

    const accountBadge = el("inbox-rule-apply-account");
    const ruleSummary = el("inbox-rule-apply-rule-summary");
    const capNote = el("inbox-rule-apply-cap-note");
    const statusEl = el("inbox-rule-apply-status");
    const progressWrap = el("inbox-rule-apply-progress-wrap");
    const progressEl = el("inbox-rule-apply-progress");
    const matchesBox = el("inbox-rule-apply-matches");
    const confirmBtn = el("inbox-rule-apply-confirm");
    const stopBtn = el("inbox-rule-apply-stop");
    const cancelBtn = el("inbox-rule-apply-cancel");

    const session = activeSession;
    if (!session) {
      if (statusEl) {
        statusEl.textContent = "";
        statusEl.classList.remove("error");
      }
      if (matchesBox) {
        matchesBox.classList.remove("is-loading");
        matchesBox.setAttribute("aria-busy", "false");
        matchesBox.replaceChildren();
      }
      return;
    }

    if (accountBadge) accountBadge.textContent = accountDisplayLabel(session.account);
    if (ruleSummary) ruleSummary.textContent = summarizeRule(session.rule);

    if (statusEl) {
      statusEl.textContent = session.statusText || "";
      statusEl.classList.toggle("error", !!session.statusError);
    }

    const showProgress = session.phase === "applying" || (session.phase === "done" && session.totalSelected > 0);
    if (progressWrap) progressWrap.hidden = !showProgress;
    if (progressEl && showProgress) {
      progressEl.max = Math.max(1, session.totalSelected);
      progressEl.value = Math.min(session.totalSelected, session.appliedCount + session.skippedCount);
    }

    const preview = session.preview;
    const matches = Array.isArray(preview?.matches) ? preview.matches : [];
    const showCap = !!(preview && (preview.capped || preview.truncated || Number(preview.totalMatched || 0) > matches.length));
    if (capNote) {
      capNote.hidden = !showCap;
      if (showCap) {
        const total = Number(preview.totalMatched || matches.length);
        const limit = Number(preview.batchLimit || MAX_BATCH_LIMIT);
        capNote.textContent =
          `Showing first ${matches.length} of ${total} matches (${limit} per batch). Run again for the rest.`;
      } else {
        capNote.textContent = "";
      }
    }

    if (matchesBox) {
      const isPreviewing = session.phase === "previewing";
      matchesBox.classList.toggle("is-loading", isPreviewing);
      matchesBox.setAttribute("aria-busy", isPreviewing ? "true" : "false");
      matchesBox.replaceChildren();
      if (isPreviewing) {
        const pending = d.createElement("div");
        pending.className = "body-pending inbox-rule-apply-pending";
        pending.setAttribute("role", "status");
        const spin = d.createElement("div");
        spin.className = "page-busy-spin";
        spin.setAttribute("aria-hidden", "true");
        const p = d.createElement("p");
        p.className = "body-pending-label";
        p.textContent = "Scanning Inbox…";
        pending.append(spin, p);
        matchesBox.appendChild(pending);
      } else if (session.phase === "error") {
        const p = d.createElement("p");
        p.className = "inbox-rule-apply-empty";
        p.textContent = "Could not load preview.";
        matchesBox.appendChild(p);
      } else if (!matches.length) {
        const p = d.createElement("p");
        p.className = "inbox-rule-apply-empty";
        p.textContent = "No matching Inbox messages.";
        matchesBox.appendChild(p);
      } else {
        const ul = d.createElement("ul");
        ul.className = "inbox-rule-apply-list";
        for (const msg of matches) {
          const li = d.createElement("li");
          li.className = "inbox-rule-apply-row";

          const top = d.createElement("div");
          top.className = "inbox-rule-apply-row-top";

          const from = d.createElement("span");
          from.className = "inbox-rule-apply-from";
          from.textContent = String(msg?.from || "(Unknown sender)");

          const date = d.createElement("span");
          date.className = "inbox-rule-apply-date";
          date.textContent = formatMatchDate(msg?.dateIso || "");

          top.append(from, date);
          li.appendChild(top);

          const subj = d.createElement("span");
          subj.className = "inbox-rule-apply-subject";
          subj.textContent = String(msg?.subject || "(No subject)");
          li.appendChild(subj);

          if (msg?.unread || msg?.starred || msg?.hasAttachments) {
            const tags = d.createElement("div");
            tags.className = "inbox-rule-apply-tags";
            if (msg.unread) {
              const t = d.createElement("span");
              t.className = "inbox-rule-apply-tag";
              t.textContent = "Unread";
              tags.appendChild(t);
            }
            if (msg.starred) {
              const t = d.createElement("span");
              t.className = "inbox-rule-apply-tag";
              t.textContent = "Starred";
              tags.appendChild(t);
            }
            if (msg.hasAttachments) {
              const t = d.createElement("span");
              t.className = "inbox-rule-apply-tag";
              t.textContent = "Attachment";
              tags.appendChild(t);
            }
            li.appendChild(tags);
          }

          ul.appendChild(li);
        }
        matchesBox.appendChild(ul);
      }
    }

    if (confirmBtn) {
      const canConfirm = session.phase === "ready" && matches.length > 0;
      confirmBtn.hidden = session.phase === "applying" || session.phase === "done";
      confirmBtn.disabled = !canConfirm;
      confirmBtn.classList.add("inbox-rule-icon-btn");
      const count = matches.length;
      setButtonIconLabel(
        confirmBtn,
        checkIcon(14),
        count === 1 ? "Apply to 1 message" : `Apply to ${count} messages`
      );
    }

    if (stopBtn) {
      stopBtn.hidden = session.phase !== "applying";
      stopBtn.disabled = session.phase !== "applying" || session.stopRequested;
      stopBtn.classList.add("inbox-rule-icon-btn");
      setButtonIconLabel(stopBtn, closeIcon(14), session.stopRequested ? "Stopping…" : "Stop");
    }

    if (cancelBtn) {
      cancelBtn.hidden = session.phase === "applying";
      cancelBtn.disabled = session.phase === "applying";
      cancelBtn.textContent = session.phase === "done" ? "Close" : "Cancel";
    }
  }

  function restoreOpenerFocus(opener) {
    if (opener && opener.isConnected && typeof opener.focus === "function") {
      try {
        opener.focus();
      } catch {
        // Ignore focus restoration errors in detached test environments.
      }
    }
  }

  function closeApplyDialog({ silent = false } = {}) {
    const prev = activeSession;
    const wasInFlight = !!(prev && (prev.phase === "previewing" || prev.phase === "applying"));
    activeSessionToken += 1;
    if (wasInFlight) {
      cancelEpoch += 1;
      fireIngressCancel(cancelEpoch);
    }
    activeSession = null;

    const dialog = el("inbox-rule-apply-dialog");
    if (dialog && dialog.open) {
      if (host && typeof host.closeDialog === "function") host.closeDialog("inbox-rule-apply-dialog");
      else if (typeof dialog.close === "function") dialog.close();
    }
    if (!silent && prev?.opener) {
      restoreOpenerFocus(prev.opener);
    }
  }

  function handleAccountContextChange() {
    clearPrefill();
    clearPostSavePrompt();
    if (activeSession) {
      closeApplyDialog({ silent: true });
    }
  }

  async function openApplyDialog({ account, backend, rule, opener } = {}) {
    if (!account || !rule) return false;
    if (isBlockedSenderRule(rule)) {
      host?.showInboxRuleStatus?.("Manage blocked senders in Email Brain → Blocked Senders.", true);
      return false;
    }
    if (hasPermanentDelete(rule)) {
      host?.showInboxRuleStatus?.("Permanent delete is not allowed.", true);
      return false;
    }
    const resolvedBackend = backend || rulesBackend(account);
    if (!supportsRemoteBatchApply(account, resolvedBackend)) {
      host?.showInboxRuleStatus?.(IMAP_GUIDANCE_MESSAGE, false);
      return false;
    }

    const openerEl = opener || doc()?.activeElement || null;
    activeSessionToken += 1;
    cancelEpoch += 1;
    const session = {
      token: activeSessionToken,
      accountId: account.id,
      account,
      backend: resolvedBackend,
      rule,
      ruleId: String(rule.id || "").trim(),
      accountGen: getAccountGen(),
      phase: "previewing",
      preview: null,
      stopRequested: false,
      runEpoch: 0,
      appliedCount: 0,
      skippedCount: 0,
      totalSelected: 0,
      statusText: "Scanning Inbox…",
      statusError: false,
      opener: openerEl,
    };
    activeSession = session;

    const dialog = el("inbox-rule-apply-dialog");
    paintApplyDialog();
    if (host && typeof host.openDialog === "function") {
      host.openDialog("inbox-rule-apply-dialog");
    } else if (dialog && !dialog.open && typeof dialog.showModal === "function") {
      dialog.showModal();
    }

    try {
      const payload = buildPreviewRequest({
        accountId: account.id,
        rule,
        ruleId: session.ruleId,
        batchLimit: MAX_BATCH_LIMIT,
        cancel: makeCancelMeta(cancelEpoch),
      });
      const res = await host.call("mail:listInboxRules", payload);
      if (!isSessionCurrent(session)) return false;
      if (res && res.cancelled) {
        session.phase = "error";
        session.statusText = "Preview cancelled.";
        session.statusError = false;
        paintApplyDialog();
        return false;
      }
      session.preview = res || { matches: [], scannedCount: 0, totalMatched: 0, returnedCount: 0, readOnly: true };
      const matches = Array.isArray(session.preview.matches) ? session.preview.matches : [];
      const scanned = Number(session.preview.scannedCount || 0);
      const totalMatched = Number(session.preview.totalMatched ?? matches.length);
      session.phase = "ready";
      session.statusError = false;
      session.statusText = matches.length
        ? `${totalMatched} ${totalMatched === 1 ? "match" : "matches"} in Inbox (${scanned} scanned).`
        : `No Inbox matches (${scanned} scanned).`;
      paintApplyDialog();
      const focusTarget = matches.length ? el("inbox-rule-apply-confirm") : el("inbox-rule-apply-cancel");
      if (focusTarget && typeof focusTarget.focus === "function") focusTarget.focus();
      return true;
    } catch (error) {
      if (!isSessionCurrent(session)) return false;
      session.phase = "error";
      session.statusError = true;
      session.statusText = error instanceof Error ? error.message : String(error);
      paintApplyDialog();
      return false;
    }
  }

  function requestStopApply() {
    const session = activeSession;
    if (!session || session.phase !== "applying" || session.stopRequested) return false;
    session.stopRequested = true;
    cancelEpoch += 1;
    session.statusText = `Stopping… (${session.appliedCount} applied)`;
    session.statusError = false;
    paintApplyDialog();
    fireIngressCancel(cancelEpoch);
    return true;
  }

  async function confirmApplyDialog() {
    const session = activeSession;
    if (!session || !isSessionCurrent(session) || session.phase !== "ready") return false;
    if (hasPermanentDelete(session.rule)) {
      session.statusError = true;
      session.statusText = "Permanent delete is not allowed.";
      paintApplyDialog();
      return false;
    }

    const matches = Array.isArray(session.preview?.matches) ? session.preview.matches : [];
    const emailIds = matches
      .map(row => String(row?.id || "").trim())
      .filter(Boolean)
      .slice(0, MAX_BATCH_LIMIT);
    if (!emailIds.length) return false;

    session.phase = "applying";
    session.stopRequested = false;
    session.totalSelected = emailIds.length;
    session.appliedCount = 0;
    session.skippedCount = 0;
    cancelEpoch += 1;
    session.runEpoch = cancelEpoch;
    session.statusError = false;
    session.statusText = `Applying… 0 of ${emailIds.length}`;
    paintApplyDialog();

    const stopBtn = el("inbox-rule-apply-stop");
    if (stopBtn && typeof stopBtn.focus === "function") stopBtn.focus();

    let wasCancelled = false;
    let abortError = null;

    for (let offset = 0; offset < emailIds.length; offset += CHUNK_SIZE) {
      if (!isSessionCurrent(session)) return false;
      if (session.stopRequested) {
        wasCancelled = true;
        break;
      }
      const chunk = emailIds.slice(offset, offset + CHUNK_SIZE);
      const chunkPayload = {
        action: "apply_rule_to_inbox",
        accountId: session.accountId,
        confirmed: true,
        batchLimit: chunk.length,
        emailIds: chunk,
        cancel: makeCancelMeta(session.runEpoch),
      };
      if (session.ruleId) {
        chunkPayload.ruleId = session.ruleId;
      } else {
        chunkPayload.rule = compactRulePayload(session.rule);
      }

      try {
        const res = await host.call("mail:saveInboxRule", chunkPayload);
        if (!isSessionCurrent(session)) return false;
        session.appliedCount += Number(res?.appliedCount || 0);
        session.skippedCount += Number(res?.skippedCount || 0);
        const processed = Math.min(emailIds.length, session.appliedCount + session.skippedCount);
        session.statusText = session.stopRequested
          ? `Stopping… (${session.appliedCount} applied)`
          : `Applying… ${processed} of ${emailIds.length}`;
        paintApplyDialog();
        if (res?.cancelled || session.stopRequested) {
          wasCancelled = true;
          break;
        }
      } catch (error) {
        if (!isSessionCurrent(session)) return false;
        abortError = error;
        break;
      }
    }

    if (!isSessionCurrent(session)) return false;
    const remaining = Math.max(0, emailIds.length - session.appliedCount - session.skippedCount);
    session.phase = "done";

    if (session.stopRequested || wasCancelled) {
      session.statusError = false;
      session.statusText = `Applied ${session.appliedCount}, ${remaining} remaining (stopped)`;
    } else if (abortError) {
      session.statusError = true;
      const msg = abortError instanceof Error ? abortError.message : String(abortError);
      session.statusText = `Applied ${session.appliedCount}, ${remaining} remaining (${msg})`;
    } else {
      session.statusError = false;
      session.statusText = session.skippedCount > 0
        ? `Applied ${session.appliedCount} ${session.appliedCount === 1 ? "message" : "messages"}, ${session.skippedCount} skipped.`
        : `Applied ${session.appliedCount} ${session.appliedCount === 1 ? "message" : "messages"}.`;
    }

    paintApplyDialog();

    try {
      if (isSessionCurrent(session)) {
        await host?.loadList?.(false);
        if (isSessionCurrent(session)) {
          host?.renderReader?.(false);
        }
      }
    } catch {
      // Keep settled batch summary visible even if background list refresh fails.
    }

    const cancelBtn = el("inbox-rule-apply-cancel");
    if (isSessionCurrent(session) && cancelBtn && typeof cancelBtn.focus === "function") {
      cancelBtn.focus();
    }
    return true;
  }

  function wireDialogEvents() {
    const dialog = el("inbox-rule-apply-dialog");
    if (!dialog || wiredDialogs.has(dialog)) return;
    wiredDialogs.add(dialog);

    dialog.addEventListener("keydown", (event) => {
      if (event.key !== "Escape") return;
      if (event.isComposing || event.keyCode === 229) return;
      event.preventDefault();
      event.stopImmediatePropagation?.();
      if (activeSession?.phase === "applying") {
        requestStopApply();
      } else {
        closeApplyDialog();
      }
    }, true);

    dialog.addEventListener("cancel", (event) => {
      event.preventDefault();
      event.stopImmediatePropagation?.();
      if (activeSession?.phase === "applying") {
        requestStopApply();
      } else {
        closeApplyDialog();
      }
    }, true);

    dialog.addEventListener("close", () => {
      if (dialog.open) return;
      const prev = activeSession;
      if (prev) {
        const wasInFlight = prev.phase === "previewing" || prev.phase === "applying";
        activeSessionToken += 1;
        if (wasInFlight) {
          cancelEpoch += 1;
          fireIngressCancel(cancelEpoch);
        }
        activeSession = null;
        if (prev.opener) restoreOpenerFocus(prev.opener);
      }
    });

    el("inbox-rule-apply-confirm")?.addEventListener("click", () => {
      confirmApplyDialog().catch(() => {});
    });

    el("inbox-rule-apply-stop")?.addEventListener("click", () => {
      requestStopApply();
    });

    el("inbox-rule-apply-cancel")?.addEventListener("click", () => {
      if (activeSession?.phase === "applying") {
        requestStopApply();
      } else {
        closeApplyDialog();
      }
    });
  }

  function wire(bridge) {
    host = bridge || host;
    if (wired) return;
    wired = true;
    wireDialogEvents();
  }

  function resetForTests() {
    activeSessionToken += 1;
    cancelEpoch = 0;
    requestSeq = 0;
    activeSession = null;
    prefillState = null;
    postSaveState = null;
    wired = false;
  }

  return {
    CANCEL_SURFACE,
    MAX_BATCH_LIMIT,
    CHUNK_SIZE,
    MAX_PREVIEW_REQUEST_BYTES,
    IMAP_GUIDANCE_MESSAGE,
    normalizeBareEmail,
    extractSenderAddress,
    extractRecipientAddress,
    normalizeRuleSubject,
    rulesBackend,
    supportsRemoteBatchApply,
    isBlockedSenderRule,
    hasPermanentDelete,
    createRuleEligibility,
    compactRulePayload,
    buildPreviewRequest,
    appendOrganizeActions,
    openCreateRuleFromMessage,
    decorateRuleRow,
    syncPanelState,
    notifyRuleSaved,
    clearPrefill,
    clearPostSavePrompt,
    handleAccountContextChange,
    openApplyDialog,
    confirmApplyDialog,
    requestStopApply,
    closeApplyDialog,
    wire,
    resetForTests,
  };
});

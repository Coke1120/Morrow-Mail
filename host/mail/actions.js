"use strict";

const crypto = require("crypto");
const db = require("./db");
const remote = require("./remote");
const virtuals = require("./virtual-folders");
const { isGmail } = require("./gmail-policy");
const { gate: updateGate } = require("../update-quiescence");

// A thrown command that already entered STORE or MOVE may have landed.
// Revert only when issued is still false. Flag sync preserves pending/unknown writes.
const HINTS = {
  star: "The star stays on this device. Click the star again to retry.",
  read: "The read state stays on this device. Set it again to retry.",
  remove: "The message stays where you moved it. Undo is unavailable until the server confirms the move.",
  undo: "Restore outcome is unknown. Refresh before retrying.",
};

let hooks = {
  exclusive(accountId, fn) { return fn(); },
  secretFor() { return Promise.reject(new Error("Mail actions are not installed.")); },
  emitAccounts() {},
};

const drains = new Map();
const scheduled = new Set();
const batchStopped = new Set();
// Bot writes require a live, private authorization closure. Only the marker is
// journaled; interrupted work cannot regain authority after an app restart.
const botAuthorizers = new Map();
const settledLog = [];
let settledCursor = 0;
let clock = 0;

function install(next) {
  hooks = next;
}

function resetForTests() {
  batchStopped.clear();
  botAuthorizers.clear();
  scheduled.clear();
  settledLog.length = 0;
  settledCursor = 0;
}

function fail(code, message) {
  return { success: false, error: { code, message, status: 0, retryable: false } };
}

function ok(data) {
  return { success: true, data };
}

function newId(prefix) {
  return `${prefix}-${crypto.randomBytes(6).toString("hex")}`;
}

function parse(json, fallback) {
  try { return JSON.parse(json); } catch { return fallback; }
}

function priorOf(row) {
  return {
    folderPath: row.folder_path,
    uid: Number(row.uid) || 0,
    uidValidity: Number(row.uid_validity) || 0,
    unread: row.unread ? 1 : 0,
    starred: row.starred ? 1 : 0,
    isDraft: row.is_draft ? 1 : 0,
  };
}

function sourceOf(row) {
  return { folderPath: row.folder_path, uid: Number(row.uid) || 0, uidValidity: Number(row.uid_validity) || 0, confirmed: true };
}

function displayOf(row) {
  if (!row) return null;
  return {
    isStarred: row.starred === 1,
    unread: row.unread === 1,
    isRead: row.unread !== 1,
    folderId: row.folder_path,
  };
}

function outcomeOf(action, status, error, opId, destination) {
  const row = db.messageById(action.message_id);
  const intent = parse(action.intent_json, {});
  return {
    id: action.message_id,
    actionId: action.id,
    generation: action.generation,
    status,
    kind: intent.kind || "",
    ...(intent.kind === "read" ? { readUndoable: status === "completed" && changesUnreadToRead(action, intent) } : {}),
    ...(status === "completed" && destination && intent.rememberMoveDestination === true
      && parse(action.source_json, {}).folderPath !== destination.folderPath
      ? { moveDestination: { accountId: action.account_id, id: destination.folderPath } } : {}),
    error: error || undefined,
    opId: opId || undefined,
    retryOpId: intent.kind === "undo" && (status === "failed" || status === "not_attempted")
      && db.readOp(intent.opId)?.moves?.length ? intent.opId : undefined,
    projection: displayOf(row),
  };
}

function changesUnreadToRead(action, intent = parse(action.intent_json, {})) {
  return intent.kind === "read" && intent.unread === 0 && parse(action.prior_json, {}).unread === 1;
}

function matches(prior, intent) {
  if (intent.kind === "star") return prior.starred === intent.starred;
  if (intent.kind === "read") return prior.unread === intent.unread;
  if (intent.kind === "remove" && !intent.permanent) return prior.folderPath === intent.destPath;
  return false;
}

function project(messageId, intent, priorRow) {
  if (intent.kind === "star") db.updateMessage(messageId, { starred: intent.starred });
  else if (intent.kind === "read") db.updateMessage(messageId, { unread: intent.unread });
  else if (intent.kind === "remove" && intent.permanent) db.deleteMessage(messageId);
  else if (intent.kind === "remove") {
    db.updateMessage(messageId, {
      folder_path: intent.destPath,
      is_draft: intent.destWell === "drafts" ? 1 : 0,
    });
  }
  return priorRow;
}

function writePrior(action) {
  const prior = parse(action.prior_json, null);
  const intent = parse(action.intent_json, {});
  if (intent.kind === "remove" && intent.permanent) {
    const saved = parse(action.prior_row_json, null);
    if (saved && !db.messageById(action.message_id)) restoreRow(saved);
    return;
  }
  if (!prior || intent.kind === "undo") return;
  if (intent.kind === "read" || intent.kind === "star") {
    const key = intent.kind === "read" ? "unread" : "starred";
    db.updateMessage(action.message_id, { [key]: prior[key] });
    return;
  }
  db.updateMessage(action.message_id, {
    folder_path: prior.folderPath,
    uid: prior.uid,
    uid_validity: prior.uidValidity,
    is_draft: prior.isDraft,
  });
}

function restoreRow(row) {
  db.insertMessage({
    id: row.id,
    accountId: row.account_id,
    folderPath: row.folder_path,
    uid: row.uid,
    uidValidity: row.uid_validity,
    threadId: row.thread_id,
    rfcMessageId: row.rfc_message_id,
    inReplyTo: row.in_reply_to,
    subject: row.subject,
    snippet: row.snippet,
    from: row.from_addr,
    fromAddress: row.from_address,
    fromDisplayName: row.from_display_name,
    to: parse(row.to_json, []),
    cc: parse(row.cc_json, []),
    bcc: parse(row.bcc_json, []),
    date: row.date_iso,
    listSortTs: row.list_sort_ts,
    unread: row.unread === 1,
    starred: row.starred === 1,
    isDraft: row.is_draft === 1,
    hasAttachments: row.has_attachments === 1,
    htmlBody: row.html_body,
    textBody: row.text_body,
    attachments: parse(row.attachments_json, []),
    bodyComplete: row.body_complete === 1,
    draftPending: row.draft_pending === 1,
    recipientHeaders: parse(row.recipient_headers_json, {}),
    listUnsubscribe: parse(row.list_unsubscribe_json, null),
  });
}

function rememberMove(action, dest) {
  const prior = parse(action.prior_json, {});
  const source = parse(action.source_json, {});
  const id = newId("op");
  db.saveOp(id, {
    moves: [{
      id: action.message_id,
      accountId: action.account_id,
      folderPath: source.folderPath,
      uid: source.uid,
      uidValidity: source.uidValidity,
      isDraft: prior.isDraft ? 1 : 0,
      destination: { folderPath: dest.folderPath, uid: dest.uid, uidValidity: dest.uidValidity },
      ...(dest.providerUndo ? { providerUndo: dest.providerUndo } : {}),
    }],
  });
  return id;
}

function newerPending(action) {
  const kind = parse(action.intent_json, {}).kind;
  if (kind !== "read" && kind !== "star") return false;
  return db.mailActionsForMessage(action.message_id).some((row) =>
    row.id !== action.id && row.generation > action.generation && parse(row.intent_json, {}).kind === kind
      && (row.phase === "accepted" || row.phase === "publishing"));
}

function assertIdentityReady(messageId) {
  const target = db.messageById(messageId);
  const account = target && db.accountById(target.account_id);
  const related = account?.mail_transport === "gmail_api" && target.gmail_id ? db.gmailCopies(account.id, target.gmail_id)
    : account?.mail_transport === "gmail_api" && target.rfc_message_id ? db.gmailLegacy(account.id, target.rfc_message_id) : [];
  const ids = [...new Set([messageId, ...related.map(row => row.id)])];
  const pending = ids.flatMap(id => db.mailActionsForMessage(id)).find((row) => {
    const kind = parse(row.intent_json, {}).kind;
    return (kind === "remove" || kind === "undo") &&
      (row.phase === "accepted" || row.phase === "publishing" || row.receipt === "unknown" || row.receipt === "superseded");
  });
  if (!pending) return;
  const error = new Error(pending.phase === "closed"
    ? "The previous move or delete was not confirmed. Refresh the source and destination folders and select a confirmed server copy before acting again."
    : "This message is moving or being deleted. Wait for server confirmation, then try again.");
  error.code = "message_moving";
  error.operationIssued = false;
  throw error;
}

function applyClose(action, receipt, error, dest, skipWrite) {
  botAuthorizers.delete(action.id);
  const intent = parse(action.intent_json, {});
  // A definitely unissued Undo can be retried; completed/uncertain Undo cannot.
  if (intent.kind === "undo" && (receipt === "completed" || receipt === "unknown")) db.saveOp(intent.opId, { moves: [] });
  let opId = null;
  if (!skipWrite && (receipt === "failed" || receipt === "not_attempted")) {
    if (intent.kind !== "undo") writePrior(action);
  } else if (!skipWrite && receipt === "completed" && intent.kind === "remove" && !intent.permanent && dest) {
    if (dest.uid) {
      const clash = db.messageByUid(action.account_id, dest.folderPath, dest.uid, dest.uidValidity);
      if (clash && clash.id !== action.message_id) db.deleteMessage(clash.id);
      db.updateMessage(action.message_id, {
        folder_path: dest.folderPath,
        uid: dest.uid,
        uid_validity: dest.uidValidity,
      });
    }
    if (dest.undoable !== false) opId = rememberMove(action, dest);
  } else if (!skipWrite && receipt === "completed" && intent.kind === "undo" && dest) {
    const clash = db.accountById(action.account_id)?.mail_transport === "gmail_api" && dest.uid && db.messageByUid(action.account_id, dest.folderPath, dest.uid, dest.uidValidity);
    if (clash && clash.id !== action.message_id) db.deleteMessage(clash.id);
    db.updateMessage(action.message_id, {
      folder_path: dest.folderPath,
      uid: dest.uid,
      uid_validity: dest.uidValidity,
      is_draft: dest.isDraft ? 1 : 0,
    });
  }
  db.updateMailAction(action.id, {
    phase: "closed",
    receipt,
    error: error || null,
    undo_op_id: opId,
  });
  if (receipt === "completed" && dest?.gmailMessage && Array.isArray(dest.gmailPaths)) {
    try {
      db.applyGmailMessage(action.account_id, dest.gmailPaths, dest.gmailMessage);
      db.pruneGmailCopies(action.account_id, dest.gmailMessage.providerId, dest.gmailPaths);
    } catch {
      error = "Gmail confirmed this change, but the local copies could not be refreshed. Refresh before acting again.";
      db.updateMailAction(action.id, { error });
    }
  }
  const stored = db.mailActionById(action.id);
  return outcomeOf(stored, receipt, error, opId, dest);
}

function emit(outcomes) {
  if (!outcomes.length) return;
  if (outcomes.some((row) => row.kind === "remove")) {
    try { require("../agent").settleFilingOutcomes(outcomes); } catch { }
  }
  settledLog.push(...outcomes);
  const opIds = [...new Set(outcomes.flatMap((row) => row.retryOpId ? [row.retryOpId] : row.status === "completed" && row.opId ? [row.opId] : []))];
  hooks.emitAccounts();
  hooks.broadcast("mail:actionsSettled", { outcomes, opIds });
}

function schedule(accountId) {
  if (!accountId || scheduled.has(accountId)) return;
  scheduled.add(accountId);
  setTimeout(() => {
    scheduled.delete(accountId);
    const run = publishAccount(accountId);
    if (run && run.catch) run.catch(() => {});
  }, 0);
}

function publishAccount(accountId) {
  if (drains.has(accountId)) return drains.get(accountId);
  const run = hooks.exclusive(accountId, async () => {
    const produced = [];
    while (true) {
      const rows = db.acceptedMailActions(accountId);
      if (!rows.length) break;
      for (const row of rows) {
        produced.push(await publishOne(row));
      }
    }
    emit(produced.filter((row) => row && row.status !== "superseded"));
  });
  const tracked = run.catch(() => {});
  drains.set(accountId, tracked);
  tracked.finally(() => {
    if (drains.get(accountId) === tracked) drains.delete(accountId);
    try {
      if (db.acceptedMailActions(accountId).length) schedule(accountId);
    } catch { /* the mailbox file may already be closed */ }
  });
  return tracked;
}

async function publishOne(row) {
  if (parse(row.intent_json, {}).botAction) {
    if (updateGate.closed) return applyClose(row, "not_attempted", "An update is preparing to restart. This bot change was not submitted.", null);
    return updateGate.run(() => publishOneAdmitted(row));
  }
  return publishOneAdmitted(row);
}

async function publishOneAdmitted(row) {
  if (batchStopped.has(row.batch_id)) return applyClose(row, "not_attempted", null, null);
  if (newerPending(row)) return applyClose(row, "superseded", null, null, true);
  db.updateMailAction(row.id, { phase: "publishing" });
  const fresh = db.mailActionById(row.id);
  const attempt = await runRemote(fresh);
  if (!db.mailActionById(fresh.id)) { botAuthorizers.delete(fresh.id); return null; } // Account removal invalidated this result.
  if (newerPending(fresh)) return applyClose(fresh, "superseded", null, null, true);
  if (attempt.issued && !attempt.error) {
    return applyClose(fresh, "completed", attempt.value?.warning || null, attempt.value && attempt.value.dest);
  }
  if (!attempt.issued) {
    batchStopped.add(row.batch_id);
    return applyClose(fresh, "failed", attempt.error, null);
  }
  batchStopped.add(row.batch_id);
  const intent = parse(fresh.intent_json, {});
  const hint = HINTS[intent.kind] || HINTS.remove;
  const error = attempt.error ? `${attempt.error} ${hint}` : hint;
  return applyClose(fresh, "unknown", error, null);
}

async function runRemote(action) {
  const intent = parse(action.intent_json, {});
  const source = parse(action.source_json, {});
  const account = db.accountById(action.account_id);
  const beforeSubmit = intent.botAction || intent.contextOwner ? () => {
    if (intent.contextOwner) {
      if (typeof hooks.assertContextOwner !== "function") throw Object.assign(new Error("Review this message action again."), { operationIssued: false });
      hooks.assertContextOwner(intent.contextOwner);
    }
    if (intent.botAction) {
      const authority = botAuthorizers.get(action.id);
      if (!authority || authority.generation !== action.generation) {
        throw Object.assign(new Error("This bot operation no longer has live authorization."), { operationIssued: false });
      }
      authority.check();
    }
  } : null;
  try { beforeSubmit?.(); } catch (error) { return { issued: false, error: error.message }; }
  if (isGmail(account) && intent.kind === "remove" && intent.permanent) return { issued: false, error: "Permanent Gmail deletion is unavailable. Use Move to Trash; mail already in Trash stays there." };
  if (!source.uid) {
    if (intent.kind === "undo") {
      return { issued: true, value: { dest: { ...intent.restore, uid: intent.restore.uid || 0, uidValidity: intent.restore.uidValidity || 0 } } };
    }
    return { issued: true, value: { dest: intent.kind === "remove" ? { folderPath: intent.destPath, uid: 0, uidValidity: source.uidValidity } : null } };
  }
  if (!account) return { issued: false, error: "That account is no longer connected." };
  let password;
  try {
    password = await hooks.secretFor(account);
  } catch (error) {
    return { issued: false, error: remote.explain(error) };
  }
  let entered = false;
  try {
    beforeSubmit?.();
    const value = await (hooks.withMailClient || remote.withClient)(account, password, async (client) => {
      beforeSubmit?.();
      entered = true;
      if (intent.kind === "star") {
        await remote.changeFlags(client, source.folderPath, source.uid, intent.starred ? ["\\Flagged"] : [], intent.starred ? [] : ["\\Flagged"], source.uidValidity, action.message_id, { beforeSubmit });
        return { dest: null };
      }
      if (intent.kind === "read") {
        await remote.changeFlags(client, source.folderPath, source.uid, intent.unread ? [] : ["\\Seen"], intent.unread ? ["\\Seen"] : [], source.uidValidity, action.message_id, { beforeSubmit });
        return { dest: null };
      }
      if (intent.kind === "remove" && intent.permanent) {
        await remote.removeUid(client, source.folderPath, source.uid, source.uidValidity);
        return { dest: null };
      }
      const destination = intent.kind === "undo" ? intent.restore.folderPath : intent.destPath;
      const next = await remote.moveUid(client, source.folderPath, source.uid, destination, source.uidValidity, action.message_id,
        { kind: intent.well === "archive" ? "archive" : intent.kind, providerUndo: intent.providerUndo, beforeSubmit });
      return {
        warning: next.cacheWarning,
        dest: {
          folderPath: destination,
          uid: next.uid,
          uidValidity: next.uidValidity,
          isDraft: intent.kind === "undo" ? intent.restore.isDraft : 0,
          providerUndo: next.providerUndo,
          gmailMessage: next.gmailMessage,
          gmailPaths: next.gmailPaths,
          undoable: next.undoable,
        },
      };
    });
    return { issued: true, value };
  } catch (error) {
    return { issued: entered && error?.operationIssued !== false, error: remote.explain(error) };
  }
}

function uncertain(messageId) {
  return db.mailActionsForMessage(messageId).some((row) => row.phase === "closed" && row.receipt === "unknown");
}

function closeLocal(action, receipt) {
  const outcome = applyClose(action, receipt, null, localDest(action));
  emit([outcome]);
  return outcome;
}

function localDest(action) {
  const intent = parse(action.intent_json, {});
  const source = parse(action.source_json, {});
  if (intent.kind === "remove" && !intent.permanent) {
    return { folderPath: intent.destPath, uid: 0, uidValidity: source.uidValidity || 0,
      ...(db.accountById(action.account_id)?.mail_transport === "gmail_api" && source.folderPath === intent.destPath ? { undoable: false } : {}) };
  }
  if (intent.kind === "undo") return { ...intent.restore, uid: intent.restore.uid || 0, uidValidity: intent.restore.uidValidity || 0 };
  return null;
}

function insertAction(spec) {
  clock += 1;
  const row = {
    id: newId("act"),
    batchId: spec.batchId,
    messageId: spec.messageId,
    accountId: spec.accountId,
    generation: spec.generation,
    intentJson: JSON.stringify(spec.intent),
    priorJson: JSON.stringify(spec.prior),
    priorRowJson: spec.priorRow ? JSON.stringify(spec.priorRow) : null,
    sourceJson: JSON.stringify(spec.source),
    phase: "accepted",
    createdAt: clock,
  };
  db.insertMailAction(row);
  return db.mailActionById(row.id);
}

function acceptOne(command, batchId, stopped) {
  if (command.error) {
    return { outcome: { id: command.messageId || command.opId, status: command.error.stop ? "failed" : "failed", error: command.error.message, kind: command.kind || "" } };
  }
  if (stopped.batch) {
    return { outcome: { id: command.messageId, status: "not_attempted", kind: command.intent && command.intent.kind } };
  }
  const row = db.messageById(command.messageId);
  if (!row && command.intent.kind !== "undo") {
    stopped.batch = true;
    return { outcome: { id: command.messageId, status: "failed", error: "Message or account is no longer available.", kind: command.intent.kind } };
  }
  // folder_path is an optimistic display projection while a structural write
  // is unsettled. Do not accept another operation using that predicted UID pair.
  try { assertIdentityReady(command.messageId); }
  catch (error) {
    return { outcome: { id: command.messageId, status: "failed", kind: command.intent.kind, error: error.message,
      projection: displayOf(row), generation: db.maxActionGeneration(command.messageId) } };
  }
  const gmailArchive = db.accountById(row?.account_id)?.mail_transport === "gmail_api" && command.intent.kind === "remove"
    && (command.intent.well === "archive" || command.intent.destWell === "all");
  const open = db.openMailAction(command.messageId);
  if (open && open.phase === "accepted" && !command.intent.botAction) {
    const openIntent = parse(open.intent_json, {});
    if (openIntent.kind === command.intent.kind) {
      const prior = parse(open.prior_json, {});
      const generation = open.generation + 1;
      db.updateMailAction(open.id, { generation, intent_json: JSON.stringify(command.intent) });
      if (matches(prior, command.intent) && !gmailArchive) {
        writePrior(db.mailActionById(open.id));
        const outcome = closeLocal(db.mailActionById(open.id), "completed");
        return { outcome, terminal: true };
      }
      project(command.messageId, command.intent, row);
      return { pending: pendingOf(db.mailActionById(open.id)), accountId: row.account_id };
    }
  }
  const current = db.messageById(command.messageId);
  const prior = priorOf(current);
  if (matches(prior, command.intent) && !gmailArchive && !uncertain(command.messageId) && !command.intent.permanent && !command.intent.botAction) {
    const action = insertAction({
      batchId, messageId: command.messageId, accountId: current.account_id,
      generation: db.maxActionGeneration(command.messageId) + 1,
      intent: command.intent, prior, source: sourceOf(current),
    });
    const outcome = closeLocal(action, "completed");
    return { outcome, terminal: true };
  }
  const source = command.source || sourceOf(current);
  const action = insertAction({
    batchId,
    messageId: command.messageId,
    accountId: current.account_id,
    generation: db.maxActionGeneration(command.messageId) + 1,
    intent: command.intent,
    prior,
    priorRow: command.intent.permanent ? current : null,
    source,
  });
  if (command.intent.kind !== "undo") project(command.messageId, command.intent, current);
  if (!source.uid || !db.accountById(current.account_id)) {
    const outcome = closeLocal(action, "completed");
    return { outcome, terminal: true };
  }
  return { pending: pendingOf(action), accountId: current.account_id };
}

function pendingOf(action) {
  const row = db.messageById(action.message_id);
  return {
    id: action.message_id,
    actionId: action.id,
    generation: action.generation,
    ...(changesUnreadToRead(action) ? { readUndoable: true } : {}),
    projection: displayOf(row),
  };
}

function acceptAll(commands, contextOwners) {
  if (Array.isArray(contextOwners)) {
    const owners = new Map(contextOwners.map(owner => [owner.emailId, owner]));
    for (const command of commands) {
      const owner = owners.get(command.messageId);
      if (owner) command.intent = { ...command.intent, contextOwner: { ...owner } };
    }
  }
  const batchId = newId("batch");
  const pending = [];
  const outcomes = [];
  const accounts = new Set();
  const stopped = { batch: false };
  const gmailSeen = new Set();
  for (const command of commands) {
    // Label/All Mail copies represent one Gmail message. Only one structural
    // journal entry and one Undo snapshot may be created for that identity.
    const row = db.messageById(command.messageId);
    if (!command.error && ["remove", "undo"].includes(command.intent?.kind) && row && db.accountById(row.account_id)?.mail_transport === "gmail_api") {
      const providerId = row.gmail_id || (row.uid > 0 && db.gmailAlias(row.account_id, row.folder_path, row.uid, row.uid_validity)?.provider_id);
      const identity = providerId ? `id:${providerId}` : row.uid > 0 && row.rfc_message_id ? `rfc:${row.rfc_message_id}` : "";
      if (identity) {
        const key = JSON.stringify([row.account_id, command.intent.kind, identity]);
        if (gmailSeen.has(key)) continue;
        gmailSeen.add(key);
      }
    }
    const result = acceptOne(command, batchId, stopped);
    if (result.outcome) outcomes.push(result.outcome);
    if (result.pending) pending.push(result.pending);
    if (result.accountId) accounts.add(result.accountId);
    if (result.outcome && result.outcome.status === "failed" && command.stopBatch) stopped.batch = true;
  }
  for (const accountId of accounts) schedule(accountId);
  const opIds = outcomes.filter((row) => row.status === "completed" && row.opId).map((row) => row.opId);
  if (pending.length || outcomes.some((row) => row.status === "completed")) hooks.emitAccounts();
  return { pending, outcomes, opIds };
}

function idsFrom(params, channel) {
  const ids = [];
  if (params && params.threadId && (channel === "mail:threadArchive" || channel === "mail:threadTrash" || channel === "mail:threadMove")) {
    const rows = db.threadMembership(params.accountId, params.threadId);
    const source = params.sourceFolderId || params.folderId;
    const list = channel === "mail:threadMove" ? rows.filter((row) => !source || row.folder_path === source) : rows;
    ids.push(...list.map((row) => row.id));
  }
  if (params && Array.isArray(params.items)) {
    for (const item of params.items) ids.push(item.emailId || item.id);
  }
  if (params && params.emailId) ids.push(params.emailId);
  return [...new Set(ids.filter(Boolean))];
}

function removeCommand(messageId, well, targetPath, permanent) {
  const row = db.messageById(messageId);
  if (!row || !db.accountById(row.account_id)) {
    return { messageId, error: { message: "Message or account is no longer available.", stop: true }, intent: { kind: "remove" }, stopBatch: true };
  }
  if (permanent && isGmail(db.accountById(row.account_id))) {
    permanent = false;
    well = "deleteditems";
  }
  if (permanent) {
    const source = db.folderByPath(row.account_id, row.folder_path);
    if (!source || !["deleteditems", "trash"].includes(source.well_known)) {
      return { messageId, error: { message: "This message is no longer in Trash. Refresh before deleting permanently." }, intent: { kind: "remove" }, stopBatch: true };
    }
    return { messageId, accountId: row.account_id, intent: { kind: "remove", permanent: true, destPath: row.folder_path }, stopBatch: true };
  }
  const folder = targetPath ? db.folderByPath(row.account_id, targetPath) : db.folderByWellKnown(row.account_id, well)
    || (well === "archive" && isGmail(db.accountById(row.account_id)) ? db.folderByWellKnown(row.account_id, "all") : null);
  if (!folder) {
    return { messageId, error: { message: "That folder is not on this account." }, intent: { kind: "remove" }, stopBatch: true };
  }
  return {
    messageId,
    accountId: row.account_id,
    intent: { kind: "remove", permanent: false, destPath: folder.path, destWell: folder.well_known, well },
    stopBatch: true,
  };
}

function undoCommands(opIds) {
  const commands = [];
  for (const opId of opIds) {
    const saved = db.readOp(opId);
    if (!saved || !saved.moves || !saved.moves.length) {
      commands.push({ opId, error: { message: "This Undo is no longer available." }, intent: { kind: "undo" } });
      continue;
    }
    for (const snap of saved.moves) {
      const row = db.messageById(snap.id);
      const dest = snap.destination;
      if (!row || !dest || row.account_id !== snap.accountId || row.folder_path !== dest.folderPath
          || row.uid !== dest.uid || row.uid_validity !== dest.uidValidity) {
        commands.push({
          messageId: snap.id,
          error: { message: "Message changed since this operation. Refresh before acting again." },
          intent: { kind: "undo" },
        });
        continue;
      }
      commands.push({
        messageId: row.id,
        accountId: row.account_id,
        source: { folderPath: dest.folderPath, uid: dest.uid, uidValidity: dest.uidValidity, confirmed: true },
        intent: {
          kind: "undo",
          opId,
          restore: { folderPath: snap.folderPath, uid: snap.uid, uidValidity: snap.uidValidity, isDraft: snap.isDraft ? 1 : 0 },
          providerUndo: snap.providerUndo,
        },
      });
    }
  }
  return commands;
}

function canRestoreRead(message, generation) {
  if (!Number.isSafeInteger(generation)) return false;
  const action = db.mailActionsForMessage(message.id).find((row) => parse(row.intent_json, {}).kind === "read");
  return action?.generation === generation && action.account_id === message.account_id
    && (action.phase === "accepted" || action.phase === "publishing" || action.receipt === "completed")
    && changesUnreadToRead(action);
}

function handle(channel, params) {
  const single = !channel.endsWith("Batch") && !channel.startsWith("mail:thread");
  if (channel === "mail:markRead" || channel === "mail:markReadBatch") {
    if (channel === "mail:markReadBatch" && params && params.restoreRead === true) {
      const commands = [];
      for (const item of Array.isArray(params.items) ? params.items : []) {
        const messageId = item && (item.emailId || item.id);
        const row = messageId && db.messageById(messageId);
        if (!row) continue;
        if (item.accountId && row.account_id !== item.accountId) continue;
        if (!canRestoreRead(row, item.generation)) continue;
        commands.push({
          messageId,
          single: false,
          intent: { kind: "read", unread: 1 },
          stopBatch: true,
        });
      }
      return ok(acceptAll(commands));
    }
    if (channel === "mail:markRead" && typeof (params && params.isRead) !== "boolean") return ok({ pending: [], outcomes: [], opIds: [] });
    const isRead = channel === "mail:markRead" ? params.isRead : params && params.isRead !== false;
    const ids = channel === "mail:markRead" ? [params && params.emailId] : idsFrom(params, channel);
    if (channel === "mail:markRead" && !db.messageById(params && params.emailId)) {
      return fail("email-gone", "That message is no longer in the mailbox.");
    }
    const commands = ids.map((messageId) => ({
      messageId,
      single,
      intent: { kind: "read", unread: isRead ? 0 : 1 },
      stopBatch: true,
    }));
    const data = acceptAll(commands, params?.contextOwners);
    return ok(data);
  }
  if (channel === "mail:toggleStar" || channel === "mail:toggleStarBatch") {
    if (channel === "mail:toggleStar") {
      if (!db.messageById(params && params.emailId)) return fail("email-gone", "That message is no longer in the mailbox.");
      if (typeof (params && params.isStarred) !== "boolean") return fail("flags", "Star needs a true or false value.");
    }
    const starred = channel === "mail:toggleStar" ? params.isStarred : !!(params && params.isStarred);
    const ids = channel === "mail:toggleStar" ? [params.emailId] : idsFrom(params, channel);
    const data = acceptAll(ids.map((messageId) => ({
      messageId,
      single,
      intent: { kind: "star", starred: starred ? 1 : 0 },
      stopBatch: true,
    })), params?.contextOwners);
    if (channel === "mail:toggleStar") data.isStarred = !!starred;
    return ok(data);
  }
  if (channel === "mail:undoRemoval") {
    const data = acceptAll(undoCommands((params && params.opIds) || []));
    return ok(data);
  }
  const removal = channel === "mail:archive" || channel === "mail:threadArchive" || channel === "mail:delete"
    || channel === "mail:threadTrash" || channel === "mail:markSpam" || channel === "mail:markNotSpam"
    || channel === "mail:archiveBatch" || channel === "mail:deleteBatch"
    || channel === "mail:moveToFolder" || channel === "mail:threadMove" || channel === "mail:moveToFolderBatch";
  if (!removal) return null;
  if (channel === "mail:moveToFolder" || channel === "mail:threadMove" || channel === "mail:moveToFolderBatch") {
    const target = params && (params.targetFolderId || params.destination);
    const blocked = virtuals.get(target);
    if (blocked) return fail("move", blocked.filterCopy);
    if (!target) return fail("move", "Choose a folder.");
  }
  const ids = idsFrom(params, channel);
  // Check explicit mailbox hints before accepting any removal in the request.
  // Message IDs remain authoritative for legacy callers without an account hint.
  const targets = [...(Array.isArray(params?.items) ? params.items : []),
    ...(params?.emailId ? [params] : [])];
  for (const target of targets) {
    const accountId = target.accountId || params?.accountId;
    const row = db.messageById(target.emailId || target.id);
    if (accountId && row && row.account_id !== accountId) {
      return fail("email-gone", "That message is no longer in this mailbox.");
    }
  }
  if (!ids.length) return ok({ pending: [], outcomes: [], opIds: [] });
  if (params?.moveToTrashOnly === true) {
    if (!["mail:delete", "mail:threadTrash", "mail:deleteBatch"].includes(channel)) return fail("invalid", "Choose the Move to Trash action.");
    // The row menu promises a recoverable move, even if the cache changed
    // while its confirmation was open. Reject the whole request before any
    // action is accepted; never turn this promise into permanent deletion.
    for (const id of ids) {
      const row = db.messageById(id);
      const source = row && db.folderByPath(row.account_id, row.folder_path);
      const trash = row && db.folderByWellKnown(row.account_id, "deleteditems");
      if (source && (["deleteditems", "trash"].includes(source.well_known) || source.path === trash?.path)) {
        return fail("already-trash", "A selected message is already in Trash. Refresh and use Move to folder to restore it. No message was deleted.");
      }
    }
  }
  const permanent = channel === "mail:deleteBatch"
    && params?.moveToTrashOnly !== true
    && (params.folderWellKnownName === "deleteditems" || params.folderWellKnownName === "trash");
  let well = null;
  let targetPath = null;
  if (channel === "mail:moveToFolder" || channel === "mail:threadMove" || channel === "mail:moveToFolderBatch") {
    targetPath = params.targetFolderId || params.destination;
  } else if (!permanent) {
    well = "archive";
    if (channel === "mail:delete" || channel === "mail:threadTrash" || channel === "mail:deleteBatch") well = "deleteditems";
    if (channel === "mail:markSpam") well = "junkemail";
    if (channel === "mail:markNotSpam") well = "inbox";
  }
  const commands = ids.map((messageId) => removeCommand(messageId, well, targetPath, permanent));
  if (targetPath && params?.rememberMoveDestination === true) {
    for (const command of commands) if (!command.error) command.intent.rememberMoveDestination = true;
  }
  const data = acceptAll(commands, params?.contextOwners);
  return ok(data);
}

function submitBotAction(channel, params, check) {
  if (!["mail:archive", "mail:delete", "mail:markRead"].includes(channel) || typeof check !== "function") {
    return fail("invalid", "That bot operation is unavailable.");
  }
  const row = db.messageById(params?.emailId);
  if (!row || row.account_id !== params?.accountId || !db.accountById(row.account_id)) return fail("not_found", "That cached message is unavailable.");
  // Local drafts and speculative or unsettled identities cannot prove a
  // provider mutation. Bot callers never receive a cache-only completion.
  if (!(Number.isSafeInteger(row.uid) && row.uid > 0 && Number.isSafeInteger(row.uid_validity) && row.uid_validity > 0)
    || row.draft_pending || db.openMailAction(row.id)) {
    return fail("unsupported", "Refresh and select a confirmed server message before changing it.");
  }
  let command;
  if (channel === "mail:markRead") {
    if (typeof params.isRead !== "boolean") return fail("invalid", "Read state must be true or false.");
    command = { messageId: row.id, intent: { kind: "read", unread: params.isRead ? 0 : 1 }, stopBatch: true };
  } else {
    const source = db.folderByPath(row.account_id, row.folder_path);
    if (channel === "mail:archive" && ["deleteditems", "trash", "drafts"].includes(source?.well_known)) {
      return fail("unsupported", "Archive from Trash or Drafts is unavailable to bots.");
    }
    command = removeCommand(row.id, channel === "mail:archive" ? "archive" : "deleteditems", null, false);
    if (command.error) return fail("unsupported", command.error.message);
    if (command.intent.destPath === row.folder_path && !(channel === "mail:archive" && db.accountById(row.account_id).mail_transport === "gmail_api")) {
      return fail("unsupported", "The cache already places this message in that destination. No server change was made.");
    }
  }
  command.intent.botAction = true;
  // Older app versions retire non-resumable source records on startup. Keep
  // that compatibility gate closed too: only this run's private closure can
  // authorize these otherwise validated server UIDs, including after rollback.
  command.source = { ...sourceOf(row), confirmed: false };
  const data = acceptAll([command]);
  for (const action of data.pending) botAuthorizers.set(action.actionId, { generation: action.generation, check });
  return ok(data);
}

function resume() {
  resetForTests();
  const unknown = [];
  for (const row of db.publishingMailActions()) {
    const intent = parse(row.intent_json, {});
    const hint = HINTS[intent.kind] || HINTS.remove;
    unknown.push(applyClose(row, "unknown", `The mailbox did not confirm this change. ${hint}`, null));
  }
  // Older versions could persist a dependent action with a predicted folder/UID
  // pair. Such queued identities cannot be replayed safely after an upgrade.
  for (const accountId of db.acceptedAccountIds()) {
    for (const row of db.acceptedMailActions(accountId)) {
      if (parse(row.intent_json, {}).contextOwner) {
        unknown.push(applyClose(row, "not_attempted", "This reviewed message action expired when Morrow restarted. Review the message before trying again.", null));
        continue;
      }
      if (parse(row.intent_json, {}).botAction) {
        unknown.push(applyClose(row, "not_attempted", "This bot operation was interrupted before submission. No automatic retry was made.", null));
        continue;
      }
      if (parse(row.source_json, {}).confirmed === true) continue;
      unknown.push(applyClose(row, "unknown", "This saved operation has no confirmed server identity. Refresh the folders and select a confirmed server copy before retrying.", null));
    }
  }
  if (unknown.length) emit(unknown);
  for (const accountId of db.acceptedAccountIds()) schedule(accountId);
}

async function settleAccount(accountId) {
  for (let i = 0; i < 20; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    const drain = drains.get(accountId);
    if (!drain && !scheduled.has(accountId)) break;
    if (drain) await drain;
  }
  return takeSettled();
}

async function settleActions() {
  for (let i = 0; i < 20; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    const pending = [...drains.values()];
    if (!pending.length && !scheduled.size) break;
    await Promise.all(pending);
  }
  return takeSettled();
}

function takeSettled() {
  const outcomes = settledLog.slice(settledCursor);
  settledCursor = settledLog.length;
  return {
    outcomes,
    opIds: [...new Set(outcomes.flatMap((row) => row.retryOpId ? [row.retryOpId] : row.status === "completed" && row.opId ? [row.opId] : []))],
  };
}

function generationOf(messageId) {
  return db.maxActionGeneration(messageId);
}

module.exports = {
  install,
  handle,
  submitBotAction,
  resume,
  settleActions,
  settleAccount,
  generationOf,
  resetForTests,
  assertIdentityReady,
};

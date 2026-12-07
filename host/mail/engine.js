const { gate: updateGate } = require("../update-quiescence");
const { AsyncLocalStorage } = require("node:async_hooks");
const crypto = require("crypto");
const deliveryReceipt = require("./delivery-receipt");
const sentFollowup = require("./sent-followup");
const { readerChecklist } = require("./reader-checklist");
const fs = require("fs");
const os = require("os");
const path = require("path");
const { pathToFileURL } = require("node:url");
const { composePage } = require("../compose-editing-menu");
const composeWindows = require("../compose-window");
const db = require("./db");
const recipientSuggest = require("./recipient-suggest");
const actions = require("./actions");
const virtuals = require("./virtual-folders");
const listFilter = require("./list-filter");
const presets = require("./presets");
const discovery = require("./discovery");
const remote = require("./remote");
const notifications = require("./notifications");
const zipBytes = require("./zip-bytes");
const attachmentTransfers = require("./attachment-cache");
const attachmentCache = attachmentTransfers.createAttachmentCache();
const attachmentRequests = require("./attachment-requests").createAttachmentRequests();
const { createAttachmentSaveSessions } = require("./attachment-save-list");
const attachmentFilename = require("../../shared/attachment-filename");
const attachedMessage = require("./attached-message-preview");
const attachmentData = require("./attachment-data-preview");
const localFolders = require("./local-folders");
const { readLocalFolderRows } = require("./local-folders-rust");
const forwardOriginals = require("./forward-originals");
const mboxExport = require("./mbox-export");
const contextOwner = require("../../shared/mail-context-owner");
const { createImporter } = require("./mbox-import");
const { createJournal: createFolderJournal } = require("./folder-recovery");
const { createManager: createFolderManager } = require("./folder-management");
const { createAccess: createFolderAccess } = require("./folder-adapter");
const { createJournal: createCopyJournal } = require("./copy-recovery");
const { createService: createMailboxCopyService } = require("./cross-mailbox-copy");
const { createAccess: createMailboxCopyAccess } = require("./cross-mailbox-access");
const { createJournal: createMoveJournal } = require("./move-recovery");
const { createService: createMailboxMoveService } = require("./cross-mailbox-move");
const mailboxMovePolicy = require("./cross-mailbox-move-policy");
const messageSummaries = require("../message-summary").createSummaryService({ readMessage: summaryMessage });

const secrets = require("./secrets");
const oauth = require("./oauth");
const oauthConfig = require("./oauth-config");
const sidecar = require("./sidecar");
const inboxRules = require("./inbox-rules");
const http = require("./provider-http");
const gmailPace = require("./gmail-pace");
const providerApi = require("./provider-api");
const idle = require("./idle");
const overnight = require("./overnight");
const { createBodyProgress } = require("./body-progress");
const syncRetry = require("../../shared/sync-retry");
const debugLog = require("../debug-log");
const perf = require("../performance-diagnostics");
const { diagnosticMessage: gmailDiagnosticMessage } = require("./gmail-error");
const composeIdentity = require("./compose-identity");
const textEncoding = require("./text-encoding");
const dsn = require("./dsn-report");
const listUnsubscribe = require("./list-unsubscribe");
const decoding = require("./mime-decoding");
const composePolicy = require("../../shared/compose-policy");
const senderHistory = require("../../shared/sender-history");
const primaryMailboxes = require("../../shared/primary-mailboxes");
const { syncHorizonDays } = require("../settings");
const { planBackgroundFolders } = require("./background-jobs");

const PRIMARY_ORDER = ["all", "inbox", "sentitems", "drafts", "deleteditems", "archive", "junkemail"];
const STARRED_FOLDER_ID = virtuals.STARRED_ID;
const UNREAD_FOLDER_ID = virtuals.UNREAD_ID;
const KEY_TO_WELL = {
  inbox: "inbox",
  drafts: "drafts",
  sent: "sentitems",
  trash: "deleteditems",
  archive: "archive",
  spam: "junkemail",
};
const SNOOZE_MAX_MS = 365 * 24 * 60 * 60 * 1000;
const DAY_MS = 24 * 60 * 60 * 1000;
// A completed folder records its horizon: 0 is unlimited, NULL is unknown.
// Read Settings once per sync so a mid-flight change cannot mark a shorter
// download as complete for a larger horizon. Existing cached mail stays.
const HEADER_BATCH = 100;
const OUTLOOK_BATCH = 50;
const REFRESH_PAGES = [20, 30, 30];
const PAGE_DELAY_MS = 200;
const MAX_PAGES = 50;
const TICK_MS = 25000;
const RATE_LIMIT_MS = http.RATE_LIMIT_PAUSE_MS;
const STORM_MS = http.RATE_LIMIT_CAP_MS;
const POLL_MS = 45000;
// Due mail is sent on this interval while the process is running.
// A sendAt that passes while the app is closed is sent the next time the app is open.
const SCHEDULE_TICK_MS = 15000;
const SEARCH_LIMIT = 100;
const GMAIL_ALL = remote.GMAIL_ALL_PATHS;

let ready = false;
// One running mailbox job per account. User work (open, flags, manual Sync)
// waits on `user`. Background folder walks, visible-page body fills, and the
// off-hours body fill wait on `background` and run only when no user job is
// queued. A running walk checks between folders and returns so a queued open
// can fetch a body before the next folder. A body fill already inside IMAP
// finishes; the next one waits. Overnight fill does not start while a visible
// prefetch still wants the connection.
const lanes = new Map();
const flagCursors = new Map();
const accountEpochs = new Map();
let bodyVersion = 0;
const ACCOUNT_EPOCH = Symbol("accountEpoch");

function removedAccountError() {
  const error = new Error("This mailbox connection changed or was removed. Refresh before continuing.");
  error.code = "account_removed";
  error.operationIssued = false;
  error.syncReported = true;
  return error;
}

function assertAccountCurrent(account) {
  const current = account && db.accountById(account.id);
  if (!current || current.created_at !== account.created_at
      || (account[ACCOUNT_EPOCH] != null && account[ACCOUNT_EPOCH] !== (accountEpochs.get(account.id) || 0))) throw removedAccountError();
}

function bindAccount(account) {
  if (!account) throw removedAccountError();
  const bound = account[ACCOUNT_EPOCH] == null ? { ...account, [ACCOUNT_EPOCH]: accountEpochs.get(account.id) || 0 } : account;
  assertAccountCurrent(bound);
  return bound;
}

function assertMessageContextOwner(owner, checkSource = true) {
  const account = owner && db.accountById(owner.accountId);
  const row = owner && db.messageById(owner.emailId);
  if (!account || !row || row.account_id !== owner.accountId
    || !Number.isSafeInteger(owner.bodyEpoch) || owner.bodyEpoch < 0
    || owner.bodyEpoch !== (accountEpochs.get(owner.accountId) || 0)
    || owner.connection !== contextOwner.connection(accountView(account, 0))
    || (checkSource && row.folder_path !== owner.folderId)) throw removedAccountError();
}

const CONTEXT_MESSAGE_CHANNELS = new Set(["mail:markRead", "mail:markReadBatch", "mail:toggleStar", "mail:toggleStarBatch",
  "mail:archive", "mail:archiveBatch", "mail:delete", "mail:deleteBatch", "mail:moveToFolder", "mail:moveToFolderBatch",
  "mail:modifyMessageLabels", "mail:moveProviderMessage", "mail:transferToLocal"]);

function contextMessageAdmission(channel, params) {
  if (!params || !Object.prototype.hasOwnProperty.call(params, "contextOwners")) return null;
  const invalid = () => Object.assign(new Error("This reviewed message action is invalid. Close it and review the messages again."), { code: "invalid_context", operationIssued: false });
  const owners = params.contextOwners;
  const targets = Array.isArray(params.items) ? params.items : params.emailId ? [params] : [];
  if (!CONTEXT_MESSAGE_CHANNELS.has(channel) || params.threadId || params.restoreRead
    || (["mail:delete", "mail:deleteBatch"].includes(channel) && params.moveToTrashOnly !== true) || !Array.isArray(owners)
    || !owners.length || owners.length > 200 || owners.length !== targets.length) throw invalid();
  const captured = owners.map(owner => {
    if (!owner || typeof owner.accountId !== "string" || typeof owner.emailId !== "string"
      || typeof owner.folderId !== "string" || !owner.folderId || typeof owner.connection !== "string") throw invalid();
    return { accountId: owner.accountId, emailId: owner.emailId, folderId: owner.folderId,
      bodyEpoch: owner.bodyEpoch, connection: owner.connection };
  });
  const byId = new Map(captured.map(owner => [owner.emailId, owner]));
  if (byId.size !== captured.length) throw invalid();
  for (const target of targets) {
    const owner = byId.get(target.emailId || target.id);
    if (!owner || owner.accountId !== (target.accountId || params.accountId)) throw invalid();
  }
  const check = () => { for (const owner of captured) assertMessageContextOwner(owner); };
  check(); // Synchronous admission precedes credentials and optimistic journals.
  return check;
}

function ok(data) {
  return { success: true, data };
}

function fail(code, message) {
  return { success: false, error: { code, message, status: 0, retryable: false } };
}

function dataFile() {
  const override = (process.env.MORROW_MAIL_DIR || "").trim();
  if (override) return path.join(override, "mail.sqlite");
  let dir = "";
  try {
    const { app } = require("electron");
    if (app && app.isReady()) dir = app.getPath("userData");
  } catch {
    dir = "";
  }
  if (!dir) dir = require("../paths").userDataDir();
  return path.join(dir, "mail.sqlite");
}

let localStore = null;
let mboxImporter = null;
let folderJournal = null;
let folderManager = null;
let folderAccess = null;
let mailboxCopyJournal = null;
let mailboxCopyService = null;
let mailboxCopyStorageFailed = false;
let mailboxMoveJournal = null, mailboxMoveService = null, mailboxMoveStorageFailed = false;
const mailboxMoveWindows = new WeakMap();
function mailboxCopyAccess() {
  return createMailboxCopyAccess({ db, bindAccount, assertAccountCurrent,
    owner: id => ownedFolderAccess().owner(id), publicAccount: account => accountView(account, 0),
    googleClient: () => oauthConfig.loadGoogleClient()?.clientId || null,
    secretFor, withMailClient, exclusive, localArchive, identityReady: id => actions.assertIdentityReady(id) });
}
function ownedMailboxCopies() {
  if (mailboxCopyStorageFailed) throw Object.assign(new Error("Copy recovery storage could not be verified. Copy is disabled; retain its files and restart after recovery."), { code: "copy_recovery" });
  const file = path.join(path.dirname(dataFile()), "mailbox-copy-recovery.sqlite");
  if (mailboxCopyJournal && mailboxCopyJournal.file !== file) throw new Error("Finish mailbox copies before changing the mail profile.");
  if (!mailboxCopyJournal) {
    const opened = createCopyJournal(file);
    try { opened.recover(); mailboxCopyJournal = opened; }
    catch (error) { opened.close(); throw error; }
  }
  mailboxCopyJournal.assertIntegrity();
  if (!mailboxCopyService) {
    const access = mailboxCopyAccess();
    mailboxCopyService = createMailboxCopyService({ access, journal: mailboxCopyJournal, gate: updateGate });
  }
  return mailboxCopyService;
}
function sourceMoveJournal() {
  if (mailboxMoveStorageFailed) throw Object.assign(new Error("Move recovery needs manual recovery before source removal can continue."), { code: "move_recovery" });
  const file = path.join(path.dirname(dataFile()), "mailbox-move-recovery.sqlite");
  if (mailboxMoveJournal && mailboxMoveJournal.file !== file) throw new Error("Stop source Moves before changing the mail profile.");
  if (!mailboxMoveJournal) {
    const opened = createMoveJournal(file);
    try { opened.recover(); mailboxMoveJournal = opened; }
    catch (error) { opened.close(); throw error; }
  }
  mailboxMoveJournal.assertIntegrity(); return mailboxMoveJournal;
}
function ownedMailboxMoves() {
  if (!mailboxMoveService) mailboxMoveService = createMailboxMoveService({ access: mailboxCopyAccess(), copies: ownedMailboxCopies,
    journal: sourceMoveJournal, gate: updateGate, enabled: mailboxMovePolicy.enabled, reason: mailboxMovePolicy.reason,
    onConfirmed(accountId, trash, { cacheRefreshPending } = {}) {
      broadcast("mail:emailsUpdated", { accountId, source: "crossMailboxMove", sourceTrashed: true, providerId: trash.providerId, cacheRefreshPending: !!cacheRefreshPending });
      emitAccounts();
    } });
  return mailboxMoveService;
}
function mailboxMovePrincipal(event) {
  const sender = event?.sender, frame = event?.senderFrame;
  if (!sender || !frame || frame !== sender.mainFrame || sender.isDestroyed?.()) throw Object.assign(new Error("Review Gmail source removal in its original application window."), { code: "move_review", operationIssued: false });
  let state = mailboxMoveWindows.get(sender);
  if (!state) {
    state = { generation: 0, principal: null }; mailboxMoveWindows.set(sender, state);
    const retire = () => { if (state.principal) mailboxMoveService?.cancelOwner(state.principal); state.generation++; state.principal = null; };
    sender.once?.("destroyed", retire);
    sender.on?.("did-start-navigation", (_event, _url, _inPlace, isMainFrame) => { if (isMainFrame) retire(); });
  }
  if (!state.principal || state.principal.frame !== frame) {
    const generation = state.generation;
    state.principal = { frame, check() {
      if (sender.isDestroyed?.() || sender.mainFrame !== frame || state.generation !== generation) throw Object.assign(new Error("The Move review's original window or navigation changed. No later source removal is authorized."), { code: "move_review", operationIssued: false });
    } };
  }
  state.principal.check(); return state.principal;
}
async function crossMailboxMoveAnswer(params, event) {
  try {
    const principal = mailboxMovePolicy.enabled ? mailboxMovePrincipal(event) : null;
    return ok(await ownedMailboxMoves().answer(params, principal));
  } catch (error) {
    if (error.code === "copy_recovery") mailboxCopyStorageFailed = true;
    if (error.code === "move_recovery") mailboxMoveStorageFailed = true;
    return fail(error.code || "mailbox_move", error.message);
  }
}
async function crossMailboxCopyAnswer(params) {
  try { return ok(await ownedMailboxCopies().answer(params)); }
  catch (error) {
    if (error.code === "copy_recovery") mailboxCopyStorageFailed = true;
    return fail(error.code || "mailbox_copy", error.message);
  }
}
function ownedFolderAccess() {
  if (!folderAccess) {
    folderAccess = createFolderAccess({ accountById: db.accountById, bindAccount, assertAccountCurrent,
      generation: id => accountEpochs.get(id) || 0, revision: id => secrets.revision(id),
      googleClient: () => oauthConfig.loadGoogleClient()?.clientId || null, secretFor, withMailClient, exclusive,
      blocked: id => db.folderWriteBlockers(id) > 0,
      async refreshCache(account, client, check) {
        const result = await remote.listFolderRecords(client); check();
        // This metadata refresh uses the same ownership fence as the write.
        // Gmail's existing reconciler retains old cached label copies safely.
        db.replaceFolders(account.id, result.folders, result.delimiter); check(); emitAccounts();
      } });
  }
  return folderAccess;
}
function managedFolders() {
  if (!folderManager) {
    const access = ownedFolderAccess();
    folderManager = createFolderManager({ ...access, gate: updateGate,
      journal(write) {
        const file = path.join(path.dirname(dataFile()), "folder-recovery.sqlite");
        if (folderJournal && folderJournal.file !== file) throw new Error("Stop folder actions before changing the mail profile.");
        if (!folderJournal && (write || fs.existsSync(file))) folderJournal = createFolderJournal(file);
        return folderJournal;
      }, notify(accountId) { broadcast("mail:folderManagementChanged", { accountId }); } });
  }
  return folderManager;
}

async function folderManagementAnswer(params) {
  try {
    const account = db.accountById(params?.accountId);
    if (!account || !Number.isSafeInteger(params?.expectedEpoch) || params.expectedEpoch !== (accountEpochs.get(account.id) || 0)) throw removedAccountError();
    return ok(await managedFolders().answer(params));
  } catch (error) {
    // Protocol and secure-storage errors can contain provider identifiers or
    // credential diagnostics. Only fixed manager messages cross this channel.
    const safe = ["conflict", "unsupported", "folder_recovery", "folder_uncertain", "account_removed"].includes(error?.code);
    return fail(safe ? error.code : "folder_management", safe ? error.message : "The mailbox folder operation could not be completed. Refresh its status before trying again; uncertain writes are never repeated automatically.");
  }
}
function localArchive() {
  const file = path.join(path.dirname(dataFile()), "local-folders.sqlite");
  if (localStore?.file !== file) {
    if (mboxImporter) throw new Error("Stop local imports before changing the archive profile.");
    localStore?.close();
    localStore = localFolders.createLocalStore(file);
  }
  return localStore;
}

function localImporter() {
  if (!mboxImporter) mboxImporter = createImporter({ store: localArchive() });
  return mboxImporter;
}

async function mboxAnswer(channel, params, event) {
  try {
    const importer = localImporter();
    if (channel === "mail:mboxPick" || channel === "mail:emlPick") {
      const eml = channel === "mail:emlPick";
      const { dialog, BrowserWindow } = require("electron");
      const win = event?.sender && BrowserWindow.fromWebContents?.(event.sender);
      const chosen = await dialog.showOpenDialog(win || undefined, { title: eml ? "Choose EML originals" : "Choose MBOX or Thunderbird mailbox exports",
        properties: ["openFile", "multiSelections"], filters: eml ? [{ name: "EML messages", extensions: ["eml"] }] : [{ name: "Mailbox / extensionless files", extensions: ["*"] }] });
      if (chosen.canceled || !chosen.filePaths?.length) return ok({ cancelled: true });
      return ok(await importer.select(chosen.filePaths, eml ? "eml" : "mbox"));
    }
    if (channel === "mail:mboxJobs") return ok(importer.list());
    if (channel === "mail:mboxStatus") return ok(importer.status(params.jobId));
    if (channel === "mail:mboxStart") {
      const started = importer.start(params.jobId, { destination: params.folderId, variant: params.variant }, work => updateGate.run(work));
      importer.idle().then(() => emitLocalFolders()).catch(() => {});
      return ok(started);
    }
    if (channel === "mail:mboxCancel") return ok(importer.cancel(params.jobId));
    if (channel === "mail:mboxDiscard") {
      if (params.confirmed !== true) return fail("confirmation_required", "Review removal of private import snapshots first. Local messages and original sources are retained.");
      return ok(await importer.discard(params.jobId));
    }
    return fail("invalid", "Unknown MBOX import operation.");
  } catch (error) { return fail(error.code || "mbox_import", error.message); }
}

function emitLocalFolders() {
  broadcast("mail:localFoldersUpdated", { account: localArchive().account() });
  broadcast("mail:emailsUpdated", { accountId: localFolders.ACCOUNT_ID });
}

async function transferToLocal(params, assertContextCurrent = () => {}) {
  if (!["copy", "move"].includes(params?.mode)) return fail("invalid", "Choose Copy or Move to Local Folders.");
  const row = db.messageById(params.emailId);
  if (!row || row.account_id !== params.accountId) return fail("email-gone", "That server message is no longer in this mailbox.");
  if (row.is_draft || row.draft_pending || !(row.uid > 0 && row.uid_validity > 0)) return fail("unsupported", "Sync and choose a saved server message. Drafts cannot be archived here.");
  try {
    const snapshot = attachmentSnapshot(row);
    const account = snapshot.account;
    const store = localArchive();
    store.folder(params.folderId);
    return await updateGate.run(() => exclusive(account.id, async () => {
      const check = () => { assertContextCurrent(); snapshot.assertSnapshot(); actions.assertIdentityReady(row.id); };
      check();
      const gmailId = row.gmail_id || (account.mail_transport === "gmail_api" && db.gmailAlias(account.id, row.folder_path, row.uid, row.uid_validity)?.provider_id);
      const sourceKey = localFolders.digest(JSON.stringify([account.id, account.created_at, account.username,
        account.imap_host, account.imap_port, account.imap_tls, account.mail_transport, account.gmail_generation,
        gmailId ? ["gmail", gmailId] : [row.folder_path, row.uid_validity, row.uid, row.rfc_message_id]]));
      const withClient = async work => {
        check(); const secret = await secretFor(account); check();
        return withMailClient(account, secret, work);
      };
      const result = await localFolders.transferToLocal({ store, destination: params.folderId, sourceKey,
        source: { date: row.date_iso, dateSource: row.date_source, folderId: row.folder_path, accountEmail: account.email,
          unread: row.unread === 1, isStarred: row.starred === 1, replied: row.replied == null ? null : !!row.replied,
          forwarded: row.forwarded == null ? null : !!row.forwarded },
        assertCurrent: check, move: params.mode === "move",
        download: () => withClient(client => remote.fetchArchiveSource(client, row, { maxBytes: localFolders.RAW_LIMIT, check })),
        trash: async () => {
          check();
          const trash = db.folderByWellKnown(account.id, "deleteditems");
          if (!trash || trash.path === row.folder_path) throw Object.assign(new Error("Choose a source outside Trash and sync this account's Trash folder."), { operationIssued: false });
          // remote.moveUid uses provider Trash/MOVE and verifies destination UID.
          // Never call removeUid/messageDelete (which may permanently expunge).
          let submitted = false;
          try {
            await withClient(async client => {
              check();
              if (!client.gmail && !client.capabilities?.has("MOVE")) throw new Error("This IMAP server does not support a recoverable MOVE. Use Copy to Local Folders.");
              const providerId = client.gmail ? (await client.gmail.resolve(row.folder_path, row.uid, row.uid_validity, row.id)).provider_id : null;
              check();
              await remote.moveUid(client, row.folder_path, row.uid, trash.path, row.uid_validity, row.id,
                { beforeSubmit: () => { check(); submitted = true; } });
              check();
              if (client.gmail) {
                const confirmed = await client.gmail.api.getMessage(providerId, { format: "metadata" });
                client.gmail.alive(); check();
                if (confirmed.id !== providerId || !confirmed.labelIds?.includes("TRASH")) throw new Error("Gmail did not confirm Trash membership. Keep the local copy and check Gmail.");
              }
            });
          } catch (error) { error.operationIssued = submitted; throw error; }
        },
      });
      emitLocalFolders();
      // A subsequent sync reconciles provider copies. No speculative cache
      // deletion hides a retained original after failure or uncertainty.
      if (result.status === "moved") setTimeout(() => syncAccountById(account.id).catch(() => {}), 0);
      return ok(result);
    }));
  } catch (error) { return fail(error.code || "local_copy", error.message); }
}

async function mboxExportAnswer(params, event) {
  if (params?.accountId !== localFolders.ACCOUNT_ID) return fail("invalid", "Choose messages from Local Folders.");
  if (!db.isReady()) return fail("mail_not_ready", "Local mail is still opening. Try again when it is ready.");
  try {
    const store = localArchive();
    if (params.action === "review") return ok(mboxExport.review(store, params.sources));
    if (params.action !== "save") return fail("invalid", "Review the selection before saving.");
    return ok(await mboxExport.save(store, params.sources, params.proof, async () => {
      const { BrowserWindow, dialog } = require("electron");
      const win = event?.sender && BrowserWindow.fromWebContents(event.sender);
      const picked = await dialog.showSaveDialog(win || undefined, { title: "Save selected messages as MBOX",
        defaultPath: "selected-messages.mbox", filters: [{ name: "MBOX archive", extensions: ["mbox"] }] });
      return picked.canceled ? null : picked.filePath;
    }));
  } catch (error) {
    return fail("local_mbox_export", error.code ? "The selected originals or destination could not be accessed." : error.message);
  }
}

function localArchiveFailure(error) {
  return fail(error.code || "local_archive", error.code === "SQLITE_CONSTRAINT_UNIQUE" ? "A local folder with that name already exists here." : error.message);
}

function localAnswer(channel, params, event) {
  try {
    if (channel === "mail:reviewForwardOriginals" || channel === "mail:stageForwardOriginals") {
      if (params?.accountId !== localFolders.ACCOUNT_ID) return fail("invalid", "Choose messages from Local Folders.");
      if (!Array.isArray(params.sources) || params.sources.length < 2) return fail("invalid", "Choose at least two messages.");
      if (!db.isReady()) return fail("mail_not_ready", "Local mail is still opening. Try again when it is ready.");
      const store = localArchive();
      if (channel === "mail:reviewForwardOriginals") {
        return ok(forwardOriginals.reviewOriginals(store, params.sources, ATTACHMENT_CAP));
      }
      const files = forwardOriginals.readOriginals(store, params.sources, params.proof, ATTACHMENT_CAP);
      // Nothing reaches the draft store until all source bytes pass verification.
      const attachments = db.transaction(() => files.map(({ filename, mimeType, fileBytes }) => {
        const id = crypto.randomBytes(9).toString("hex");
        db.saveBlob(id, filename, mimeType, fileBytes);
        return { id, filename, mimeType, size: fileBytes.length, storageUrl: `local:${id}` };
      }));
      return ok({ attachments });
    }
    const store = localArchive();
    if (params?.accountId && params.accountId !== localFolders.ACCOUNT_ID) return fail("email-gone", "That local message does not belong to this mailbox.");
    if (channel === "mail:localFolders") {
      if (!process.env.MORROW_LOCAL_FOLDER_LIST_RUST) return ok(store.account());
      const version = store.folderListVersion();
      const nativeRows = readLocalFolderRows(store.file);
      if (nativeRows) return nativeRows.then(rows => {
        const current = localArchive();
        if (rows === null || current !== store || current.folderListVersion() !== version) return ok(current.account());
        return ok(store.account(rows));
      }).catch(localArchiveFailure);
      return ok(store.account());
    }
    if (channel === "mail:manageLocalFolder") {
      const result = store.manageFolder(params); emitLocalFolders(); return ok(result);
    }
    if (channel === "mail:exportLocalMessage") return (async () => {
      try {
        const raw = store.raw(params.emailId);
        const { dialog, BrowserWindow } = require("electron");
        const win = event?.sender && BrowserWindow.fromWebContents?.(event.sender);
        const picked = await dialog.showSaveDialog(win || undefined, { defaultPath: "message.eml", filters: [{ name: "Email message", extensions: ["eml"] }] });
        if (picked.canceled || !picked.filePath) return ok({ cancelled: true });
        await fs.promises.writeFile(picked.filePath, raw, { mode: 0o600 });
        return ok({ saved: true });
      } catch (error) { return fail("local_export", error.message); }
    })();
    if (["mail:listFromCache", "mail:listFromNetwork", "mail:listWindowRead"].includes(channel)) return ok(store.list(params));
    if (channel === "mail:searchLocal") return ok(store.search(params));
    const id = params?.emailId || params?.messageId;
    if (id && params?.accountId && params.accountId !== localFolders.ACCOUNT_ID) return fail("email-gone", "That local message does not belong to this mailbox.");
    if (channel === "mail:openEmail") return ok({ email: store.verify(id), isThread: false, threadMessages: [] });
    if (["mail:readEmail", "mail:readCachedBody"].includes(channel)) return ok(channel === "mail:readCachedBody" ? { email: store.verify(id) } : store.verify(id));
    if (["mail:listThreadMessages", "mail:getLocalThreadMembers"].includes(channel)) return ok([]);
    if (channel === "mail:prepareForward") return updateGate.run(() => prepareForward(params, event?.sender));
    if (["mail:downloadAttachment", "mail:downloadAttachmentsZip", "mail:fetchAttachmentBytes", "mail:openAttachmentExternally", "mail:previewAttachedMessage", "mail:previewAttachmentData"].includes(channel)) return attachmentOperation(channel, params, event?.sender, event?.senderFrame);
    if (channel === "mail:moveLocalMessage") {
      if (!["copy", "move"].includes(params.mode)) return fail("invalid", "Choose Copy or Move locally.");
      if (params.accountId !== localFolders.ACCOUNT_ID) return fail("invalid", "Choose Local Folders.");
      const ids = Array.isArray(params.items) ? params.items.map(item => item.emailId) : [id];
      if (!ids.length || ids.length > 200 || ids.some(value => !localFolders.isMessage(value))) return fail("invalid", "Choose up to 200 local messages.");
      store.folder(params.folderId);
      for (const messageId of ids) store.verify(messageId);
      const result = store.transaction(() => ids.map(messageId => params.mode === "copy" ? store.copy(messageId, params.folderId) : store.update(messageId, { folderId: params.folderId })));
      emitLocalFolders(); return ok(result);
    }
    if (["mail:markRead", "mail:markReadBatch", "mail:toggleStar", "mail:toggleStarBatch"].includes(channel)) {
      const items = Array.isArray(params.items) ? params.items : [{ emailId: id }];
      if (items.length > 200 || items.some(item => !localFolders.isMessage(item.emailId || item.id) || (item.accountId && item.accountId !== localFolders.ACCOUNT_ID))) return fail("invalid", "Choose messages from Local Folders only.");
      if ((channel.startsWith("mail:markRead") && typeof params.isRead !== "boolean") || (channel.startsWith("mail:toggleStar") && typeof params.isStarred !== "boolean")) return fail("invalid", "Choose a read or star state.");
      for (const item of items) store.message(item.emailId || item.id, false);
      const outcomes = store.transaction(() => items.map(item => { const messageId = item.emailId || item.id; return { id: messageId, status: "completed", projection: store.update(messageId, channel.startsWith("mail:markRead") ? { isRead: params.isRead } : { isStarred: params.isStarred }) }; }));
      emitLocalFolders(); return ok({ outcomes, pending: [], opIds: [], isStarred: params.isStarred });
    }
    if (channel === "mail:listSnoozed") return ok({ records: [] });
    return fail("unsupported", "This operation needs a connected server mailbox. Local Folders supports offline reading, attachments, read/star flags, local copy/move and EML export.");
  } catch (error) { return localArchiveFailure(error); }
}

async function init() {
  return perf.measure("startup.mail", () => initializeMail());
}

async function initializeMail() {
  await db.open(dataFile());
  mailNoticeRevision = -1;
  db.recoverScheduled();
  ready = true;
  await markMissingOAuthSecrets();
  actions.resume();
}

function laneFor(accountId) {
  let lane = lanes.get(accountId);
  if (!lane) {
    lane = { user: [], background: [], active: false, revision: 0, reads: new Map() };
    lanes.set(accountId, lane);
  }
  return lane;
}

function priorityWaiting(accountId) {
  const lane = lanes.get(accountId);
  return !!(lane && lane.user.length > 0);
}

function drainLane(accountId) {
  const lane = lanes.get(accountId);
  if (!lane || lane.active) return;
  const job = lane.user.shift() || lane.background.shift();
  if (!job) return;
  lane.active = true;
  Promise.resolve()
    .then(job.fn)
    .then(job.settle, job.fail)
    .finally(() => {
      lane.active = false;
      drainLane(accountId);
      pumpBodyFills();
    });
}

function exclusive(accountId, fn, options) {
  // Every call site enters once. A concurrent IPC/sync request is not a nested
  // call and must wait; awaiting exclusive again on this account deadlocks.
  // Pass { background: true } for the rotating folder walk and for body fills
  // that must wait behind an open. That work yields while user work is queued.
  // Shared reads have multiple waiters. Queue cancellation is for unshared jobs only.
  const queueSignal = options?.readKey == null ? options?.queueSignal : undefined;
  if (queueSignal?.aborted) return Promise.reject(queueSignal.reason);
  const lane = laneFor(accountId);
  const readKey = options?.readKey == null ? null : `${accountEpochs.get(accountId) || 0}:${lane.revision}:${options.readKey}`;
  if (readKey != null && lane.reads.has(readKey)) {
    const shared = lane.reads.get(readKey);
    if (!options?.background) {
      const at = lane.background.indexOf(shared.job);
      if (at >= 0) lane.user.push(...lane.background.splice(at, 1));
    }
    return shared.done;
  }
  if (readKey == null) lane.revision++;
  let settle;
  let fail;
  const done = new Promise((resolve, reject) => {
    settle = resolve;
    fail = reject;
  });
  const epoch = accountEpochs.get(accountId) || 0;
  const job = { fn() {
    queueSignal?.removeEventListener("abort", cancelQueued);
    queueSignal?.throwIfAborted();
    if (epoch !== (accountEpochs.get(accountId) || 0)) throw removedAccountError();
    return fn();
  }, settle(value) { if (readKey != null) lane.reads.delete(readKey); settle(value); },
  fail(error) { if (readKey != null) lane.reads.delete(readKey); fail(error); } };
  const queue = options?.background ? lane.background : lane.user;
  const cancelQueued = () => {
    const index = queue.indexOf(job);
    if (index === -1) return;
    queue.splice(index, 1);
    job.fail(queueSignal.reason);
  };
  if (readKey != null) lane.reads.set(readKey, { done, job });
  queue.push(job);
  queueSignal?.addEventListener("abort", cancelQueued, { once: true });
  drainLane(accountId);
  return done;
}

function mailQueueForTest(accountId) {
  const lane = lanes.get(accountId);
  if (!lane) return { user: 0, background: 0, active: false };
  return { user: lane.user.length, background: lane.background.length, active: lane.active === true };
}

function broadcast(channel, payload) {
  try {
    const { BrowserWindow } = require("electron");
    for (const win of BrowserWindow.getAllWindows()) {
      if (!win.isDestroyed()) win.webContents.send(channel, payload);
    }
  } catch {
    // IPC can run before a window exists, including the offline self-test.
  }
}

function accountViews() {
  return db.listAccountRows().map((row, index) => accountView(row, index));
}

function accountView(row, index) {
  const folders = db.foldersFor(row.id);
  const primaryMailbox = primaryMailboxes.primaryMailbox(row, folders);
  const primary = [];
  const more = [];
  for (const folder of folders) {
    const well = remote.isAllMail(folder) ? "all" : folder.well_known;
    const view = {
      id: folder.path,
      providerId: folder.provider_id || null,
      name: remote.isAllMail(folder) ? remote.allMailLabel(folder) : folder.name,
      wellKnownName: well,
      unreadCount: folder.unread || 0,
      totalCount: folder.total || 0,
      type: well ? "system" : "user",
      children: [],
    };
    if (well && PRIMARY_ORDER.includes(well)) primary.push(view);
    else more.push(view);
  }
  primary.sort((a, b) => PRIMARY_ORDER.indexOf(a.wellKnownName) - PRIMARY_ORDER.indexOf(b.wellKnownName));
  virtuals.place(primary, more, row.id);
  const view = {
    id: row.id,
    email: row.email,
    displayEmail: row.email,
    senderName: row.display_name || null,
    defaultSenderName: row.display_name || null,
    ...composeIdentity.accountIdentity(row),
    name: row.display_name || null,
    label: row.label || null,
    platform: "imap",
    needsReauth: !!row.auth_error,
    reauthReason: row.auth_error || null,
    reauthDetectedAt: row.auth_error ? row.created_at : null,
    suspended: false,
    isConnected: !row.auth_error,
    isDefault: index === 0,
    unreadCount: db.inboxUnread(row.id),
    cachedPrimaryUnreadCount: primaryMailbox ? db.countMessages({
      accountId: row.id,
      folderPath: primaryMailbox.path,
      filterUnread: true,
      excludeSnoozed: true,
    }) : 0,
    promoSignatureEnabled: false,
    folders: { primary, more },
    groups: [],
    imapSmtpProfile: row.profile,
    delimiter: row.delimiter || "/",
    imapUsername: row.username,
    authKind: row.auth_kind || "password",
    bodyEpoch: accountEpochs.get(row.id) || 0,
    bodyVersion,
    mailTransport: row.mail_transport || "imap",
    gmailMigrationAvailable: row.profile === "gmail" && row.auth_kind === "oauth2" && row.mail_transport !== "gmail_api",
    push: idlePush(row.id),
  };
  if (row.profile === "custom") {
    view.imapSmtpCustom = {
      imap: { host: row.imap_host, port: row.imap_port, tls: row.imap_tls === 1 },
      smtp: { host: row.smtp_host, port: row.smtp_port, tls: row.smtp_tls === 1 },
    };
  }
  return view;
}

let mailNoticeRevision = -1;
function emitAccounts(extra) {
  const changes = db.mailInvalidations(mailNoticeRevision);
  mailNoticeRevision = changes.revision;
  broadcast("mail:accountsUpdated", { source: "server", accounts: accountViews(), ...(extra || {}) });
  const scopes = new Map();
  for (const row of changes.scopes) {
    if (!scopes.has(row.account_id)) scopes.set(row.account_id, new Set());
    scopes.get(row.account_id).add(row.folder_path);
  }
  for (const [accountId, paths] of scopes) broadcast("mail:emailsUpdated", { accountId,
    folderId: paths.size === 1 && !paths.has("") ? [...paths][0] : null,
    folderIds: paths.has("") ? null : [...paths] });
}

function publicAttachment(item) {
  const out = {
    id: item.id,
    filename: item.filename,
    mimeType: item.mimeType,
    size: item.size || 0,
    contentId: item.contentId || null,
    isInlineFromApi: item.isInlineFromApi === true,
  };
  if (typeof item.storageUrl === "string" && item.storageUrl.startsWith("local:")) out.storageUrl = item.storageUrl;
  return out;
}

function listRow(row, generations, memberships, includeDraftTo = false) {
  const attachments = db.jsonList(row.attachments_json).map(publicAttachment);
  const recipientHeaders = JSON.parse(row.recipient_headers_json || "{}");
  const proof = recipientHeaders.followupReply;
  const received = row.date_source === "received" ? row.date_iso
    : proof?.kind === "ordinary" && Number.isSafeInteger(proof.receivedAt) && proof.receivedAt > 0
      ? proof.receivedAt : null;
  delete recipientHeaders.followupReply;
  delete recipientHeaders.followupConfirmedRecipient;
  delete recipientHeaders.followupUnprovenAdoption;
  const sender = row.from_address || row.from_addr || "";
  const parsedAddress = composePolicy.address(sender);
  const bareSender = parsedAddress && parsedAddress === sender.trim().toLowerCase() ? parsedAddress : "";
  const membership = row.gmail_id ? (memberships instanceof Map
    ? memberships.get(JSON.stringify([row.account_id, row.gmail_id])) : db.gmailMap(row.account_id, row.gmail_id)) : null;
  // Ingest stores server mail already decoded. Repairing it again makes the
  // list disagree with the reader, which keeps that text. Pending local
  // drafts still use the legacy repair on both surfaces.
  const preserveServerText = Number(row.uid) > 0 && !row.draft_pending;
  const listText = (value) => {
    const text = value || "";
    return preserveServerText ? text : textEncoding.repairMojibake(text);
  };
  return {
    id: row.id,
    accountId: row.account_id,
    threadId: row.thread_id,
    conversationId: row.thread_id,
    folderId: row.folder_path,
    folders: [row.folder_path],
    ...(membership ? { labelIds: db.jsonList(membership.labels_json) } : {}),
    subject: listText(row.subject),
    snippet: listText(row.snippet),
    ...(row.searchPreview ? { searchPreview: row.searchPreview } : {}),
    from: row.from_display_name && bareSender ? composePolicy.senderPreview(bareSender, row.from_display_name) : row.from_addr || "",
    to: includeDraftTo ? listFilter.savedTo(row.to_json) : db.jsonList(row.to_json),
    cc: db.jsonList(row.cc_json),
    bcc: db.jsonList(row.bcc_json),
    date: row.date_iso,
    received,
    listSortTs: row.list_sort_ts,
    unread: row.unread === 1,
    isRead: row.unread !== 1,
    isStarred: row.starred === 1,
    replied: row.replied == null ? null : row.replied === 1,
    forwarded: row.forwarded == null ? null : row.forwarded === 1,
    actionGeneration: generations instanceof Map ? generations.get(row.id) || 0 : actions.generationOf(row.id),
    isDraft: row.is_draft === 1,
    hasAttachments: db.hasListFileAttachments(row.has_attachments, attachments),
    unifiedCategory: "primary",
    providerCategory: "primary",
    platform: "imap",
    attachments,
    messageId: row.rfc_message_id || null,
    inReplyTo: row.in_reply_to || null,
    recipientHeaders,
    unsubscribe: !row.is_draft && !row.draft_pending ? listUnsubscribe.descriptor(parseUnsubscribeMetadata(row)) : null,
    unsubscribeChecked: row.list_unsubscribe_json != null || Number(row.uid) <= 0,
    replyTo: recipientHeaders.replyTo || [],
    bodyWarning: row.body_warning || "",
    bodyComplete: row.body_complete === 1,
    hasBody: usableStoredBody(row),
    bodyEpoch: accountEpochs.get(row.account_id) || 0,
    bodyVersion,
  };
}

function listRows(rows, details = false, includeDraftTo = false) {
  const generations = db.maxActionGenerations(rows.map(row => row.id));
  const memberships = db.gmailLabelMemberships(rows);
  return rows.map(row => details ? detailOf(row, generations, memberships) : listRow(row, generations, memberships, includeDraftTo));
}

function conversationRows(rows, selectedId) {
  const unique = [], positions = new Map();
  for (const row of rows) {
    // Gmail folder copies share a provider message ID. RFC Message-ID, UID
    // alone and missing IDs cannot prove that two deliveries are the same.
    const providerId = row.gmail_id;
    if (!row.account_id || row.draft_pending || typeof providerId !== "string"
        || !providerId || providerId.length > 512 || /[\s\x00-\x1f]/.test(providerId)) {
      unique.push(row);
      continue;
    }
    const key = JSON.stringify([row.account_id, providerId]);
    const index = positions.get(key);
    if (index === undefined) { positions.set(key, unique.length); unique.push(row); }
    else if (row.id === selectedId) unique[index] = row;
  }
  return unique;
}

function cachedReplyParent(row) {
  const value = typeof row.in_reply_to === "string" ? row.in_reply_to.trim() : "";
  const messageId = value.startsWith("<") && value.endsWith(">") ? value.slice(1, -1) : value;
  if (!/^[^<>\s\x00-\x1f@]+@[^<>\s\x00-\x1f@]+$/.test(messageId)) return null;
  const rows = db.cachedParentCandidates(row.account_id, messageId, 101);
  if (rows.length > 100) return null;
  const matches = conversationRows(rows, row.id);
  const parent = matches[0];
  return matches.length === 1 && parent.id !== row.id
    ? { id: parent.id, accountId: parent.account_id, threadId: parent.thread_id }
    : null;
}

function parseUnsubscribeMetadata(row) {
  try { return JSON.parse(row?.list_unsubscribe_json || "null"); }
  catch { return null; }
}

function unsubscribeSource(params) {
  const row = db.messageById(params.emailId);
  const account = db.accountById(params.accountId);
  if (!row || !account || row.account_id !== account.id || row.is_draft || row.draft_pending) return null;
  actions.assertIdentityReady(row.id);
  return { accountId: account.id, emailId: row.id, accountEmail: account.email,
    sender: row.from_addr || "", metadata: parseUnsubscribeMetadata(row),
    // Bind native review to the mailbox incarnation and exact provider delivery.
    // A reconnect, move, changed source or account replacement invalidates it.
    identity: JSON.stringify([account.id, account.created_at, accountEpochs.get(account.id) || 0,
      account.auth_kind, account.mail_transport, account.gmail_generation, account.username,
      account.imap_host, account.imap_port, account.imap_tls, row.id, row.folder_path,
      row.uid, row.uid_validity, row.gmail_id, row.rfc_message_id, row.from_addr]) };
}

async function confirmUnsubscribe(review, sender) {
  if (!sender || sender.isDestroyed?.()) return false;
  const { dialog, BrowserWindow } = require("electron");
  const win = BrowserWindow.fromWebContents(sender);
  if (!win || win.isDestroyed()) return false;
  const display = text => String(text || "").replace(/[\x00-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]/g, " ").slice(0, 500);
  const mailto = review.kind === "mailto", oneclick = review.kind === "oneclick";
  const detail = [
    `Mailbox: ${display(review.accountEmail)}`,
    `Sender: ${display(review.sender)}`,
    `Destination: ${display(review.destination)}`,
    ...(!mailto && review.secure === false ? ["Warning: this destination uses unencrypted HTTP."] : []),
    "",
    ...(review.fallbackReason ? [review.fallbackReason, ""] : []),
    oneclick ? "Read and verify the complete original message (IMAP streaming up to 64 MiB; Gmail bounded download up to 35 MiB) using its DKIM signature and both unsubscribe headers. Only if verified, send a credential-free HTTPS unsubscribe POST to this destination. No redirects or automatic retries. A successful response means accepted request, not confirmed removal."
      : mailto ? "Prepare an unsubscribe email in Morrow Mail. Review its recipient, subject and message before choosing Send. Nothing is sent now."
      : "Open the sender's unsubscribe link in your default browser. It may require more steps. Your browser may use its signed-in session and follow redirects; Morrow Mail cannot verify the final website or confirm that you are unsubscribed.",
    "",
    "The sender supplied this destination. Continue only if you trust it. No messages are deleted or marked as spam.",
  ].join("\n");
  const chosen = await dialog.showMessageBox(win, { type: "question", title: "Review unsubscribe",
    message: oneclick ? "Verify and request one-click unsubscribe?" : mailto ? "Prepare an unsubscribe email?" : "Open the unsubscribe website?", detail,
    buttons: ["Cancel", oneclick ? "Verify and unsubscribe" : mailto ? "Review email" : "Open website"], defaultId: 0, cancelId: 0, noLink: true });
  return chosen?.response === 1 && !sender.isDestroyed?.() && !win.isDestroyed();
}

async function verifyUnsubscribeOriginal(params, initial) {
  const row = db.messageById(params.emailId);
  if (!row || row.account_id !== params.accountId || !(row.uid > 0 && row.uid_validity > 0)) return { verified: false };
  const account = bindAccount(db.accountById(params.accountId));
  const stamp = JSON.stringify([initial.identity, initial.metadata, initial.accountEmail, initial.sender]);
  let expired = false, timer;
  const controller = new AbortController();
  const check = () => {
    controller.signal.throwIfAborted();
    const latest = unsubscribeSource(params);
    if (expired || JSON.stringify([latest?.identity, latest?.metadata, latest?.accountEmail, latest?.sender]) !== stamp) throw new Error("Unsubscribe source changed.");
    assertAccountCurrent(account);
  };
  // A timed-out mailbox-lane task can no longer produce proof or cause a POST.
  const work = exclusive(account.id, async () => {
    check();
    const secret = await secretFor(account); check();
    const proof = await withMailClient(account, secret,
      client => remote.withUnsubscribeSource(client, row,
        { maxBytes: 64 * 1024 * 1024, check, signal: controller.signal },
        source => require("./unsubscribe-dkim").verifyOneClick(source, { signal: controller.signal })),
      { signal: controller.signal, check });
    check(); return proof;
  });
  try {
    return await Promise.race([work, new Promise(resolve => {
      timer = setTimeout(() => { expired = true; controller.abort(); resolve({ verified: false }); }, 60000);
    })]);
  } finally { clearTimeout(timer); expired = true; controller.abort(); }
}

const unsubscribeMessage = listUnsubscribe.createUnsubscriber({ resolve: unsubscribeSource,
  confirm: confirmUnsubscribe,
  verifyOneClick: verifyUnsubscribeOriginal,
  postUnsubscribe: (url, options) => require("./unsubscribe-post").postUnsubscribe(url, options),
  openExternal: url => require("electron").shell.openExternal(url),
});

async function unsubscribeAnswer(params, event) {
  try { return ok(await unsubscribeMessage(params, event?.sender)); }
  catch { return fail("unsubscribe", "The unsubscribe action could not be prepared. No automatic retry was made."); }
}

function isSystemDraftFolder(accountId, folderPath) {
  const folder = db.folderByPath(accountId, folderPath);
  const role = String(folder?.well_known || "").trim().toLowerCase().replace(/[\s_-]/g, "");
  return (role === "draft" || role === "drafts") && !remote.isAllMail(folder);
}

const dsnReviewKey = crypto.randomBytes(32);

function dsnFolder(account, role, gmailLabel) {
  const folder = db.folderByWellKnown(account.id, role);
  return folder && !remote.isAllMail(folder) && (account.mail_transport !== "gmail_api" || folder.provider_id === gmailLabel) ? folder : null;
}

function dsnInFolder(account, row, folder, allowLocal = false) {
  if (!folder || !row || row.account_id !== account.id || row.folder_path !== folder.path || row.is_draft || row.draft_pending) return false;
  if (allowLocal && row.uid === 0) return row.uid_validity === 0 && row.date_source === "local";
  if (row.uid <= 0 || row.uid_validity <= 0) return false;
  if (account.mail_transport !== "gmail_api") return row.uid_validity === folder.uid_validity;
  const mapping = row.gmail_id && db.gmailMap(account.id, row.gmail_id);
  const labels = db.jsonList(mapping?.labels_json);
  return row.uid_validity === account.gmail_generation && mapping?.local_uid === row.uid
    && labels.includes(folder.provider_id) && !labels.some(label => ["TRASH", "SPAM", "DRAFT"].includes(label));
}

function dsnSnapshot(row) {
  return [row.id, row.folder_path, row.uid, row.uid_validity, row.gmail_id, row.rfc_message_id, row.dsn_redraft_json,
    row.date_iso, row.date_source, row.from_addr, db.maxActionGeneration(row.id)];
}

function dsnRedraftAnswer(params, event) {
  const owner = event?.sender;
  if (!owner || !event.senderFrame || event.senderFrame !== owner.mainFrame || owner.isDestroyed?.()) {
    return fail("dsn_reader", "Open the report in the Inbox reader to review a corrected draft.");
  }
  const saving = params?.action === "save";
  const validKey = value => typeof value === "string" && value.length > 0 && value.length <= 200;
  if ((!saving && params?.action !== "review") || !validKey(params.accountId) || !validKey(params.emailId)) {
    return fail("invalid", "Open the report in the Inbox reader to start a new review.");
  }
  const manual = message => fail("dsn_manual", message);
  const account = db.accountById(params.accountId);
  const report = db.messageById(params.emailId);
  const evidence = dsn.parse(report?.dsn_redraft_json);
  if (!account || params.bodyEpoch !== (accountEpochs.get(account.id) || 0) || evidence?.kind !== "report"
    || !dsnInFolder(account, report, dsnFolder(account, "inbox", "INBOX"))) {
    return manual("This report is no longer available in the original Inbox. Reopen it after syncing the mailbox.");
  }
  if (report.body_complete && !report.body_warning && evidence.delayed && dsn.mailbox(evidence.notified)) {
    try { composeIdentity.outgoingIdentity(account, evidence.notified); }
    catch { return manual("The report was addressed to a different mailbox. Review it manually."); }
    return fail("dsn_delayed", "Delivery is delayed. The mail service may retry. Wait for a final delivery report.");
  }
  if (!report.body_complete || report.body_warning || !dsn.messageId(evidence.id) || !dsn.mailbox(evidence.failed) || !dsn.mailbox(evidence.notified)) {
    return manual("The report does not establish one permanent invalid address and one original Message-ID. If its download is incomplete, retry it. Otherwise, review the delivery failure manually.");
  }
  const sent = dsnFolder(account, "sentitems", "SENT");
  const gmail = account.mail_transport === "gmail_api";
  const original = sent && db.uniqueSentByRfc(account.id, sent.path, evidence.id);
  if (!dsnInFolder(account, original, sent, true)) {
    return manual("A unique original could not be verified in this mailbox’s Sent folder. Sync Sent or review the report manually.");
  }
  try {
    actions.assertIdentityReady(report.id);
    actions.assertIdentityReady(original.id);
  } catch { return manual("Wait for the message move or removal to settle, then reopen the report."); }
  const source = dsn.parse(original.dsn_redraft_json);
  const expectsHtml = source?.body === "html" || source?.body === "both";
  const htmlBody = expectsHtml ? original.html_body : null;
  const hasPlain = source?.body === "text" || source?.body === "both";
  const body = hasPlain ? original.text_body : plainFromHtml(htmlBody);
  if (original.has_attachments || original.attachments_json !== "[]") {
    return manual("The original has attachments or its file list is unavailable. Review the original and prepare any replacement manually.");
  }
  if (source?.kind !== "original" || !Array.isArray(source.recipients) || !original.body_complete || original.body_warning || !body?.trim() || (expectsHtml && !htmlBody?.trim())) {
    return manual("The original’s complete content could not be verified. Reload it in Sent, then reopen this review.");
  }
  const old = evidence.failed.toLowerCase();
  const sentAt = Date.parse(original.date_iso), reportedAt = Date.parse(report.date_iso);
  if (!source.recipients.includes(old) || !(sentAt > 0 && reportedAt > 0) || !["header", "local"].includes(original.date_source)
    || !["header", "received"].includes(report.date_source) || Math.floor(sentAt / 1000) > Math.floor(reportedAt / 1000)) {
    return manual("The failed address or the timing does not match the Sent message. Review the delivery failure manually.");
  }
  const from = dsn.mailbox(original.from_address);
  const name = original.from_display_name;
  let identity;
  try {
    if (!from || typeof name !== "string" || /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/u.test(name)) throw Error();
    identity = composeIdentity.outgoingIdentity(account, from, name);
  } catch { return manual("The original From identity is unavailable for this mailbox. Review the Sent message and its sender manually."); }
  if (![account.email.toLowerCase(), identity.fromAddress].includes(evidence.notified.toLowerCase())) {
    return manual("The report was addressed to a different mailbox. Review the delivery failure manually.");
  }
  const drafts = dsnFolder(account, "drafts", "DRAFT");
  if (!drafts) return manual("This mailbox has no verified Drafts folder. Sync its folders before trying again.");
  const draftId = "m-dsn-" + crypto.createHash("sha256").update(JSON.stringify([account.id, account.created_at,
    gmail ? [report.gmail_id] : [report.folder_path, report.uid, report.uid_validity]])).digest("hex").slice(0, 32);
  const subject = original.subject;
  if (/[\x00-\x1f\x7f-\x9f\u2028\u2029]/.test(subject)) return manual("The original subject could not be verified. Review the Sent message manually.");
  const review = crypto.createHmac("sha256", dsnReviewKey).update(JSON.stringify([owner.id, params.bodyEpoch, account.id, account.email,
    attachmentConnection(account), dsnSnapshot(report), dsnSnapshot(original), drafts.path, identity, subject, body, htmlBody,
    original.to_json, original.cc_json, original.bcc_json])).digest("hex");
  if (saving && params.review !== review) return fail("dsn_changed", "The mailbox, report or original changed. Close this review and open it again.");
  const existing = db.messageById(draftId, { headersOnly: true });
  if (existing) {
    if (existing.account_id !== account.id || existing.folder_path !== drafts.path || !existing.is_draft) {
      return manual("The earlier corrected draft is no longer in Drafts. Review it manually.");
    }
    return ok({ accountId: account.id, draftId, alreadySaved: true });
  }
  if (!saving) return ok({ review, mailbox: account.email, ...identity, date: original.date_iso, subject, body, htmlBody,
    failedAddress: evidence.failed });
  const to = dsn.mailbox(typeof params.to === "string" ? params.to.replace(/^ +| +$/g, "") : "");
  if (params.confirmed !== true || !to || to.toLowerCase() === old) {
    return fail("invalid_recipient", "Enter one different email address and confirm that you checked it in an independent directory.");
  }

  // Validation and the local draft commit are synchronous. The report and Sent
  // message are read-only source material; ordinary draft upload is a separate action.
  const now = new Date();
  try {
    db.insertMessage({ id: draftId, accountId: account.id, folderPath: drafts.path, rfcMessageId: rfcMessageId(account.email),
      from: identity.fromAddress, fromDisplayName: identity.fromDisplayName, to: [to], subject, textBody: body, htmlBody,
      snippet: decoding.snippet(body.replace(/\s+/g, " ").trim()), date: now.toISOString(), listSortTs: now.getTime(),
      isDraft: true, draftPending: true, bodyComplete: true, dsnRedraft: dsn.DRAFT, recipientHeaders: { replyTo: [] } });
  } catch { return fail("dsn_save", "The corrected draft could not be saved on this computer. Try again from the Inbox reader."); }
  try { emitAccounts(); } catch { /* the draft is already durable */ }
  return ok({ accountId: account.id, draftId });
}

function detailOf(row, generations, memberships) {
  const includeDraftTo = row.is_draft === 1 && isSystemDraftFolder(row.account_id, row.folder_path);
  const redraft = dsn.parse(row.dsn_redraft_json);
  const reportAccount = redraft?.kind === "report" && db.accountById(row.account_id);
  const presented = decoding.presentation(row, textEncoding.presentMessage({
    subject: row.subject || "",
    htmlBody: row.html_body,
    textBody: row.text_body,
  }, { preserveDecoded: redraft?.kind === "draft" || Number(row.uid) > 0 && !row.draft_pending }));
  const metadata = listRow(row, generations, memberships, includeDraftTo);
  return {
    ...metadata,
    headerTimes: {
      sent: row.date_source === "header" ? row.date_iso : null,
      received: metadata.received,
    },
    subject: presented.subject,
    htmlBody: presented.htmlBody,
    textBody: presented.textBody,
    encodingWarning: presented.warning,
    dsnRedraftAvailable: !!(reportAccount && dsnInFolder(reportAccount, row, dsnFolder(reportAccount, "inbox", "INBOX"))),
    bodyMetadataVersion: bodyVersion,
    fromAddress: composeIdentity.savedAddress(row),
    ...(row.is_draft ? { draftRevision: db.draftRevision(row), draftPending: !!row.draft_pending,
      fromDisplayName: composeIdentity.savedName(row) } : {}),
  };
}

function bodyAvailability(row) {
  return { accountId: row.account_id, emailId: row.id, bodyEpoch: accountEpochs.get(row.account_id) || 0, bodyVersion,
    bodyComplete: row.body_complete === 1, hasBody: usableStoredBody(row),
    bodyWarning: row.body_warning || "",
    encodingWarning: decoding.presentation(row, { htmlBody: row.html_body, textBody: row.text_body }).warning };
}

function cachedBody(row) {
  // Only visible consumers request this snapshot. Include current draft/inline
  // attachment and sender metadata; notifications themselves remain body-free.
  return detailOf(row);
}

function summaryMessage(params) {
  const row = db.messageById(params.emailId);
  if (!row || row.account_id !== params.accountId || !db.accountById(row.account_id)) {
    throw Object.assign(new Error("That message is no longer in this mailbox."), { code: "email-gone" });
  }
  if (params.bodyEpoch !== (accountEpochs.get(row.account_id) || 0)) {
    throw Object.assign(new Error("The mailbox connection changed. Reopen the message."), { code: "message_changed" });
  }
  return cachedBody(row);
}

function localLinkSource({ accountId, messageId, bodyEpoch }, proofOnly = false) {
  if (bodyEpoch !== undefined && bodyEpoch !== (accountEpochs.get(accountId) || 0)) return null;
  if (accountId === localFolders.ACCOUNT_ID && localFolders.isMessage(messageId)) {
    const email = localArchive().verify(messageId);
    if (email.folderId === localFolders.TRASH_ID) return null;
    return { email, identity: [accountId, messageId, email.folderId, email.textBody, email.htmlBody] };
  }
  const account = db.accountById(accountId);
  const row = account && (proofOnly ? db.messageIdentityMetadata(messageId) : db.messageById(messageId));
  if (!row || row.account_id !== accountId || account.auth_error || row.is_draft || row.draft_pending ||
      !Number.isSafeInteger(row.uid) || row.uid <= 0 || !Number.isSafeInteger(row.uid_validity) || row.uid_validity <= 0) return null;
  const folder = db.folderByPath(accountId, row.folder_path);
  if (!folder || ["trash", "deleteditems", "junk", "junkemail", "spam"].includes(
    String(folder.well_known || "").toLowerCase().replace(/[\s_-]/g, "")
  )) return null;
  actions.assertIdentityReady(messageId);
  if (account.mail_transport === "gmail_api") {
    const mapping = row.gmail_id && db.gmailMap(accountId, row.gmail_id);
    const labels = db.jsonList(mapping?.labels_json);
    if (!mapping || mapping.local_uid !== row.uid || row.uid_validity !== account.gmail_generation ||
        labels.some(label => ["TRASH", "SPAM", "DRAFT"].includes(label)) ||
        (!remote.isAllMail(folder) && (!folder.provider_id || !labels.includes(folder.provider_id)))) return null;
  } else if (row.uid_validity !== folder.uid_validity) return null;
  if (row.body_complete !== 1 || row.body_warning) return null;
  const email = proofOnly ? null : detailOf(row);
  const identity = [accountId, account.created_at, account.auth_kind, account.profile, account.username, account.imap_host,
    account.imap_port, account.imap_tls, account.mail_transport, messageId, row.folder_path, row.uid, row.uid_validity,
    row.gmail_id, row.rfc_message_id];
  return { email, identity };
}

function localMessageLinkProof(target, { metadataProof = false, verify = false } = {}) {
  let identity;
  const { accountId, messageId, bodyEpoch } = target;
  if (metadataProof && accountId === localFolders.ACCOUNT_ID && localFolders.isMessage(messageId)) {
    if (bodyEpoch !== undefined && bodyEpoch !== (accountEpochs.get(accountId) || 0)) return null;
    const archive = localArchive();
    const metadata = archive.originalMetadata(messageId);
    if (!metadata || metadata.folderId === localFolders.TRASH_ID) return null;
    if (verify) archive.verify(messageId);
    identity = [accountId, messageId, metadata.folderId, metadata.rawSha];
  } else {
    identity = localLinkSource(target, true)?.identity;
  }
  return identity ? crypto.createHash("sha256").update(JSON.stringify(identity)).digest("hex") : null;
}

function readLocalMessageLink(target) {
  const source = localLinkSource(target);
  return source ? ok({ email: source.email, isThread: false, threadMessages: [] }) : null;
}

function threadMeta(rows) {
  const threads = {};
  for (const email of rows) {
    const bucket = threads[email.threadId] || { messageCount: 0, unreadCount: 0, hasDraft: false };
    bucket.messageCount += 1;
    if (email.unread) bucket.unreadCount += 1;
    if (email.isDraft) bucket.hasDraft = true;
    threads[email.threadId] = bucket;
  }
  return threads;
}

function oneRetainId(value) {
  if (!Array.isArray(value) || !value.length) return null;
  const id = value[0];
  if (typeof id !== "string" || !id || id.length > 200) return null;
  return [id];
}

function queryFrom(params) {
  const query = params || {};
  let out = {
    accountId: query.accountId || null,
    folderId: query.folderId || null,
    folderKey: query.folderKey || null,
    mailboxes: Array.isArray(query.mailboxes) ? query.mailboxes : null,
    category: query.category || "all",
    filterUnread: query.filterUnread === true,
    retainIds: oneRetainId(query.retainIds),
    filterFlagged: query.filterFlagged === true,
    filterToMe: query.filterToMe === true,
    filterAttachments: query.filterAttachments,
    limit: query.limit,
    offset: query.offset,
    pageCursor: query.pageCursor,
    listFilter: listFilter.normalize(query.listFilter),
    sortBy: query.sortBy,
    sortDirection: query.sortDirection,
  };
  if (query.aggregateView === "starred" || query.aggregateView === "unread") {
    // An explicit account constraint must survive, including scoped callers.
    out.folderKey = null;
    out.folderId = query.aggregateView === "starred" ? virtuals.STARRED_ID : virtuals.UNREAD_ID;
    out.aggregateView = query.aggregateView;
  } else if (query.aggregateView === "sent" || query.aggregateView === "drafts") {
    // Resolve the saved well-known role independently for each account.
    out.folderKey = query.aggregateView;
    out.folderId = null;
    out.mailboxes = null;
  }
  const recipient = query.exactRecipient;
  if (recipient && ["to", "cc", "either"].includes(recipient.field)) {
    const { bareAddress } = require("./sender-header");
    const address = bareAddress(recipient.address);
    const folder = out.accountId && out.folderId && db.folderByPath(out.accountId, out.folderId);
    if (address && (query.aggregateView === "sent"
        || ["inbox", "sentitems"].includes(folder?.well_known) || folder?.path.toUpperCase() === "INBOX")) {
      out.exactRecipient = { address, field: recipient.field };
    }
  }
  out = virtuals.apply(out);
  if (!out.folderKey && out.folderId && !out.accountId && KEY_TO_WELL[out.folderId]) {
    out.folderKey = out.folderId;
    out.folderId = null;
  }
  // Derive To matching from the saved folder role and the effective list scope.
  out.includeDraftTo = query.aggregateView === "drafts" || (
    !!out.accountId && !!out.folderId && !out.folderKey && !out.mailboxes?.length
    && isSystemDraftFolder(out.accountId, out.folderId)
  );
  if (query.beforeDate) {
    const ts = Date.parse(query.beforeDate);
    if (Number.isFinite(ts)) out.beforeTs = ts;
  }
  return out;
}

function windowOpen(folder, days = syncHorizonDays()) {
  if (!folder || Number(folder.window_done) !== 1) return false;
  if (folder.sync_horizon_days == null) return false;
  const horizon = Number(folder.sync_horizon_days);
  return Number.isFinite(horizon) && (horizon === 0 || (days !== 0 && horizon >= days));
}

function foldersInScope(query) {
  const source = query || {};
  const explicit = Array.isArray(source.mailboxes) ? source.mailboxes : [];
  let boxes = null;
  if (source.folderKey === "primary") boxes = explicit.length ? explicit : db.primaryMailboxes();
  else if (!source.folderKey && !source.folderId && explicit.length) boxes = explicit;
  if (boxes) {
    return boxes
      .map((entry) => db.folderByPath(entry.accountId || entry.account_id, entry.path))
      .filter(Boolean);
  }
  if (source.folderKey) {
    return db.pathsForKey(source.accountId, source.folderKey).map((entry) => db.folderByPath(entry.account_id, entry.path));
  }
  if (source.accountId && source.folderId) return [db.folderByPath(source.accountId, source.folderId)];
  return [];
}

function serverHasMore(query, days) {
  return foldersInScope(query).some((folder) => folder && !windowOpen(folder, days));
}

function synced(query, days) {
  const folders = foldersInScope(query);
  if (!folders.length) return true;
  return folders.every((folder) => windowOpen(folder, days));
}

function listPayload(params, allowRust) {
  const now = Date.now();
  const query = queryFrom(params);
  const offset = Number.isFinite(Number(query.offset)) ? Math.max(Math.floor(Number(query.offset)), 0) : 0;
  // A named folder combined with explicit mailbox pairs can repeat a row
  // across SQL branches. Keep the database's independent count for that form.
  const namedFolder = query.folderId || (query.folderKey && query.folderKey !== "primary");
  const firstFilterPage = (query.listFilter || query.exactRecipient) && offset === 0 && query.limit === 200
    && !(namedFolder && query.mailboxes?.length)
    ? db.selectMessages(query, { headersOnly: true, now }) : null;
  const completePage = firstFilterPage !== null && firstFilterPage.length < query.limit;
  const summary = completePage ? {
    total: firstFilterPage.length,
    oldest: firstFilterPage.length ? Math.min(...firstFilterPage.map(row => row.list_sort_ts)) : null,
  } : db.messageSummary(query, { now });
  const cursor = query.pageCursor;
  const cursorEligible = !query.listFilter && !query.exactRecipient && (!query.sortBy || query.sortBy === "date") && query.sortDirection !== "asc" && !query.filterUnread && !query.filterFlagged && typeof query.filterAttachments !== "boolean" && !query.beforeTs;
  const cursorValid = cursorEligible && cursor && cursor.version === summary.version && cursor.offset === offset
    && Number.isSafeInteger(cursor.ts) && typeof cursor.id === "string" && cursor.id.length > 0 && cursor.id.length <= 200;
  const pageQuery = cursorValid ? { ...query, offset: 0, beforeMessage: { ts: cursor.ts, id: cursor.id } } : query;
  function finish(stored) {
    const pageSize = stored.length;
    const retainId = query.retainIds && query.retainIds[0];
    // A read row can fall outside this page and still belong in the Unread list.
    if (!completePage && retainId && query.filterUnread === true && !stored.some((row) => row.id === retainId)) {
      const extra = db.selectMessages({
        ...query,
        offset: 0,
        limit: 1,
        filterUnread: false,
        retainIds: null,
        retainOnly: retainId,
      }, { headersOnly: true, now });
      if (extra.length) stored = stored.concat(extra);
    }
    const rows = listRows(stored, false, query.includeDraftTo);
    const total = summary.total;
    const days = syncHorizonDays();
    const oldest = summary.oldest;
    const moreInCache = offset + pageSize < total;
    const more = moreInCache || serverHasMore(query, days);
    return {
      emails: rows,
      threads: threadMeta(rows),
      hasMore: more,
      hasMoreBelow: more,
      hasMoreInCache: moreInCache,
      truncated: false,
      total,
      nextCursor: cursorEligible && moreInCache && stored.length ? { version: summary.version, offset: offset + stored.length,
        ts: stored.at(-1).list_sort_ts, id: stored.at(-1).id } : null,
      cursorReset: !!cursor && !cursorValid,
      syncedOldestDateTs: oldest,
      initialSyncDone: synced(query, days),
      pageToken: more ? String(oldest || offset) : null,
      geometry: { total, aboveTop: offset, pageSize },
    };
  }
  const useRust = allowRust && typeof query.accountId === "string" && typeof query.folderId === "string"
    && query.accountId && query.folderId && !query.folderKey && !query.mailboxes?.length && !query.aggregateView
    && !query.listFilter && !query.exactRecipient && !query.filterUnread && !query.filterFlagged && !query.filterToMe
    && typeof query.filterAttachments !== "boolean" && (!query.sortBy || query.sortBy === "date");
  const stored = firstFilterPage ?? db.selectMessages(pageQuery, {
    headersOnly: true, now,
    finishRustPage: useRust ? rows => rows ? finish(rows) : listPayload(params) : undefined,
  });
  return stored instanceof Promise ? stored : finish(stored);
}

function cachedList(params, allowRust) {
  const payload = listPayload(params, allowRust);
  function finish(result) {
    if (!params?.exactRecipient && !params?.cacheOnly && !params?.filterAttachments) scheduleVisibleBodyPrefetch(result.emails);
    return { ...result, sync: publicSync(params) };
  }
  return payload instanceof Promise ? payload.then(finish) : finish(payload);
}

async function secretFor(account, { forceRefresh = false, snapshot = false } = {}) {
  account = bindAccount(account);
  const revision = secrets.revision(account.id);
  function assertCurrent(expectedRevision) {
    assertAccountCurrent(account);
    const current = db.accountById(account.id);
    if (current.auth_kind !== account.auth_kind || current.mail_transport !== account.mail_transport
        || current.profile !== account.profile || current.username !== account.username || current.email !== account.email
        || current.gmail_generation !== account.gmail_generation
        || (expectedRevision != null && secrets.revision(account.id) !== expectedRevision)) {
      throw Object.assign(new Error("This mailbox connection changed. Try again with the current connection."), { code: "conflict" });
    }
  }
  const stored = await secrets.getPasswordAsync(account.id);
  assertCurrent(revision);
  if (!stored) {
    const error = new Error("The password for this account is not in the keychain. Connect the account again.");
    error.code = "auth";
    throw error;
  }
  if (account.auth_kind !== "oauth2") return stored;
  if (account.mail_transport === "gmail_api") {
    let grant; try { grant = JSON.parse(stored); } catch { grant = {}; }
    if (!oauthConfig.hasPurposeScopes(grant.grantedScopes || "", "google", "imap")) throw Object.assign(new Error("Gmail API mail permission is missing. Reconnect Google; cached work was retained."), { code: "scope_missing" });
  }
  let result;
  try { result = await oauth.accessTokenFor(account, stored, "imap", { forceRefresh }); } catch (error) {
    // A rejected renewal may belong to a grant replaced during the request.
    // Do not publish its sign-in failure against the new connection.
    assertCurrent(revision);
    if (oauthConfig.providerKey(account.profile) === "google") {
      let grant;
      try { grant = JSON.parse(stored); } catch { /* retain the original corrupt-secret diagnostic */ }
      if (grant && typeof grant === "object" && !Array.isArray(grant)) oauthConfig.requireGoogleGrantClient(grant);
    }
    throw error;
  }
  assertCurrent();
  // A failed synchronous reconnect may have restored the exact prior state.
  // Preserve that contract; pin this read window and compare the actual value.
  const latestRevision = secrets.revision(account.id);
  const latest = await secrets.getPasswordAsync(account.id);
  assertCurrent(latestRevision);
  if (latest !== stored) {
    const error = new Error("This mailbox connection changed. Try again with the current connection.");
    error.code = "conflict";
    throw error;
  }
  if (oauthConfig.providerKey(account.profile) === "google") {
    oauthConfig.requireGoogleGrantClient(JSON.parse(stored));
  }
  const deliver = token => snapshot ? { token, revision: secrets.revision(account.id) } : token;
  if (typeof result === "string") return deliver(result);
  if (result && result.store) {
    if (account.mail_transport === "gmail_api" && !oauthConfig.hasPurposeScopes(JSON.parse(result.store).grantedScopes || "", "google", "imap")) throw Object.assign(new Error("The refreshed Google grant is missing Gmail API mail permission. Reauthorize the mailbox."), { code: "scope_missing" });
    try { secrets.setPassword(account.id, result.store); } catch {
      throw Object.assign(new Error("The renewed connection could not be saved. Check secure-storage access and retry."), {
        code: "secure_storage_write", retryable: true,
      });
    }
    return deliver(result.token);
  }
  throw new Error("Could not refresh OAuth access token.");
}

/** @deprecated sync callers — use secretFor */
function passwordFor(account) {
  if (account.auth_kind === "oauth2") {
    const error = new Error("OAuth accounts need async secretFor()");
    error.code = "auth";
    throw error;
  }
  const password = secrets.getPassword(account.id);
  if (!password) {
    const error = new Error("The password for this account is not in the keychain. Connect the account again.");
    error.code = "auth";
    throw error;
  }
  return password;
}

function rememberSync(accountId, patch) {
  if (!accountId) return;
  try { require("../bot/observe").note(accountId, patch); } catch { /* the bridge is optional */ }
}

function emitFolderSync(accountId, folderPath, okFlag) {
  broadcast("mail:folderSyncCompleted", {
    accountId,
    folderId: folderPath,
    ok: okFlag === true,
    newThreadCount: 0,
  });
  const now = new Date().toISOString();
  const patch = { syncState: okFlag ? "idle" : "error", lastObservedAt: now, providerConnection: "unknown" };
  if (okFlag) patch.lastSuccessfulSyncAt = now;
  rememberSync(accountId, patch);
}

const activeFolder = new Map();
const backgroundCursor = new Map();
const syncGates = new Map();
const syncScopes = new Map();
const followupCoverage = new Map();
const followups = sentFollowup.createFollowups({
  db,
  selfAddresses: account => composeIdentity.accountIdentity(account).sendAs.map(identity => identity.email),
  hasCoverage: sentFollowupHasCoverage,
});

function noteFollowupCoverage(account, folderId, started, days, complete) {
  const key = JSON.stringify([account.id, folderId]);
  const folder = complete && db.folderByPath(account.id, folderId);
  if (!folder?.uid_validity || !windowOpen(folder, days)) {
    followupCoverage.delete(key);
    return;
  }
  followupCoverage.set(key, { started, since: windowStart(days, started), createdAt: account.created_at,
    epoch: accountEpochs.get(account.id) || 0, validity: folder.uid_validity });
}

function sentFollowupHasCoverage(account, sentAt, dueAt) {
  if (!bodyOnline || account.auth_error || !gateOpen(account.id)) return false;
  const folders = account.profile === "gmail" || account.mail_transport === "gmail_api"
    ? [db.folderByWellKnown(account.id, "all")].filter(Boolean)
    : db.foldersFor(account.id).filter(folder => !sentFollowup.excludedReplyFolders.has(folder.well_known));
  return folders.length > 0 && folders.every(folder => {
    const key = JSON.stringify([account.id, folder.path]);
    const proof = followupCoverage.get(key);
    const state = syncScopes.get(key)?.state;
    return proof && state !== "error" && state !== "paused" && proof.createdAt === account.created_at
      && proof.epoch === (accountEpochs.get(account.id) || 0) && proof.validity === folder.uid_validity
      && proof.started >= Math.max(sentAt, dueAt) && (proof.since == null || proof.since <= sentAt);
  });
}
let syncState = {
  state: "idle",
  phase: "idle",
  message: "Not synced yet",
  accountId: null,
  accountLabel: "",
  folderId: null,
  folderLabel: "",
  updatedAt: 0,
  lastSuccessAt: null,
  lastError: "",
  lastErrorAt: null,
  retrying: false,
  retryAt: null,
};

function syncLabels(extra) {
  const accountId = (extra && extra.accountId) || null;
  const folderId = (extra && extra.folderId) || null;
  let accountLabel = (extra && extra.accountLabel) || "";
  let folderLabel = (extra && extra.folderLabel) || "";
  try {
    if (!accountLabel && accountId) {
      const account = db.accountById(accountId);
      if (account) accountLabel = account.email || account.display_name || "";
    }
    const described = virtuals.get(folderId);
    if (described) {
      if (!folderLabel) folderLabel = described.name;
    } else if (accountId && folderId) {
      const folder = db.folderByPath(accountId, folderId);
      if (!folderLabel && folder && folder.name) folderLabel = folder.name;
      else if (!folderLabel) folderLabel = String(folderId);
    }
  } catch {
    // A missing mailbox still reports the phase.
  }
  return {
    accountId,
    accountLabel: accountLabel || "",
    folderId,
    folderLabel: folderLabel || "",
  };
}

function gmailSyncAccount(accountId) {
  try {
    const account = accountId && db.accountById(accountId);
    return !!(account && (account.profile === "gmail" || account.mail_transport === "gmail_api"));
  } catch {
    return false;
  }
}

function emitSync(state, extra) {
  const now = Date.now();
  const scopeKey = JSON.stringify([(extra && extra.accountId) || "", (extra && extra.folderId) || ""]);
  const prev = syncScopes.get(scopeKey) || {};
  const message = debugLog.redactDebugText((extra && extra.message) || (
    state === "syncing" ? "Syncing…"
      : state === "paused" ? "Paused for rate limit"
        : state === "done" ? "Sync done"
          : "Sync failed"
  ));
  const place = syncLabels(extra);
  const phase = (extra && extra.phase) || (
    state === "syncing" ? "fetching"
      : state === "paused" ? "paused"
        : state === "error" ? "error"
          : "done"
  );
  syncState = {
    state,
    phase,
    message,
    accountId: place.accountId,
    accountLabel: place.accountLabel,
    folderId: place.folderId,
    folderLabel: place.folderLabel,
    updatedAt: now,
    lastSuccessAt: state === "done" && place.accountId && place.folderId ? now : (prev.lastSuccessAt || null),
    lastError: state === "error" ? message : (prev.lastError || ""),
    lastErrorAt: state === "error" ? now : (prev.lastErrorAt || null),
    retrying: state === "error" && !!(extra && extra.retrying),
    retryAt: state === "error" && extra && extra.retryAt ? extra.retryAt : null,
  };
  syncScopes.set(scopeKey, syncState);
  const debugPlace = gmailSyncAccount(place.accountId) ? [] : [place.accountLabel, place.folderLabel];
  debugLog.note("sync", [state, phase, ...debugPlace, message].filter(Boolean).join(" · "));
  broadcast("mail:syncStatus", syncState);
  const accountId = syncState.accountId;
  if (!accountId) return;
  const gate = syncGates.get(accountId);
  rememberSync(accountId, {
    syncState: state === "paused" ? "paused" : state === "syncing" ? "syncing" : state === "done" ? "idle" : "error",
    lastObservedAt: new Date().toISOString(),
    pausedUntil: state === "paused" && gate ? new Date(gate.until).toISOString() : null,
    providerConnection: "unknown",
  });
}

function publicSync(params) {
  if (!db.listAccountRows().length) return { state: "idle", message: "No account connected", lastSuccessAt: null };
  const accountId = params && params.accountId;
  const folderId = params && params.folderId;
  const described = virtuals.get(folderId);
  if (described) {
    return {
      ...syncLabels(params),
      state: "idle",
      phase: "idle",
      message: described.syncMessage,
      lastSuccessAt: null,
      lastError: "",
    };
  }
  if (!accountId || !folderId) return { ...syncState };
  const saved = syncScopes.get(JSON.stringify([accountId, folderId]));
  const gate = syncGates.get(accountId);
  if (gate && gate.until > Date.now()) return { ...(saved || {}), ...syncLabels(params), state: "paused", message: gate.message || "Paused by the provider", retryAt: gate.until, retrying: false };
  if (saved) return { ...saved };
  const folder = db.folderByPath(accountId, folderId);
  const lastSuccessAt = folder && windowOpen(folder) ? folder.synced_at : null;
  return { ...syncLabels(params), state: lastSuccessAt ? "done" : "idle", lastSuccessAt,
    message: lastSuccessAt ? "Folder checked" : "Not synced yet" };
}

function noteActive(accountId, folderId) {
  if (accountId && folderId) activeFolder.set(accountId, folderId);
}

function batchSize(account) {
  return account && account.profile === "outlook" ? OUTLOOK_BATCH : HEADER_BATCH;
}

function maxUid(uids, floor = 0) {
  let cursor = floor;
  for (const uid of uids || []) if (uid > cursor) cursor = uid;
  return cursor;
}

function windowStart(days, now = Date.now()) {
  return days === 0 ? null : now - days * DAY_MS;
}

function pageDelayMs() {
  const raw = process.env.MORROW_PAGE_DELAY_MS;
  if (raw != null && raw !== "" && Number.isFinite(Number(raw)) && Number(raw) >= 0) return Number(raw);
  return PAGE_DELAY_MS;
}

function tickMs() {
  const raw = process.env.MORROW_SYNC_TICK_MS;
  if (raw != null && raw !== "" && Number.isFinite(Number(raw)) && Number(raw) >= 0) return Number(raw);
  return TICK_MS;
}

function sleep(ms) {
  if (!ms) return Promise.resolve();
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function gateOpen(accountId) {
  const row = syncGates.get(accountId);
  return !row || row.until <= Date.now();
}

function idlePush(accountId) {
  if (!idleController || !idleController.healthy(accountId)) return "polling";
  return "push";
}

function pauseIdle(accountId) {
  if (idleController) idleController.notePause(accountId);
}

function noteRateLimit(accountId, error) {
  const row = syncGates.get(accountId) || { until: 0, strikes: 0 };
  row.strikes += 1;
  const hinted = http.retryAfterMs(error);
  const wait = http.quotaPauseMs(row.strikes, hinted);
  row.until = Date.now() + wait;
  row.message = gmailDiagnosticMessage(error);
  syncGates.set(accountId, row);
  emitSync("paused", { accountId, message: row.message || "Paused for rate limit" });
  pauseIdle(accountId);
  return row;
}

function noteStorm(accountId) {
  syncGates.set(accountId, { until: Date.now() + STORM_MS, strikes: 3 });
  emitSync("paused", { accountId, message: "Paused after a mailbox reset" });
  pauseIdle(accountId);
}

function clearStrikes(accountId) {
  const row = syncGates.get(accountId);
  if (row) row.strikes = 0;
}

const syncCredentialScope = new AsyncLocalStorage();
const syncErrorText = new WeakMap();

function withSyncSecret(account, secret, work) {
  return syncCredentialScope.run({ accountId: account.id, secret }, async () => {
    try { return await work(); }
    catch (error) {
      if (error && typeof error === "object") syncErrorText.set(error, remote.explain(error, secret, account));
      throw error;
    }
  });
}

// A supplier owns only revisions produced by its own durable renewals. Each
// request rereads the store; reconnects and removal retire the entire session.
function gmailTokenSupplier(account) {
  account = bindAccount(account);
  let revision = secrets.revision(account.id);
  const googleClientId = oauthConfig.loadGoogleClient()?.clientId;
  const check = () => {
    assertAccountCurrent(account);
    oauthConfig.requireGoogleGrantClient({ googleClientId });
    const current = db.accountById(account.id);
    if (current.auth_kind !== account.auth_kind || current.mail_transport !== account.mail_transport
        || current.profile !== account.profile || current.username !== account.username || current.email !== account.email
        || current.gmail_generation !== account.gmail_generation
        || secrets.revision(account.id) !== revision) {
      throw Object.assign(new Error("This mailbox connection changed. Retry with the current connection."), { code: "conflict", operationIssued: false });
    }
  };
  let tail = Promise.resolve();
  const accessToken = (options = {}) => {
    const work = tail.then(async () => {
      check();
      const read = async forceRefresh => {
        const value = await secretFor(account, { forceRefresh, snapshot: true });
        assertAccountCurrent(account);
        if (secrets.revision(account.id) !== value.revision) throw Object.assign(new Error("This mailbox connection changed. Retry with the current connection."), { code: "conflict", operationIssued: false });
        revision = value.revision;
        check();
        return value.token;
      };
      let token = await read(false);
      // Another queued request may already have renewed this rejected token.
      if (options.forceRefresh && token === options.rejectedToken) token = await read(true);
      return token;
    });
    tail = work.then(() => {}, () => {});
    return work;
  };
  return { accessToken, check };
}

function withMailClient(account, password, work, options = {}) {
  if (account.mail_transport !== "gmail_api") return remote.withClient(account, password, work, options);
  const supplier = gmailTokenSupplier(account);
  return remote.withClient(account, password, work, { ...options, ...supplier,
    check() { supplier.check(); options.check?.(); } });
}

// Call inside the mailbox lane, immediately before each new connection. Do not
// retain a token across queue waits or folder-walk yields (including sleep).
async function withSyncClient(account, work) {
  let password = await secretFor(account);
  const revision = secrets.revision(account.id);
  try {
    return await withMailClient(account, password, client => withSyncSecret(account, password, () => work(client)), {
      refreshAuthentication: account.auth_kind === "oauth2" && account.profile === "outlook" ? async () => {
        assertAccountCurrent(account);
        if (secrets.revision(account.id) !== revision) {
          throw Object.assign(new Error("This mailbox connection changed. Retry with the current connection."), { code: "conflict" });
        }
        password = await secretFor(account, { forceRefresh: true });
        return password;
      } : undefined,
    });
  } catch (error) {
    if (error && typeof error === "object") syncErrorText.set(error, remote.explain(error, password, account));
    throw error;
  }
}

function explainSyncError(account, error, secret) {
  if (/^secure_storage_/.test(error?.code || "")) {
    return "Secure storage is temporarily unavailable. Check access and retry.";
  }
  const active = syncCredentialScope.getStore();
  const usedSecret = secret || (active?.accountId === account?.id ? active.secret : "");
  return usedSecret ? remote.explain(error, usedSecret, account) : syncErrorText.get(error) || remote.explain(error, "", account);
}

// One schedule per failure. The folder catch sets syncReported before rethrowing
// so an outer catch does not consume the next delay. The mark stays on that
// throw only as a signal; a later attempt may reuse the same Error object.
function planSyncFailure(account, error, secret) {
  if (!account || !account.id) return { kind: "none", message: remote.explain(error) };
  if (http.isRateLimit(error)) return { kind: "rate", message: "Paused for rate limit" };
  const message = explainSyncError(account, error, secret);
  const gmailDiagnostic = gmailDiagnosticMessage(error);
  const stickyAuth = gmailDiagnostic ? error.code === "auth" || error.code === "scope_missing" : syncRetry.isStickyAuthSyncError(message, error);
  if (account.auth_error || stickyAuth) {
    syncRetryScheduler.clear(account.id);
    if (!account.auth_error) db.setAuthError(account.id, message);
    return { kind: "auth", message: gmailDiagnostic || account.auth_error || message };
  }
  const scheduled = syncRetryScheduler.noteFailure(account.id, message, { stickyAuth: false });
  return {
    kind: "error",
    message,
    retrying: scheduled.retry === true,
    retryAt: scheduled.retryAt,
    exhausted: scheduled.exhausted === true,
  };
}

function reportSyncFailure(account, error, extra) {
  const plan = planSyncFailure(account, error, extra && extra.secret);
  if (plan.kind === "rate") {
    if (account && account.id) {
      noteRateLimit(account.id, error);
      syncRetryScheduler.clear(account.id);
    }
    return plan;
  }
  if (plan.kind !== "error") {
    if (plan.kind === "auth" && (extra?.emitAuth || gmailDiagnosticMessage(error)) && account && account.id && syncState.state !== "paused") {
      emitSync("error", {
        accountId: account.id,
        folderId: extra && extra.folderId,
        message: plan.message,
        retrying: false,
      });
    }
    return plan;
  }
  if (!account || !account.id || syncState.state === "paused") return plan;
  emitSync("error", {
    accountId: account.id,
    folderId: extra && extra.folderId,
    message: plan.message,
    retrying: plan.retrying,
    retryAt: plan.retryAt,
  });
  return plan;
}

function localInboxRules(account) {
  return inboxRules.backendFor(account) === "imap";
}

function resetWindow(accountId, folderPath, found) {
  flagCursors.delete(JSON.stringify([accountId, folderPath]));
  const folder = db.folderByPath(accountId, folderPath);
  db.applyFolderSync(accountId, folderPath, {
    messages: [],
    validity: found.validity,
    exists: found.exists,
    unseen: found.unseen,
    windowDone: false,
    horizonDays: null,
    uidCursor: 0,
  });
  if (folder && folder.well_known === "inbox") db.resetInboxRuleWatermarks(accountId);
}

async function bootstrapFolder(client, account, folderPath, started, days, limits) {
  const start = windowStart(days, started);
  const criteria = start == null ? { all: true } : { since: new Date(start) };
  const size = batchSize(account);
  const pageCap = limits && limits.oneBatch ? 1 : MAX_PAGES;
  const deadline = limits && Number.isFinite(limits.deadline) ? limits.deadline : started + tickMs();
  let pages = 0;
  while (pages < pageCap) {
    assertAccountCurrent(account);
    if (pages > 0 && Date.now() >= deadline) break;
    const found = await remote.searchUids(client, folderPath, criteria);
    assertAccountCurrent(account);
    const folder = db.folderByPath(account.id, folderPath);
    if (folder && folder.uid_validity && found.validity && folder.uid_validity !== found.validity) {
      resetWindow(account.id, folderPath, found);
      noteStorm(account.id);
      return { paused: true, bootstrapped: false };
    }
    const missing = db.missingUidsFor(account.id, folderPath, found.uids, found.validity);
    const cursor = maxUid(found.uids);
    if (!missing.length) {
      await db.applyFolderSyncAsync(account.id, folderPath, {
        messages: [],
        validity: found.validity,
        exists: found.exists,
        unseen: found.unseen,
        uids: found.uids,
        retainOlderThan: start,
        windowDone: true,
        horizonDays: days,
        uidCursor: cursor,
      }, () => assertAccountCurrent(account));
      return { paused: false, bootstrapped: true, followupComplete: true };
    }
    if (pages > 0) await sleep(pageDelayMs());
    assertAccountCurrent(account);
    const page = missing.slice(0, size);
    const fetched = await remote.fetchMessages(client, folderPath, page);
    assertAccountCurrent(account);
    if (fetched.validity && found.validity && fetched.validity !== found.validity) {
      resetWindow(account.id, folderPath, fetched);
      noteStorm(account.id);
      return { paused: true, bootstrapped: false };
    }
    const highest = Math.max(Number(folder && folder.uid_cursor) || 0, ...page);
    const finished = missing.length <= size;
    await db.applyFolderSyncAsync(account.id, folderPath, {
      messages: fetched.messages,
      ...(Array.isArray(fetched.flags) && fetched.flags.length ? { flags: fetched.flags } : {}),
      validity: fetched.validity || found.validity,
      exists: found.exists,
      unseen: found.unseen,
      uids: found.uids,
      retainOlderThan: start,
      windowDone: finished,
      ...(finished ? { horizonDays: days } : {}),
      uidCursor: finished ? cursor : highest,
    }, () => assertAccountCurrent(account));
    emitFolderSync(account.id, folderPath, true);
    broadcast("mail:emailsUpdated", { accountId: account.id, folderId: folderPath, folderIds: [folderPath] });
    pages += 1;
    if (missing.length <= size) {
      return { paused: false, bootstrapped: true,
        followupComplete: page.every(uid => fetched.messages.some(message => message.uid === uid)) };
    }
  }
  return { paused: false, bootstrapped: false };
}

async function warmFolder(client, account, folder, started, days, limits) {
  let next = Number(folder.uid_cursor) || 0;
  const start = windowStart(days, started);
  const criteria = start == null ? {} : { since: new Date(start) };
  const pageCap = limits && limits.oneBatch ? 1 : REFRESH_PAGES.length;
  const deadline = limits && Number.isFinite(limits.deadline) ? limits.deadline : started + tickMs();
  let backlog = false;
  let completePages = true;
  for (let index = 0; index < pageCap; index += 1) {
    assertAccountCurrent(account);
    if (index > 0 && Date.now() >= deadline) break;
    const found = await remote.searchUids(client, folder.path, { uid: `${next + 1}:*`, ...criteria });
    assertAccountCurrent(account);
    if (folder.uid_validity && found.validity && folder.uid_validity !== found.validity) {
      resetWindow(account.id, folder.path, found);
      noteStorm(account.id);
      return { paused: true, bootstrapped: false };
    }
    const fresh = found.uids.filter((uid) => uid > next).sort((a, b) => a - b);
    if (!fresh.length) break;
    if (index > 0) await sleep(pageDelayMs());
    assertAccountCurrent(account);
    const page = fresh.slice(0, REFRESH_PAGES[index]);
    const fetched = await remote.fetchMessages(client, folder.path, page);
    completePages &&= page.every(uid => fetched.messages.some(message => message.uid === uid));
    assertAccountCurrent(account);
    const arrivals = folder.well_known === "inbox" && Number(fetched.validity || found.validity) === Number(folder.uid_validity)
      ? fetched.messages.filter(message => {
        if (db.messageByUid(account.id, folder.path, message.uid, folder.uid_validity, { headersOnly: true })) return false;
        const known = message.rfcMessageId && db.messageByRfc(account.id, message.rfcMessageId, { headersOnly: true });
        // Gmail IMAP's All Mail can sync before Inbox for the same delivery.
        return !known || db.folderByPath(account.id, known.folder_path)?.well_known === "all";
      }) : [];
    next = Math.max(next, ...page);
    await db.applyFolderSyncAsync(account.id, folder.path, {
      messages: fetched.messages,
      ...(Array.isArray(fetched.flags) && fetched.flags.length ? { flags: fetched.flags } : {}),
      validity: fetched.validity || found.validity,
      keepOthers: true,
      uidCursor: next,
    }, () => assertAccountCurrent(account));
    if (folder.well_known === "inbox" && localInboxRules(account)) {
      emitSync("syncing", { accountId: account.id, folderId: folder.path, phase: "rules" });
      const ruled = await inboxRules.runImapPlan({
        client,
        remote,
        db,
        account,
        folder,
        messages: fetched.messages,
        validity: fetched.validity || found.validity,
      });
      assertAccountCurrent(account);
      if (ruled.failed) {
        emitSync("error", {
          accountId: account.id,
          folderId: folder.path,
          phase: "rules",
          message: "An inbox rule could not run.",
        });
      }
    }
    notifications.enqueue(account, arrivals.flatMap(message => {
      const row = db.messageByUid(account.id, folder.path, message.uid, folder.uid_validity, { headersOnly: true });
      return row ? [{ messageId: row.id, identity: `imap:${folder.path}:${folder.uid_validity}:${message.uid}`, receivedAt: message.receivedAt }] : [];
    }));
    broadcast("mail:emailsUpdated", { accountId: account.id, folderId: folder.path, folderIds: [folder.path] });
    if (fresh.length > REFRESH_PAGES[index]) backlog = true;
    if (fresh.length <= REFRESH_PAGES[index]) break;
  }
  // A background turn stops after one batch when newer mail is still waiting,
  // so the next folder can run inside this tick. A caught-up folder still
  // reconciles so deletes and counts stay current.
  if (backlog && limits && limits.oneBatch) return { paused: false, bootstrapped: true };
  const flagKey = JSON.stringify([account.id, folder.path]);
  const priorFlags = flagCursors.get(flagKey);
  const beforeUid = priorFlags && priorFlags.validity === folder.uid_validity ? priorFlags.uid : 0;
  let flagUids = db.flagUidsFor(account.id, folder.path, folder.uid_validity, beforeUid);
  if (!flagUids.length && beforeUid) flagUids = db.flagUidsFor(account.id, folder.path, folder.uid_validity);
  const live = await remote.searchUids(client, folder.path, criteria, { uids: flagUids, validity: folder.uid_validity });
  assertAccountCurrent(account);
  if (folder.uid_validity && live.validity && folder.uid_validity !== live.validity) {
    resetWindow(account.id, folder.path, live);
    noteStorm(account.id);
    return { paused: true, bootstrapped: false };
  }
  const flagsChanged = await db.applyFolderSyncAsync(account.id, folder.path, {
    messages: [],
    validity: live.validity,
    flags: live.flags,
    exists: live.exists,
    unseen: live.unseen,
    uids: live.uids,
    retainOlderThan: start,
    windowDone: true,
    horizonDays: days,
    uidCursor: next,
  }, () => assertAccountCurrent(account));
  if (flagUids.length && Array.isArray(live.flags)) {
    flagCursors.set(flagKey, { validity: live.validity, uid: flagUids[flagUids.length - 1] });
  }
  if (flagsChanged) broadcast("mail:emailsUpdated", { accountId: account.id, folderId: folder.path, folderIds: [folder.path] });
  const caughtUp = completePages && Array.isArray(live.uids) && !live.uids.some(uid => uid > next);
  // A provider can omit a requested UID earlier in a window. The cursor alone
  // cannot prove absence when an actual due reminder needs an answer.
  const missing = caughtUp && db.hasDueSentFollowup(account.id, started)
    && db.missingUidsFor(account.id, folder.path, live.uids, live.validity).length > 0;
  return { paused: false, bootstrapped: true, followupComplete: caughtUp && !missing };
}

async function syncFolderPolicy(client, account, folderPath, limits) {
  const days = syncHorizonDays();
  if (!gateOpen(account.id)) {
    emitSync("paused", { accountId: account.id, folderId: folderPath, message: syncGates.get(account.id)?.message || "Paused for rate limit" });
    return { paused: true, bootstrapped: false };
  }
  let phase = "fetching";
  try {
    const known = db.folderByPath(account.id, folderPath);
    if (known && windowOpen(known, days)) phase = "refreshing";
  } catch {
    phase = "fetching";
  }
  emitSync("syncing", { accountId: account.id, folderId: folderPath, phase });
  const started = Date.now();
  const bounds = {
    oneBatch: !!(limits && limits.oneBatch),
    deadline: limits && Number.isFinite(limits.deadline) ? limits.deadline : started + tickMs(),
  };
  try {
    const folder = db.folderByPath(account.id, folderPath);
    if (client.gmail) {
      // IMAP still uses HEADER_BATCH. A Gmail page of 100 full reads is the
      // whole per-user minute, so this pass stays on the smaller paced page.
      const result = await client.gmail.sync(folderPath, { horizonDays: days, limit: gmailPace.SYNC_PAGE,
        deadline: bounds.deadline, shouldYield: () => priorityWaiting(account.id) });
      // A resumed history page can complete an old observation. Count only a
      // current, fully drained delta after this mailbox was bootstrapped.
      noteFollowupCoverage(account, folderPath, started, days, result.followupComplete === true);
      assertAccountCurrent(account);
      notifications.enqueue(account, result.arrivals || []);
      clearStrikes(account.id);
      emitFolderSync(account.id, folderPath, result.bootstrapped);
      broadcast("mail:emailsUpdated", { accountId: account.id, folderId: folderPath, folderIds: [folderPath] });
      if (result.bootstrapped) emitSync("done", { accountId: account.id, folderId: folderPath });
      return result;
    }
    const result = folder && windowOpen(folder, days)
      ? await warmFolder(client, account, folder, started, days, bounds)
      : await bootstrapFolder(client, account, folderPath, started, days, bounds);
    if (!result.paused && Date.now() < bounds.deadline && !priorityWaiting(account.id)) {
      await flushImapDispositions(account, client, db.imapDispositions.pending(account.id, folderPath), {
        shouldYield: () => Date.now() >= bounds.deadline || priorityWaiting(account.id),
      });
    }
    noteFollowupCoverage(account, folderPath, started, days, result.followupComplete === true);
    if (!result.paused) clearStrikes(account.id);
    if (!result.paused && result.bootstrapped) emitSync("done", { accountId: account.id, folderId: folderPath });
    return result;
  } catch (error) {
    assertAccountCurrent(account);
    if (error?.code === "account_removed") throw error;
    const plan = reportSyncFailure(account, error, { folderId: folderPath, emitAuth: true });
    if (plan.kind === "rate") return { paused: true, bootstrapped: false };
    emitFolderSync(account.id, folderPath, false);
    if (error && typeof error === "object") error.syncReported = true;
    throw error;
  }
}

function finishSync(jobs, paused, allDone, accountId) {
  if (paused || !jobs.length) return;
  if (allDone) emitSync("done", { accountId });
}

async function syncFolderPath(account, folderPath) {
  account = bindAccount(account);
  return updateGate.run(() => syncFolderPathAdmitted(account, folderPath)).catch(error => {
    assertAccountCurrent(account);
    throw error;
  });
}

async function syncFolderPathAdmitted(account, folderPath) {
  return exclusive(account.id, async () => {
    assertAccountCurrent(account);
    const result = await withSyncClient(account, (client) => syncFolderPolicy(client, account, folderPath));
    assertAccountCurrent(account);
    finishSync([folderPath], result && result.paused, result && result.bootstrapped, account.id);
    return result;
  }, { readKey: JSON.stringify([account.created_at, account.auth_kind, account.mail_transport, folderPath]) });
}

const refreshes = new Map();

function joinAccountRefresh(account, options, work) {
  const scope = options || {};
  const key = JSON.stringify([account.id, account.created_at, accountEpochs.get(account.id) || 0,
    laneFor(account.id).revision, account.auth_kind, account.mail_transport,
    scope.folderKey || "", scope.onlyPath || "", !!scope.onlyInbox, !!scope.background]);
  if (refreshes.has(key)) return refreshes.get(key);
  const pending = Promise.resolve().then(work).finally(() => { if (refreshes.get(key) === pending) refreshes.delete(key); });
  refreshes.set(key, pending);
  return pending;
}

function jobFolders(folders, options) {
  const inbox = folders.find((folder) => folder.well_known === "inbox");
  const jobs = [];
  const inboxWanted = !options
    || options.folderKey === "inbox"
    || (!options.folderKey && !options.onlyPath)
    || (options.onlyPath && inbox && options.onlyPath === inbox.path);
  if (inbox && inboxWanted) jobs.push(inbox);
  if (!options || !options.onlyInbox) {
    for (const folder of folders) {
      if (folder === inbox) continue;
      if (options && options.folderKey && KEY_TO_WELL[options.folderKey] !== folder.well_known) continue;
      if (options && options.onlyPath && options.onlyPath !== folder.path) continue;
      jobs.push(folder);
    }
  }
  return jobs;
}

async function syncAccount(account, options) {
  account = bindAccount(account);
  return joinAccountRefresh(account, options, () => updateGate.run(() => syncAccountAdmitted(account, options))).catch(error => {
    assertAccountCurrent(account);
    throw error;
  });
}

async function syncAccountAdmitted(account, options) {
  assertAccountCurrent(account);
  if (!gateOpen(account.id)) {
    emitSync("paused", { accountId: account.id, message: syncGates.get(account.id)?.message || "Paused for rate limit" });
    return;
  }
  const background = !!(options && options.background);
  const deadline = Date.now() + tickMs();
  // One pass keeps its folder list and visited set across yields. The cursor
  // is the same one a single exclusive walk would have saved.
  let jobs = null;
  let plan = null;
  const visited = new Set();
  let paused = false;
  let pausedPath = "";
  let incomplete = false;
  while (true) {
    let yielded = false;
    await exclusive(account.id, async () => {
      assertAccountCurrent(account);
      if (!gateOpen(account.id)) {
        emitSync("paused", { accountId: account.id, message: syncGates.get(account.id)?.message || "Paused for rate limit" });
        paused = true;
        return;
      }
      // The in-flight folder batch finishes before this runs again. A waiting
      // open then takes the only connection. The rest of the pass continues
      // only while this tick still has time.
      if (background && visited.size > 0 && Date.now() >= deadline) return;
      if (background && priorityWaiting(account.id)) {
        yielded = true;
        return;
      }
      await withSyncClient(account, async (client) => {
        if (!jobs) {
          emitSync("syncing", { accountId: account.id, phase: "listing" });
          const listed = await remote.listFolderRecords(client);
          assertAccountCurrent(account);
          db.replaceFolders(account.id, listed.folders, listed.delimiter);
          const folders = db.foldersFor(account.id).filter(folder => account.mail_transport !== "gmail_api" || folder.provider_id);
          if (background) {
            plan = planBackgroundFolders(folders, activeFolder.get(account.id), backgroundCursor.get(account.id) || 0);
            jobs = plan.jobs;
          } else {
            jobs = jobFolders(folders, options);
          }
        }
        for (const folder of jobs) {
          if (visited.has(folder.path)) continue;
          if (background && priorityWaiting(account.id)) {
            yielded = true;
            break;
          }
          if (background && visited.size > 0 && Date.now() >= deadline) break;
          const result = await syncFolderPolicy(
            client,
            account,
            folder.path,
            background ? { oneBatch: true, deadline } : null,
          );
          visited.add(folder.path);
          if (result && result.paused) {
            paused = true;
            pausedPath = folder.path;
            break;
          }
          if (!result || !result.bootstrapped) incomplete = true;
        }
        if (background && plan) {
          backgroundCursor.set(account.id, pausedPath ? plan.cursorFor(pausedPath) : plan.nextCursor(visited));
        }
      });
      const passDone = !!(jobs && jobs.length && visited.size === jobs.length && !incomplete);
      assertAccountCurrent(account);
      finishSync(jobs || [], paused, passDone, account.id);
      if (!paused) {
        db.clearAuthError(account.id);
        syncRetryScheduler.noteSuccess(account.id);
      }
    }, { background, readKey: JSON.stringify(["walk", account.created_at, options || {}, [...visited]]) });
    if (!background || !yielded || paused) break;
  }
}

async function syncAllForTest(options) {
  return syncAll(options || { background: true });
}

async function syncAll(options) {
  return updateGate.run(() => syncAllAdmitted(options));
}

async function syncAllAdmitted(options) {
  const scope = options && (options.folderKey || options.onlyPath || options.onlyInbox || options.background)
    ? options
    : { background: true };
  const accounts = db.listAccountRows();
  let cursor = 0;
  const visit = async () => {
    while (cursor < accounts.length) {
      const account = accounts[cursor++];
      const pushed = !!(idleController && idleController.healthy(account.id));
      if (scope.background && !idle.backgroundPollDue(
        pushed,
        idleSafetyAt.get(account.id) || 0,
        Date.now(),
        idle.IDLE_SAFETY_POLL_MS,
      )) continue;
      if (pushed) idleSafetyAt.set(account.id, Date.now());
      // A sticky sign-in failure waits for reconnect. The 45s poll must not keep
      // opening the mailbox or refreshing a rejected token.
      if (account.auth_error) {
        syncRetryScheduler.clear(account.id);
        continue;
      }
      try {
        await syncAccount(account, scope);
      } catch (error) {
        if (error && error.syncReported) continue;
        reportSyncFailure(account, error);
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(2, accounts.length) }, visit));
  if (scope.background) {
    try { await fillOvernightBodies(); } catch { /* one body must not stop the next poll */ }
  }
  emitAccounts();
}

let pollTimer = null;
let scheduleTimer = null;
let syncing = false;
const syncRetryScheduler = syncRetry.createRetryScheduler({
  delays: syncRetry.SYNC_RETRY_DELAYS_MS,
  onRetry: (accountId) => runBackgroundRetry(accountId),
});
let pumping = false;
let oauthGeneration = 0;
const oauthCommitted = new Set();
let idleController = null;
const idleSafetyAt = new Map();
const idleReported = new Map();

function onIdleStatus(accountId, mode) {
  if (mode === "push") idleSafetyAt.set(accountId, Date.now());
  if (idleReported.get(accountId) === mode) return;
  idleReported.set(accountId, mode);
  if (ready) emitAccounts();
}

function ensureIdle() {
  if (idleController) return idleController;
  idleController = idle.createIdleController({
    listAccounts: () => db.listAccountRows(),
    secretFor,
    openClient: (account, secret) => remote.openIdleClient(account, secret),
    syncFolder: async (account, folderPath) => {
      const row = db.accountById(account.id);
      if (!row) return null;
      try {
        return await syncFolderPath(row, folderPath);
      } catch (error) {
        if (http.isRateLimit(error)) throw error;
        if (!error || !error.syncReported) reportSyncFailure(row, error, { folderId: folderPath, emitAuth: true });
        return null;
      }
    },
    gateUntil: (accountId) => {
      const row = syncGates.get(accountId);
      return row && row.until > Date.now() ? row.until : 0;
    },
    inboxPath: (account) => {
      const inbox = db.folderByWellKnown(account.id, "inbox");
      return (inbox && inbox.path) || "INBOX";
    },
    onRateLimit: (accountId, error) => noteRateLimit(accountId, error),
    onStatus: onIdleStatus,
    isRateLimit: (error) => http.isRateLimit(error),
  });
  return idleController;
}

function watchIdle() {
  if (!idleController) return;
  idleController.syncAccounts().catch(() => {});
}

function idleSleep() {
  bodySleeping = true;
  bodyProgress.changed();
  if (idleController) idleController.sleep();
}

function idleWake() {
  bodySleeping = false;
  bodyProgress.changed();
  if (idleController && idleController.wake) idleController.wake();
}

function idleOffline() {
  bodyOnline = false;
  followupCoverage.clear();
  bodyProgress.changed();
  if (idleController) idleController.offline();
}

function idleOnline() {
  bodyOnline = true;
  bodyProgress.changed();
  if (idleController && idleController.online) idleController.online();
}

async function stopIdle() {
  if (!idleController) return;
  const controller = idleController;
  idleController = null;
  idleReported.clear();
  await controller.stop();
}

async function markMissingOAuthSecrets() {
  if (!ready) return false;
  let changed = false;
  const rows = db.listAccountRows().filter(row => row.auth_kind === "oauth2").map(row => ({
    row: bindAccount(row), revision: secrets.revision(row.id),
  }));
  const results = await Promise.allSettled(rows.map(({ row }) => secrets.getPasswordAsync(row.id)));
  for (let i = 0; i < rows.length; i++) {
    const { row, revision } = rows[i];
    try { assertAccountCurrent(row); } catch { continue; }
    const current = db.accountById(row.id);
    if (current.auth_kind !== row.auth_kind || current.mail_transport !== row.mail_transport) continue;
    if (secrets.revision(row.id) !== revision) continue;
    const result = results[i];
    if (result.status === "rejected") {
      // A just-saved mailbox stays connected if the key store read fails.
      if (oauthCommitted.has(row.id)) continue;
      throw result.reason;
    }
    if (result.value) continue;
    // A purged or unavailable key store is not evidence of abandoned sign-in.
    // New OAuth accounts are inserted only after authentication succeeds.
    // Keep local mail and purpose-specific grants so re-login can reuse the id.
    if (current.auth_error) continue;
    db.setAuthError(row.id, "Mailbox credentials are unavailable. Sign in again to reconnect. Local mail is retained.");
    changed = true;
  }
  return changed;
}

function cancelOAuth() {
  oauthGeneration += 1;
  try { oauth.cancelActive(); } catch { /* no browser flow is waiting */ }
  markMissingOAuthSecrets().then(changed => {
    if (changed) emitAccounts();
  }).catch(() => {
    try { debugLog.note("mail", "Credential availability check deferred after sign-in cancellation."); } catch { /* diagnostics are best effort */ }
  });
  return ok({ canceled: true });
}

function runBackgroundRetry(accountId) {
  if (!ready || !accountId) return;
  const account = db.accountById(accountId);
  if (!account || account.auth_error) {
    syncRetryScheduler.clear(accountId);
    return;
  }
  if (!gateOpen(accountId)) {
    const gate = syncGates.get(accountId);
    const wait = Math.max(1000, (gate && gate.until ? gate.until : Date.now() + 1000) - Date.now());
    syncRetryScheduler.hold(accountId, wait);
    return;
  }
  if (syncing) {
    syncRetryScheduler.hold(accountId, 1000);
    return;
  }
  syncing = true;
  syncAccount(account, { background: true }).catch((error) => {
    if (!error || !error.syncReported) reportSyncFailure(account, error);
  }).finally(() => {
    syncing = false;
    try { emitAccounts(); } catch { /* the window may already be gone */ }
  });
}

function startBackgroundSync() {
  if (!ready) return;
  const tick = () => {
    if (syncing || !db.hasAccounts()) return;
    syncing = true;
    syncAll({ background: true }).catch(() => {}).finally(() => {
      syncing = false;
      bodyProgress.changed();
    });
  };
  setTimeout(tick, 400);
  if (!pollTimer) pollTimer = setInterval(tick, POLL_MS);
  startSchedulePump();
  ensureIdle().start().catch(() => {});
}

function startSchedulePump() {
  if (scheduleTimer) return;
  const tick = () => { pumpScheduled().catch(() => {}); };
  armPendingOutboxWakes();
  setTimeout(tick, 800);
  scheduleTimer = setInterval(tick, SCHEDULE_TICK_MS);
}


function finishOAuthPage(signed, okFlag, message) {
  if (!signed || typeof signed.complete !== "function") return;
  try { signed.complete({ ok: okFlag === true, message: message || "" }); } catch { /* the browser already left */ }
}

function noteOAuthSyncFailure(id, error, secret) {
  if (error && error.syncReported) return;
  const account = db.accountById(id);
  if (!account) return;
  reportSyncFailure(account, error, { secret });
}

async function settleOAuthMailbox(id) {
  const row = db.accountById(id);
  if (!row) return;
  let token = "";
  try {
    token = await secretFor(row);
  } catch (error) {
    noteOAuthSyncFailure(id, error, "");
    emitAccounts();
    return;
  }
  try {
    await withMailClient(row, token, async (client) => {
      const listed = await remote.listFolderRecords(client);
      db.replaceFolders(id, listed.folders || [], listed.delimiter || "/");
    });
  } catch (error) {
    noteOAuthSyncFailure(id, error, token);
  }
  try {
    const current = db.accountById(id);
    if (current?.mail_transport === "gmail_api") await withMailClient(current, token, client => client.gmail.api.profile());
    else if (current) await remote.verifySmtp(current, token);
  } catch (error) {
    const message = remote.explain(error, token);
    if (/rejected/i.test(message)) db.setAuthError(id, message);
  }
  const account = db.accountById(id);
  if (!account) return;
  const inbox = db.folderByWellKnown(id, "inbox");
  if (inbox) noteActive(id, inbox.path);
  if (inbox) {
    try {
      await syncFolderPath(account, inbox.path);
    } catch (error) {
      if (!error || !error.syncReported) noteOAuthSyncFailure(id, error, token);
    }
  }
  emitAccounts({ activeAccountId: id, folderId: inbox ? inbox.path : "" });
  const fresh = db.accountById(id);
  if (!fresh) return;
  try {
    await syncAccount(fresh, { background: true });
  } catch (error) {
    if (!error || !error.syncReported) noteOAuthSyncFailure(id, error, token);
  }
  emitAccounts();
}

async function connectOAuthAccount(providerInput, expectedAccountId, options = {}) {
  let release;
  if (oauthConfig.providerKey(providerInput) === "google") {
    try { release = oauthConfig.acquireGoogleClient(); }
    catch (error) { return fail(error.code, error.message); }
  }
  try { return await connectOAuthAccountAdmitted(providerInput, expectedAccountId, options); }
  finally { release?.(); }
}

async function connectOAuthAccountAdmitted(providerInput, expectedAccountId, options) {
  const gen = ++oauthGeneration;
  // OAuth reveals the email only after sign-in. Pin every currently connected
  // incarnation so an implicit same-email reconnect cannot become a fresh add
  // if that mailbox is removed while the browser is open.
  const reconnects = db.listAccountRows().map(bindAccount);
  const expected = expectedAccountId ? reconnects.find(row => row.id === expectedAccountId) : null;
  if (expectedAccountId && !expected) return fail("account_mismatch", "Sign in with the mailbox named in Reconnect. Existing accounts and credentials are unchanged.");
  if (expected?.profile === "gmail" && expected.auth_kind === "oauth2" && expected.mail_transport !== "gmail_api" && options.migrateGmail !== true) {
    return fail("gmail_migration_required", "Review Migrate Gmail to Gmail API in Settings → Accounts first. Google OAuth remains available; cached mail and drafts stay in this account.");
  }
  const expectedSecret = expected ? secrets.getPassword(expected.id) : null;
  let signed;
  try {
    signed = await oauth.signIn(providerInput, oauthConfig.providerKey(providerInput) === "google" ? "bundle" : "imap", { expectedEmail: expected?.email });
  } catch (error) {
    if (error && error.code === "oauth_cancelled") return fail("oauth_cancelled", "Sign-in canceled.");
    return fail("oauth", error instanceof Error ? error.message : String(error));
  }
  if (gen !== oauthGeneration) {
    finishOAuthPage(signed, false, "Sign-in canceled.");
    return fail("oauth_cancelled", "Sign-in canceled.");
  }
  if (expectedAccountId) {
    if (expected.email.toLowerCase() !== String(signed.email).toLowerCase()) {
      finishOAuthPage(signed, false, "Sign-in did not match the mailbox being reconnected.");
      return fail("account_mismatch", "Sign in with the mailbox named in Reconnect. Existing accounts and credentials are unchanged.");
    }
  }
  const reconnect = expected || reconnects.find(row => row.email.toLowerCase() === String(signed.email).toLowerCase());
  try {
    if (reconnect) assertAccountCurrent(reconnect);
  } catch (error) {
    finishOAuthPage(signed, false, error.message);
    return fail("account_removed", error.message);
  }
  try {
    oauth.requirePurposeScopes(signed, signed.provider, "imap");
  } catch (error) {
    finishOAuthPage(signed, false, error.message);
    return fail("scope_missing", error.message);
  }
  const draft = {
    id: `oauth-${crypto.randomBytes(8).toString("hex")}`,
    email: signed.email,
    username: signed.username,
    profile: signed.profile,
    auth_kind: "oauth2",
    imap_host: signed.imap.host,
    imap_port: signed.imap.port,
    imap_tls: signed.imap.tls ? 1 : 0,
    smtp_host: signed.smtp.host,
    smtp_port: signed.smtp.port,
    smtp_tls: signed.smtp.tls ? 1 : 0,
  };
  const serialize = (grant, purpose) => JSON.stringify({
    provider: signed.provider,
    purpose,
    refreshToken: grant.refreshToken,
    accessToken: grant.accessToken,
    expiresAt: grant.expiresAt,
    grantedScopes: grant.grantedScopes,
    requestedScopes: grant.requestedScopes || grant.grantedScopes,
    ...(signed.provider === "google" ? { googleClientId: grant.googleClientId } : {}),
  });
  const existing = db.accountByEmail(signed.email);
  const id = existing ? existing.id : draft.id;
  if (existing?.profile === "gmail" && existing.auth_kind === "oauth2" && existing.mail_transport !== "gmail_api" && options.migrateGmail !== true) {
    finishOAuthPage(signed, false, "Review Gmail API migration in Settings → Accounts. Existing mail and credentials were retained.");
    return fail("gmail_migration_required", "Review Gmail API migration in Settings → Accounts. Existing mail and credentials were retained.");
  }
  const displayName = signed.displayName || null;
  const login = {
    username: draft.username,
    profile: draft.profile,
    imapHost: draft.imap_host,
    imapPort: draft.imap_port,
    imapTls: draft.imap_tls === 1,
    smtpHost: draft.smtp_host,
    smtpPort: draft.smtp_port,
    smtpTls: draft.smtp_tls === 1,
    authKind: "oauth2",
    displayName,
  };
  const writes = [[id, serialize(signed, "imap")]];
  const previous = new Map();
  const written = [];
  let stage = "keychain";
  let detachedDrafts = 0;
  try {
    await exclusive(id, () => {
    if (gen !== oauthGeneration) throw Object.assign(new Error("Sign-in canceled. The current connection was retained."), { code: "oauth_cancelled" });
    if (signed.provider === "google") oauthConfig.requireGoogleGrantClient(signed);
    if (reconnect) assertAccountCurrent(reconnect);
    if (expected && secrets.getPassword(id) !== expectedSecret) throw Object.assign(new Error("The mailbox credentials changed during sign-in. Retry for the current connection."), { code: "conflict" });
    if (signed.provider === "google" && existing && db.gmailMigrationBlockers(id)) throw Object.assign(new Error("Finish or resolve pending mail actions before migrating Gmail."), { code: "conflict" });
    if (signed.provider === "google" && existing) {
      // Keep separately granted features without claiming a union of token scopes.
      for (const purpose of ["calendar", "organize", "rules", "vacation"]) {
        const key = `${id}:${purpose}`;
        if (oauthConfig.hasPurposeScopes(signed.grantedScopes, "google", purpose)) {
          if (secrets.getPassword(key)) writes.push([key, null]);
          continue;
        }
        const legacy = sidecar.grantForPreservation(existing, purpose);
        if (legacy) writes.push([key, legacy]);
      }
      if (secrets.getPassword(`${id}:bundle`)) writes.push([`${id}:bundle`, null]);
    }
    for (const [key] of writes) previous.set(key, secrets.getPassword(key));
    for (const [key, value] of writes) {
      written.push(key);
      if (value == null) secrets.deletePassword(key); else secrets.setPassword(key, value);
    }
    stage = "storage";
    db.transaction(() => {
      if (existing) db.updateAccountLogin(id, login);
      else db.insertAccount({
        id,
        email: draft.email,
        ...login,
        delimiter: "/",
        createdAt: Date.now(),
      });
      if (signed.provider === "google") detachedDrafts = db.enableGmail(id);
    });
    if (existing) { invalidateAttachmentAccount(id); composeIdentity.invalidate(id); }
    oauthCommitted.add(id);
    syncRetryScheduler.clear(id);
    });
  } catch (error) {
    let restored = true;
    for (const key of written.reverse()) {
      try {
        if (previous.get(key) == null) secrets.deletePassword(key);
        else secrets.setPassword(key, previous.get(key));
      } catch { restored = false; }
    }
    const message = ["conflict", "oauth_cancelled", "google_client_changed"].includes(error?.code) ? error.message : restored
      ? (stage === "keychain" ? "Could not save credentials. Previous credentials were restored." : "Could not save this account. Previous credentials were restored.")
      : "Could not restore all credentials after a storage failure. Reconnect the mailbox.";
    finishOAuthPage(signed, false, message);
    return fail(["conflict", "oauth_cancelled", "google_client_changed"].includes(error?.code) ? error.code : stage, message);
  }
  finishOAuthPage(signed, true);
  let grantWarning = "";
  if (signed.provider === "microsoft") {
    // A second, Graph-only consent. Declining it must not undo the saved IMAP
    // connection; existing Graph grants remain usable and can be extended later.
    try {
      const granted = await sidecar.grantPurpose({ accountId: id }, "bundle");
      if (!granted.success) grantWarning = granted.error.message;
    } catch {
      grantWarning = "Could not finish feature sign-in. Mail remains connected; enable the missing features to try again.";
    }
  }
  const current = db.accountById(id);
  if (!current || gen !== oauthGeneration) return fail("oauth_cancelled", "Sign-in stopped. Any saved mailbox connection was retained.");
  const missing = (signed.provider === "google" ? ["organize", "vacation", "rules"] : ["calendar", "organize", "vacation", "rules"]).filter((purpose) => !sidecar.gateAccount(current, purpose).ok);
  if (missing.length && !grantWarning) grantWarning = "Some feature permissions were not granted. Enable the missing features to try again.";
  if (detachedDrafts) grantWarning += `${grantWarning ? " " : ""}${detachedDrafts} unuploaded draft edit(s) were kept locally. Save them again; an earlier server copy may remain.`;
  if (signed.provider === "google" && oauthConfig.hasScopes(signed.grantedScopes || "", "https://mail.google.com/")) grantWarning += `${grantWarning ? " " : ""}Google returned an existing broad mail grant. The request is narrower, but this granted permission has not been narrowed. Review Google app access before deliberately revoking and reconnecting.`;
  if (signed.provider === "google" && idleController) await idleController.forget(id).catch(() => {});
  emitAccounts({ activeAccountId: id, folderId: "" });
  watchIdle();
  setTimeout(() => {
    settleOAuthMailbox(id).catch(() => {});
  }, 0);
  return ok({ ...accountView(current, 0), grantWarning, missingPermissions: missing });
}

async function discoverMail(params) {
  const email = params && typeof params.email === "string" ? params.email : "";
  try {
    return ok(await discovery.discover(email));
  } catch {
    return ok(null);
  }
}

async function connectAccount(params) {
  const email = params && typeof params.email === "string" ? params.email.trim() : "";
  const selected = params.expectedAccountId ? db.accountById(params.expectedAccountId) : db.accountByEmail(email);
  if (params.expectedAccountId) {
    if (!selected || selected.email.toLowerCase() !== email.toLowerCase()) return fail("account_mismatch", "Reconnect must use the selected mailbox address. Cached work is unchanged.");
  }
  const reconnect = selected ? bindAccount(selected) : null;
  let profile = params && params.profile ? String(params.profile) : "custom";
  const typedUsername = params && typeof params.username === "string" ? params.username : "";
  const password = params && typeof params.password === "string" ? params.password : "";
  if (!email.includes("@")) return fail("invalid", "Enter the email address for this account.");
  if (!password) return fail("invalid", "Enter the password or app password.");
  profile = discovery.chosenProfile(profile, email);
  const username = discovery.loginName(profile, email, typedUsername);
  const endpoints = presets.endpointsFor(profile, params.custom);
  if (!endpoints) {
    return fail("invalid", profile === "custom"
      ? "Enter the IMAP and SMTP server addresses."
      : "This provider needs the Custom IMAP / SMTP card so you can enter its servers.");
  }
  const draft = {
    id: `imap-${crypto.randomBytes(8).toString("hex")}`,
    email,
    username,
    profile,
    imap_host: endpoints.imap.host,
    imap_port: endpoints.imap.port,
    imap_tls: endpoints.imap.tls ? 1 : 0,
    smtp_host: endpoints.smtp.host,
    smtp_port: endpoints.smtp.port,
    smtp_tls: endpoints.smtp.tls ? 1 : 0,
  };
  try {
    await remote.withClient(draft, password, async (client) => {
      const listed = await remote.listFolderRecords(client);
      draft.folders = listed.folders;
      draft.delimiter = listed.delimiter;
    });
    if (reconnect) assertAccountCurrent(reconnect);
    try {
      await remote.verifySmtp(draft, password);
    } catch (error) {
      const message = remote.explain(error, password, draft);
      if (/rejected the password/i.test(message)) throw error;
    }
    // No await between this check and the account/credential commits below.
    if (reconnect) assertAccountCurrent(reconnect);
  } catch (error) {
    return fail(error?.code === "account_removed" ? "account_removed" : "auth", remote.explain(error, password, draft));
  }
  const existing = db.accountByEmail(email);
  const id = existing ? existing.id : draft.id;
  const login = {
    username, profile, authKind: "password",
    imapHost: draft.imap_host,
    imapPort: draft.imap_port,
    imapTls: draft.imap_tls === 1,
    smtpHost: draft.smtp_host,
    smtpPort: draft.smtp_port,
    smtpTls: draft.smtp_tls === 1,
  };
  let previous;
  let attempted = false;
  let stage = "keychain";
  // Credential storage and SQLite cannot share a transaction. Keep this block
  // synchronous so compensation cannot undo a later reconnect/refresh, and
  // commit the login kind, servers and folder changes together only after save.
  try {
    previous = secrets.getPassword(id);
    attempted = true; // A backend may write successfully before throwing.
    secrets.setPassword(id, password);
    stage = "storage";
    db.transaction(() => {
      if (existing) db.updateAccountLogin(id, login);
      else db.insertAccount({ id, email, ...login, delimiter: draft.delimiter || "/", createdAt: Date.now() });
      db.setMailTransport(id, "imap");
      db.replaceFolders(id, draft.folders || [], draft.delimiter || "/");
    });
    if (existing) { invalidateAttachmentAccount(id); composeIdentity.invalidate(id); }
  } catch (error) {
    let restored = true;
    if (attempted) {
      try {
        if (previous == null) secrets.deletePassword(id);
        else secrets.setPassword(id, previous);
      } catch { restored = false; }
    }
    const message = error?.storageUncertain
      ? "Account storage could not be confirmed. Restart Morrow Mail and reconnect the mailbox."
      : !restored ? "Could not restore credentials after a storage failure. Reconnect the mailbox."
        : !attempted ? "Could not read saved credentials. This account was not changed."
          : stage === "keychain" ? "Could not save credentials. Previous account settings and credentials were retained."
            : "Could not save this account. Previous account settings and credentials were restored.";
    return fail(stage, message);
  }
  syncRetryScheduler.clear(id);
  const account = db.accountById(id);
  const inbox = db.folderByWellKnown(id, "inbox");
  if (inbox) {
    noteActive(id, inbox.path);
    try {
      await syncFolderPath(account, inbox.path);
    } catch (error) {
      if (http.isRateLimit(error)) noteRateLimit(id, error);
      else {
        const message = remote.explain(error, password, account);
        db.setAuthError(id, message);
        syncRetryScheduler.clear(id);
        emitSync("error", { accountId: id, message, retrying: false });
      }
    }
  }
  emitAccounts();
  watchIdle();
  setTimeout(() => {
    const row = db.accountById(id);
    if (!row) return;
    syncAccount(row, { background: true }).then(() => emitAccounts()).catch((error) => {
      if (!error || !error.syncReported) reportSyncFailure(row, error);
      emitAccounts();
    });
  }, 200);
  const view = accountView(db.accountById(id), 0);
  return ok(view);
}

function invalidateAttachmentAccount(id) {
  notifications.invalidate(id);
  messageSummaries.invalidateAccount(id);
  accountEpochs.set(id, (accountEpochs.get(id) || 0) + 1);
  overnightCursor = null;
  const error = removedAccountError();
  attachmentRequests.invalidateAccount(id, error);
  attachmentCache.invalidateAccount(id, error);
}

async function removeAccount(params) {
  const id = params && (params.accountId || params.id);
  if (!id || !db.accountById(id)) return undefined;
  require("../timeline/service").invalidateAccount(id);
  composeIdentity.invalidate(id);
  invalidateAttachmentAccount(id);
  secrets.deletePassword(id);
  secrets.deletePassword(`${id}:organize`);
  secrets.deletePassword(`${id}:calendar`);
  secrets.deletePassword(`${id}:rules`);
  secrets.deletePassword(`${id}:vacation`);
  secrets.deletePassword(`${id}:bundle`);
  idleSafetyAt.delete(id);
  idleReported.delete(id);
  backgroundCursor.delete(id);
  for (const key of flagCursors.keys()) if (JSON.parse(key)[0] === id) flagCursors.delete(key);
  activeFolder.delete(id);
  const lane = lanes.get(id);
  if (lane && !lane.active && !lane.user.length && !lane.background.length) lanes.delete(id);
  syncRetryScheduler.clear(id);
  gmailPace.reset(id);
  db.removeAccount(id);
  emitAccounts();
  if (idleController) {
    try { await idleController.forget(id); } catch { /* the connection is already gone */ }
  }
  return ok(true);
}

function addrList(value) {
  const list = Array.isArray(value) ? value : (value ? [value] : []);
  return list.map((item) => {
    if (typeof item === "string") return item.trim();
    if (!item || typeof item !== "object") return "";
    const address = item.address || item.email || "";
    if (!address) return "";
    return item.name ? `${item.name} <${address}>` : address;
  }).filter(Boolean);
}

function plainFromHtml(html) {
  return textEncoding.htmlToPlain(html);
}

function rfcMessageId(email) {
  const domain = String(email || "localhost").split("@")[1] || "localhost";
  return `<${crypto.randomBytes(12).toString("hex")}@${domain}>`;
}

const ATTACHMENT_CAP = 25 * 1024 * 1024;

function formatAttachmentSize(size) {
  const n = Number(size) || 0;
  if (n > ATTACHMENT_CAP) return "over 25 MB";
  if (n < 1024) return `${n} B`;
  if (n < 1048576) return `${Math.max(1, Math.round(n / 1024))} KB`;
  const mb = n / 1048576;
  return `${mb >= 10 ? Math.round(mb) : mb.toFixed(1)} MB`;
}

function attachmentLimitCopy(account) {
  const profile = String((account && (account.profile || account.imapSmtpProfile)) || "").toLowerCase();
  if (profile === "gmail") return "Gmail rejects messages larger than 25 MB.";
  if (profile === "outlook") return "Outlook rejects messages larger than 25 MB.";
  return "Gmail and Outlook reject messages larger than 25 MB.";
}

function attachmentName(item) {
  const name = item && (item.filename || item.name);
  const text = name && String(name).trim();
  return text || "attachment";
}

function readAttachmentBytes(item) {
  if (!item || typeof item !== "object") return { error: "missing" };
  const storage = typeof item.storageUrl === "string" ? item.storageUrl : "";
  if (storage.startsWith("local:")) {
    const blob = db.readBlob(storage.slice("local:".length));
    if (!blob || !blob.data || !blob.data.length) return { error: "missing" };
    return {
      content: Buffer.from(blob.data),
      storageUrl: storage,
      id: storage.slice("local:".length),
    };
  }
  if (item.content) {
    const content = Buffer.isBuffer(item.content) ? item.content : Buffer.from(String(item.content), "base64");
    return content.length ? { content } : { error: "missing" };
  }
  if (item.fileBytes) {
    const content = Buffer.from(item.fileBytes);
    return content.length ? { content } : { error: "missing" };
  }
  if (typeof item.path === "string" && item.path) {
    if (!fs.existsSync(item.path)) return { error: "missing" };
    const size = fs.statSync(item.path).size;
    if (!size) return { error: "missing" };
    if (size > ATTACHMENT_CAP) return { error: "too-large", size };
    return { content: fs.readFileSync(item.path) };
  }
  return { error: "missing" };
}

function resolveAttachments(list, account) {
  const items = Array.isArray(list) ? list.filter((item) => item && typeof item === "object") : [];
  if (!items.length) return { files: [], meta: [], error: null };
  const loaded = [];
  let total = 0;
  for (const item of items) {
    const name = attachmentName(item);
    const read = readAttachmentBytes(item);
    if (read.error === "too-large") {
      return {
        files: [],
        meta: [],
        error: { code: "too-large", message: `${name} is ${formatAttachmentSize(read.size)}. ${attachmentLimitCopy(account)}` },
      };
    }
    if (read.error || !read.content || !read.content.length) {
      return {
        files: [],
        meta: [],
        error: { code: "attachment", message: `Could not read ${name}. Remove it and attach the file again.` },
      };
    }
    if (read.content.length > ATTACHMENT_CAP) {
      return {
        files: [],
        meta: [],
        error: { code: "too-large", message: `${name} is ${formatAttachmentSize(read.content.length)}. ${attachmentLimitCopy(account)}` },
      };
    }
    total += read.content.length;
    if (total > ATTACHMENT_CAP) {
      return {
        files: [],
        meta: [],
        error: { code: "too-large", message: `These files are ${formatAttachmentSize(total)} together. ${attachmentLimitCopy(account)}` },
      };
    }
    loaded.push({ item, name, read });
  }
  const files = [];
  const meta = [];
  for (const row of loaded) {
    const mime = row.item.mimeType || row.item.contentType || "application/octet-stream";
    let storageUrl = row.read.storageUrl || "";
    let id = row.read.id || (row.item.id ? String(row.item.id) : "");
    if (!storageUrl) {
      id = crypto.randomBytes(9).toString("hex");
      db.saveBlob(id, row.name, mime, row.read.content);
      storageUrl = `local:${id}`;
    }
    files.push({
      filename: row.name,
      content: row.read.content,
      contentType: mime,
      cid: row.item.contentId || undefined,
      contentDisposition: row.item.contentId ? "inline" : "attachment",
    });
    meta.push({
      id: id || storageUrl,
      filename: row.name,
      mimeType: mime,
      size: row.read.content.length,
      storageUrl,
      contentId: row.item.contentId || null,
    });
  }
  return { files, meta, error: null };
}

function mimeOptions(account, params, files) {
  const html = typeof params.body === "string" ? params.body : "";
  return {
    from: composeIdentity.mimeFrom(account, params.fromAddress, params.fromDisplayName),
    to: addrList(params.to),
    cc: addrList(params.cc),
    bcc: addrList(params.bcc),
    subject: params.subject || "",
    html,
    text: plainFromHtml(html),
    inReplyTo: params.inReplyTo || undefined,
    references: Array.isArray(params.references) ? params.references : undefined,
    attachments: files,
  };
}

function storedBodyText(value) {
  return typeof value === "string" ? value.trim() : "";
}

function usableStoredBody(row) {
  if (row && typeof row.has_body === "number") return row.has_body === 1;
  return !!(row && (storedBodyText(row.html_body) || storedBodyText(row.text_body)));
}

function rowNeedsBody(row) {
  return !!(row && !row.draft_pending && Number(row.uid) > 0 && row.body_complete !== 1
    && !row.body_retry_blocked && !(row.body_retry_after > Date.now()));
}

// Visible-list prefetch only. Older mail waits for the off-hours fill.
const BODY_PREFETCH_LIMIT = 200;
const bodyJobs = new Set();
let fillQueue = [];
let fillGen = 0;
let fillKey = null;
let fillRunning = false;
let bodyOnline = true;
let bodySleeping = false;
const bodyProgress = createBodyProgress({
  onChange() { if (ready) broadcast("mail:bodySyncStatus", bodySyncSnapshot()); },
  validateIncomplete(accountId, generation, identity) {
    if (!db.isReady() || generation !== (accountEpochs.get(accountId) || 0)) return false;
    const row = db.messageById(identity.id, { headersOnly: true });
    return !!(row && row.account_id === accountId && row.folder_path === identity.folderPath
      && row.uid === identity.uid && row.uid_validity === identity.uidValidity && row.gmail_id === identity.gmailId
      && Number(row.uid) > 0 && !row.is_draft && !row.draft_pending && row.body_complete !== 1 && !row.body_retry_blocked);
  },
});

function bodySyncSnapshot() {
  return bodyProgress.snapshot({
    accounts: db.listAccountRows().map(account => ({ id: account.id,
      generation: accountEpochs.get(account.id) || 0,
      needsConnection: !!account.auth_error,
      pausedUntil: syncGates.get(account.id)?.until || 0,
      busy: !!lanes.get(account.id)?.active })),
    queued: fillQueue.map(item => ({ accountId: item.accountId, generation: item.generation, source: item.kind === "open" ? "open" : "visible" })),
    online: bodyOnline, sleeping: bodySleeping,
    night: overnight.inOvernightWindow(overnightNow(), overnightZone()), horizonDays: syncHorizonDays(),
  });
}

function scheduleVisibleBodyPrefetch(emails) {
  const page = Array.isArray(emails) ? emails.slice(0, BODY_PREFETCH_LIMIT) : [];
  const ids = [];
  const owners = new Map();
  for (const email of page) {
    if (!email || email.id == null || email.bodyComplete === true) continue;
    ids.push(String(email.id));
    owners.set(String(email.id), email.accountId);
  }
  const key = JSON.stringify(ids.map(id => [owners.get(id), id, accountEpochs.get(owners.get(id)) || 0]));
  if (key === fillKey) return;
  fillKey = key;
  fillGen += 1;
  const gen = fillGen;
  fillQueue = fillQueue.filter((item) => item.kind === "open");
  for (const id of ids) {
    if (bodyJobs.has(id) || fillQueue.some((item) => item.id === id)) continue;
    const accountId = owners.get(id);
    if (!accountId) continue;
    fillQueue.push({ id, gen, kind: "prefetch", accountId, generation: accountEpochs.get(accountId) || 0 });
  }
  bodyProgress.changed();
  pumpBodyFills();
}

function queueOpenFill(row) {
  if (!row || !rowNeedsBody(row)) return;
  const id = String(row.id);
  if (bodyJobs.has(id)) return;
  fillQueue = fillQueue.filter((item) => item.id !== id);
  fillQueue.unshift({ id, gen: fillGen, kind: "open", accountId: row.account_id, generation: accountEpochs.get(row.account_id) || 0 });
  bodyProgress.changed();
  pumpBodyFills();
}

function fillBodyInBackground(row, outcome, bodySource = "visible") {
  if (!row || row.id == null) return Promise.resolve(row);
  const id = String(row.id);
  const generation = accountEpochs.get(row.account_id) || 0;
  if (bodyJobs.has(id) || !rowNeedsBody(row)) return Promise.resolve(row);
  bodyJobs.add(id);
  const beforeHtml = row.html_body;
  const beforeText = row.text_body;
  const beforeComplete = row.body_complete;
  const beforeWarning = row.body_warning;
  const beforeDecoding = row.decoding_json;
  return ensureBody(row, { background: true, outcome, bodySource }).then((fresh) => {
    const next = fresh || row;
    if (outcome && outcome.skipped) return next;
    if (!db.isReady() || generation !== (accountEpochs.get(row.account_id) || 0) || !db.messageById(id) || next.account_id !== row.account_id) return next;
    if (next.html_body !== beforeHtml || next.text_body !== beforeText || next.body_complete !== beforeComplete || next.body_warning !== beforeWarning || next.decoding_json !== beforeDecoding) {
      bodyVersion += 1;
      broadcast("mail:bodyUpdated", bodyAvailability(next));
    }
    return next;
  }).finally(() => {
    bodyJobs.delete(id);
  });
}

async function pumpBodyFills() {
  if (fillRunning) return;
  fillRunning = true;
  try {
    while (fillQueue.length) {
      const item = fillQueue[0];
      if (item.kind === "prefetch" && item.gen !== fillGen) {
        fillQueue.shift();
        continue;
      }
      const row = db.messageById(item.id);
      if (!row || row.account_id !== item.accountId || item.generation !== (accountEpochs.get(item.accountId) || 0) || !rowNeedsBody(row)) {
        fillQueue.shift();
        continue;
      }
      if (priorityWaiting(row.account_id)) return;
      if (item.kind !== "open" && !gateOpen(row.account_id)) return;
      const outcome = { skipped: false };
      fillQueue.shift();
      await fillBodyInBackground(row, outcome, item.kind === "open" ? "open" : "visible");
      if (outcome.skipped) {
        if (!fillQueue.some((queued) => queued.id === item.id)) fillQueue.unshift(item);
        return;
      }
    }
  } finally {
    fillRunning = false;
    bodyProgress.changed();
    const next = fillQueue[0];
    const pending = next && db.messageById(next.id);
    const held = next && next.kind !== "open" && !gateOpen(next.accountId);
    if (!held && next && (!pending || !priorityWaiting(pending.account_id))) pumpBodyFills();
  }
}

function overnightNow() {
  const raw = process.env.MORROW_OVERNIGHT_AT;
  if (raw != null && String(raw).trim() !== "") {
    const parsed = Date.parse(raw);
    if (Number.isFinite(parsed)) return parsed;
  }
  return Date.now();
}

function overnightZone() {
  const zone = (process.env.MORROW_OVERNIGHT_TZ || "").trim();
  return zone || undefined;
}

const overnightTried = new Set();
let overnightCursor = null;
let overnightSawWindow = false;
let overnightRunning = false;

function resetOvernightForTest() {
  overnightTried.clear();
  overnightCursor = null;
  overnightSawWindow = false;
  overnightRunning = false;
  fillRunning = false;
  fillQueue = [];
  fillKey = null;
  fillGen += 1;
}

function nextOvernightRow(now) {
  const days = syncHorizonDays();
  const query = { needsBody: true, limit: 200, beforeMessage: overnightCursor };
  if (days) query.sinceTs = now - days * DAY_MS;
  for (let page = 0; page < 2; page += 1) {
    const rows = db.selectMessages(query, { headersOnly: true });
    for (const row of rows) {
      if (!row) continue;
      overnightCursor = { ts: row.list_sort_ts, id: row.id };
      if (overnightTried.has(overnightIdentity(row))) continue;
      if (!rowNeedsBody(row)) continue;
      if (!gateOpen(row.account_id) || priorityWaiting(row.account_id)) continue;
      const account = db.accountById(row.account_id);
      if (!account || account.auth_error) continue;
      return row;
    }
    if (rows.length < 200) {
      overnightCursor = null;
      return null;
    }
    query.beforeMessage = overnightCursor;
  }
  return null;
}

function overnightIdentity(row) {
  return JSON.stringify([row.account_id, row.id, row.folder_path, row.uid, row.uid_validity, row.gmail_id,
    accountEpochs.get(row.account_id) || 0]);
}

async function fillOvernightBodies() {
  if (overnightRunning) return { ran: false, fetched: 0, busy: true, window: true };
  const now = overnightNow();
  if (!overnight.inOvernightWindow(now, overnightZone())) {
    if (overnightSawWindow) overnightTried.clear();
    overnightSawWindow = false;
    return { ran: false, fetched: 0, window: false };
  }
  overnightSawWindow = true;
  if (fillRunning || fillQueue.length) return { ran: false, fetched: 0, window: true, yielded: "prefetch" };
  const row = nextOvernightRow(now);
  if (!row) return { ran: true, fetched: 0, window: true };
  overnightRunning = true;
  fillRunning = true;
  const identity = overnightIdentity(row);
  overnightTried.add(identity);
  const outcome = { skipped: false, rateLimited: false };
  try {
    await fillBodyInBackground(row, outcome, "overnight");
  } finally {
    overnightRunning = false;
    fillRunning = false;
    if (fillQueue.length) pumpBodyFills();
  }
  if (outcome.skipped) {
    overnightTried.delete(identity);
    overnightCursor = null;
    return { ran: true, fetched: 0, window: true, yielded: "open" };
  }
  if (outcome.rateLimited) {
    overnightTried.delete(identity);
    overnightCursor = null;
    return { ran: true, fetched: 0, window: true, yielded: "rate" };
  }
  const fresh = db.messageById(row.id);
  return { ran: true, fetched: fresh && fresh.body_complete === 1 ? 1 : 0, window: true };
}

function needsGmailMetadata(row, account) {
  return account?.mail_transport === "gmail_api" && (!row.gmail_id || Number(row.uid_validity) !== Number(account.gmail_generation) || db.jsonList(row.attachments_json)
    .some(file => !String(file.storageUrl || "").startsWith("local:") && !String(file.id || "").startsWith("gmail:")));
}

function assertReadableBody(row) {
  if (row && !row.draft_pending && Number(row.uid) > 0 && row.body_complete !== 1 && !usableStoredBody(row)) {
    throw Object.assign(new Error("This message could not be downloaded. Check the mailbox connection and choose Retry download."), { code: "body_download_failed" });
  }
  return row;
}

async function ensureBody(row, options) {
  const background = !!(options && options.background);
  const outcome = options && options.outcome;
  const markSkip = () => {
    if (outcome) outcome.skipped = true;
  };
  // Full RFC822 via fetchSource. A text/html part fetch needs stored structure
  // so attachments and recipient headers stay intact.
  if (!row || row.draft_pending || !row.uid) return row;
  if (!options?.retry && (row.body_retry_blocked || row.body_retry_after > Date.now())) return row;
  const account = db.accountById(row.account_id);
  if (!account) return row;
  const generation = accountEpochs.get(account.id) || 0;
  const completeHeaders = value => {
    if (!options?.replyHeaders) return value.recipient_headers_json != null;
    try { return Array.isArray(JSON.parse(value.recipient_headers_json).replyTo); } catch { return false; }
  };
  if (!options?.reload && row.body_complete === 1 && !row.body_warning && completeHeaders(row) && !needsGmailMetadata(row, account)) return row;
  if (background && priorityWaiting(account.id)) {
    markSkip();
    return row;
  }
  const bodyTask = row.body_complete !== 1 ? bodyProgress.queue(account.id, options?.bodySource || "open", accountEpochs.get(account.id) || 0) : null;
  let bodyResult;
  try {
    return await exclusive(account.id, async () => {
    if (background && priorityWaiting(account.id)) {
      markSkip();
      return db.messageById(row.id) || row;
    }
    // Another open may have filled the cache while this request queued.
    row = db.messageById(row.id);
    if (!row || row.draft_pending || !row.uid || (!options?.reload && row.body_complete === 1 && !row.body_warning && completeHeaders(row) && !needsGmailMetadata(row, account))) return row;
    if (!options?.retry && (row.body_retry_blocked || row.body_retry_after > Date.now())) {
      bodyResult = row.body_retry_blocked ? "source-limit" : "incomplete";
      return row;
    }
    actions.assertIdentityReady(row.id);
    const password = await secretFor(account);
    bodyProgress.start(bodyTask);
    const metadataOnly = account.mail_transport === "gmail_api" && row.body_complete === 1 && !options?.reload;
    const fetched = await withMailClient(account, password, (client) => remote.fetchSource(client, row.folder_path, row.uid, row.uid_validity, { metadataOnly }));
    bodyResult = "incomplete";
    // Flags-only/empty FETCH results are unsuccessful body reads too. Keep
    // mismatched UID data out of the cache and use the recoverable failure path.
    if (!fetched || Number(fetched.uid) !== Number(row.uid)) throw new Error("The requested message source was not returned.");
    const current = db.messageById(row.id);
    if (current?.draft_pending) return current;
    actions.assertIdentityReady(row.id);
    if (!current || current.folder_path !== row.folder_path || current.uid !== row.uid || current.uid_validity !== row.uid_validity) {
      const error = new Error("This message moved while it was being read. Reopen it after the move is confirmed.");
      error.code = "message_moving";
      throw error;
    }
    if (!metadataOnly && current.body_complete === 1 && !fetched.bodyComplete) throw new Error("The replacement message download was incomplete.");
    const localFiles = account.mail_transport === "gmail_api" && row.is_draft ? db.jsonList(row.attachments_json).filter(file => String(file.storageUrl || "").startsWith("local:")) : [];
    db.updateMessage(row.id, {
      ...(account.mail_transport === "gmail_api" && fetched.providerId && Number.isSafeInteger(fetched.providerUid) && fetched.providerUid > 0 && fetched.providerValidity === account.gmail_generation
        ? { gmail_id: fetched.providerId, uid: fetched.providerUid, uid_validity: fetched.providerValidity } : {}),
      ...(metadataOnly ? {} : { html_body: fetched.htmlBody, text_body: fetched.textBody, body_complete: fetched.bodyComplete ? 1 : 0,
        decoding_json: decoding.serialize(fetched.decoding), snippet: fetched.snippet || row.snippet }),
      body_warning: fetched.bodyWarning || (!metadataOnly && !fetched.bodyComplete
        ? fetched.bodySourceLimited ? "This message exceeds the source download limit. Any cached content is shown. Choose Retry download to try again."
          : "The complete message could not be downloaded. Any cached content is shown. Choose Retry download to try again." : null),
      body_retry_blocked: !metadataOnly && fetched.bodySourceLimited ? 1 : 0,
      body_retry_after: !metadataOnly && !fetched.bodyComplete && !fetched.bodySourceLimited ? Date.now() + 60000 : 0,
      attachments_json: JSON.stringify(localFiles.length ? localFiles : fetched.attachments || []),
      has_attachments: (localFiles.length ? db.hasOutgoingFileAttachments(localFiles) : fetched.hasAttachments) ? 1 : 0,
      subject: fetched.subject || row.subject,
      ...(typeof fetched.from === "string" ? { from_addr: fetched.from } : {}),
      ...(typeof fetched.fromDisplayName === "string" ? { from_display_name: fetched.fromDisplayName } : {}),
      recipient_headers_json: JSON.stringify(fetched.recipientHeaders || {}),
      ...(fetched.dsnRedraft !== undefined && (!metadataOnly || fetched.dsnRedraft?.kind === "report"
        || dsn.parse(current.dsn_redraft_json)?.kind === "report") ? {
        dsn_redraft_json: dsn.forFolder(fetched.dsnRedraft?.kind === "original" && fetched.rfcMessageId !== current.rfc_message_id
          ? null : fetched.dsnRedraft, db.folderByPath(account.id, current.folder_path)?.well_known),
      } : {}),
      ...(fetched.listUnsubscribe != null ? { list_unsubscribe_json: JSON.stringify(fetched.listUnsubscribe) } : {}),
      from_address: fetched.fromAddress || row.from_address || null,
      ...(fetched.dateSource ? { date_source: fetched.dateSource, date_iso: fetched.date || row.date_iso } : {}),
      ...(account.mail_transport === "gmail_api" ? require("./reply-forward-state").patch(fetched) : {}),
    }, { disposition: fetched });
    bodyResult = metadataOnly || fetched.bodyComplete ? "done" : fetched.bodySourceLimited ? "source-limit" : "incomplete";
    row = db.messageById(row.id);
    return row;
    }, background ? { background: true } : undefined);
  } catch (error) {
    bodyResult = http.isRateLimit(error) ? "rate-limit"
      : ["uid_validity_changed", "message_moving"].includes(error?.code) ? "message-changed" : "download-failed";
    if (error?.code === "uid_validity_changed" || error?.code === "message_moving") {
      if (!background) throw error;
      if (error.code === "uid_validity_changed") emitSync("error", { accountId: account.id, folderId: row.folder_path, message: error.message });
      return db.messageById(row.id) || row;
    }
    if (background && account && http.isRateLimit(error)) {
      noteRateLimit(account.id, error);
      if (outcome) outcome.rateLimited = true;
    }
    if (!db.isReady()) return row;
    const current = db.messageById(row.id);
    if (!current || generation !== (accountEpochs.get(account.id) || 0)
        || current.account_id !== row.account_id || current.folder_path !== row.folder_path
        || current.uid !== row.uid || current.uid_validity !== row.uid_validity || current.draft_pending) return current || row;
    if (current.body_complete !== 1) {
      db.updateMessage(row.id, { body_retry_after: Date.now() + 60000, body_warning: "The complete message could not be downloaded. Any cached content is shown. Choose Retry download to try again." });
      if (!background && !usableStoredBody(current)) {
        throw Object.assign(new Error("This message could not be downloaded. Check the mailbox connection and choose Retry download."), { code: "body_download_failed" });
      }
      return db.messageById(row.id);
    }
    if (options?.reload && !background) throw Object.assign(new Error("The message could not be downloaded again. Cached content was retained."), { code: "body_download_failed" });
    return current;
  } finally {
    bodyProgress.finish(bodyTask, bodyResult, bodyResult === "incomplete" && row ? {
      id: row.id, folderPath: row.folder_path, uid: row.uid, uidValidity: row.uid_validity, gmailId: row.gmail_id,
    } : null);
  }
}

function localSentReplyHeaders(row, account) {
  let headers;
  try { headers = JSON.parse(row.recipient_headers_json); } catch { return row; }
  if (!headers || typeof headers !== "object" || Array.isArray(headers) || Object.keys(headers).length || row.is_draft || row.body_complete !== 1
      || Number(row.uid) !== 0 || Number(row.uid_validity) !== 0 || row.gmail_id
      || db.folderByPath(account.id, row.folder_path)?.well_known !== "sentitems") return row;
  // Before Reply-To was stored, unfiled locally generated Sent rows used empty
  // metadata and these cache/RFC id formats. Remote API search hits use a
  // different cache id; provider-fetched rows retain transport header evidence.
  // Do not infer local origin from uid=0, Sent membership or From alone.
  const rfc = /^<[a-f0-9]{24}@([^<>\s]+)>$/.exec(row.rfc_message_id || "");
  const from = composePolicy.address(row.from_addr);
  // Desktop sends generated ids from the account domain; bot sends used the
  // selected bare From, including aliases on a different domain. Both are
  // historical local formats, independent of today's alias configuration.
  if (!/^m-[a-z0-9]+-[a-f0-9]{1,8}$/.test(row.id) || !rfc
      || !from || from !== row.from_addr.trim().toLowerCase()
      || ![String(account.email).split("@")[1]?.toLowerCase(), from.split("@")[1]].includes(rfc[1].toLowerCase())) return row;
  db.updateMessage(row.id, { recipient_headers_json: JSON.stringify({ replyTo: [] }) });
  return db.messageById(row.id);
}

function pushRows(into, rows, limit) {
  const seen = new Set(into.map((row) => row.id));
  for (const row of rows || []) {
    if (!row || seen.has(row.id)) continue;
    into.push(row);
    seen.add(row.id);
    if (into.length >= limit) break;
  }
}

function storeImapHits(account, folderPath, found) {
  assertAccountCurrent(account);
  const messages = found && Array.isArray(found.messages) ? found.messages : [];
  const flags = found && Array.isArray(found.flags) ? found.flags : [];
  if (!messages.length && !flags.length) return [];
  if (found.gmail) return messages.map(message => db.gmailCopies(account.id, message.providerId).find(row => row.folder_path === folderPath) || db.gmailCopies(account.id, message.providerId)[0]).filter(Boolean).map(listRow);
  db.applyFolderSync(account.id, folderPath, {
    messages,
    ...(flags.length ? { flags } : {}),
    validity: found.validity,
    keepOthers: true,
  });
  const rows = [];
  for (const message of messages) {
    const row = db.messageByUid(account.id, folderPath, message.uid, found.validity);
    if (row) rows.push(listRow(row));
  }
  return rows;
}

function rememberApiHit(account, hit) {
  assertAccountCurrent(account);
  const rfc = hit && hit.rfcMessageId ? String(hit.rfcMessageId).trim() : "";
  if (rfc) {
    const existing = db.messageByRfc(account.id, rfc);
    if (existing) return listRow(existing);
  }
  const when = Date.parse(hit && hit.date);
  const id = `m-${crypto.randomBytes(8).toString("hex")}`;
  db.insertMessage({
    id,
    accountId: account.id,
    folderPath: "__search__",
    uid: 0,
    uidValidity: 0,
    threadId: (hit && hit.threadId) || id,
    rfcMessageId: rfc || null,
    subject: (hit && hit.subject) || "",
    snippet: (hit && hit.snippet) || "",
    from: (hit && hit.from) || "",
    to: (hit && hit.to) || [],
    cc: (hit && hit.cc) || [],
    date: (hit && hit.date) || new Date().toISOString(),
    listSortTs: Number.isFinite(when) ? when : Date.now(),
    unread: !!(hit && hit.unread),
    hasAttachments: !!(hit && hit.hasAttachments),
    htmlBody: hit && hit.html ? hit.html : null,
    textBody: hit && hit.text ? hit.text : null,
    bodyComplete: !!(hit && (hit.html || hit.text)),
  });
  const row = db.messageById(id);
  return row ? listRow(row) : null;
}

async function searchImap(account, text, limit) {
  const password = await secretFor(account);
  return exclusive(account.id, () => withMailClient(account, password, async (client) => {
    if (client.gmail) {
      const all = db.folderByWellKnown(account.id, "all");
      const found = await client.gmail.search(all.path, text, limit);
      return storeImapHits(account, all.path, found).slice(0, limit);
    }
    if (account.profile === "gmail") {
      for (const box of GMAIL_ALL) {
        let found = null;
        try {
          found = await remote.findText(client, box, text, limit, { gmail: true });
        } catch (error) {
          if (http.isRateLimit(error)) throw error;
          found = null;
        }
        if (found && found.searched) return storeImapHits(account, box, found).slice(0, limit);
      }
      const token = await sidecar.organizeToken(account);
      if (token && token.provider === "google") {
        const hits = await providerApi.searchGmail(token.accessToken, text, Math.min(limit, providerApi.SEARCH_CAP));
        return hits.map((hit) => rememberApiHit(account, hit)).filter(Boolean).slice(0, limit);
      }
    }
    const rows = [];
    for (const folder of db.foldersFor(account.id)) {
      if (rows.length >= limit) break;
      let found = null;
      try {
        found = await remote.findText(client, folder.path, text, limit - rows.length);
      } catch (error) {
        if (http.isRateLimit(error)) throw error;
        continue;
      }
      if (!found || !found.searched) continue;
      pushRows(rows, storeImapHits(account, folder.path, found), limit);
    }
    return rows;
  }));
}

async function searchAccount(account, text, limit) {
  account = bindAccount(account);
  if (account.profile === "outlook") {
    const token = await sidecar.organizeToken(account);
    if (token && token.provider === "microsoft") {
      const hits = await providerApi.searchGraph(token.accessToken, text, Math.min(limit, providerApi.SEARCH_CAP));
      return hits.map((hit) => rememberApiHit(account, hit)).filter(Boolean).slice(0, limit);
    }
  }
  return searchImap(account, text, limit);
}

function searchLocal(params) {
  const query = params || {};
  return listRows(db.searchMessages({
    query: query.query,
    dateFrom: query.dateFrom,
    dateThrough: query.dateThrough,
    sortBy: query.sortBy,
    sortDirection: query.sortDirection,
    accountId: query.accountId || null,
    folderId: query.folderId || null,
    limit: query.limit,
    filterToMe: query.filterToMe === true,
  }, { headersOnly: true, includeSearchPreview: query.includeSearchPreview === true }));
}

async function searchRemote(params) {
  const text = String((params && params.query) || "").trim();
  if (!text) return [];
  const limit = Math.min(Math.max(Number(params && params.limit) || SEARCH_LIMIT, 1), SEARCH_LIMIT);
  const accounts = params && params.accountId
    ? [db.accountById(params.accountId)].filter(Boolean)
    : db.listAccountRows();
  const rows = [];
  let paused = false;
  for (const account of accounts) {
    if (rows.length >= limit) break;
    if (!gateOpen(account.id)) {
      emitSync("paused", { accountId: account.id, message: syncGates.get(account.id)?.message || "Paused for rate limit" });
      paused = true;
      continue;
    }
    try {
      pushRows(rows, await searchAccount(account, text, limit - rows.length), limit);
    } catch (error) {
      if (http.isRateLimit(error)) {
        noteRateLimit(account.id, error);
        paused = true;
        continue;
      }
      throw error;
    }
  }
  if (!rows.length && paused) {
    const error = new Error("Paused for rate limit");
    error.code = "rate_limit";
    throw error;
  }
  return rows.slice(0, limit);
}

const SENDER_EXACT = 50;
const SENDER_REQUESTS = 4;

function readSenderResume(raw) {
  const resume = raw && typeof raw === "object" && !Array.isArray(raw) ? raw : {};
  const capList = (value) => (Array.isArray(value) ? value.slice(0, 5000).map((item) => String(item)) : []);
  const buffers = {};
  const source = resume.buffers && typeof resume.buffers === "object" && !Array.isArray(resume.buffers) ? resume.buffers : {};
  for (const key of Object.keys(source).slice(0, 200)) {
    const list = source[key];
    if (!Array.isArray(list)) continue;
    buffers[String(key)] = list.slice(0, 200).filter((row) => row && typeof row === "object");
  }
  return {
    buffers,
    seenIds: capList(resume.seenIds),
    seenRfc: capList(resume.seenRfc),
    cursors: resume.cursors && typeof resume.cursors === "object" && !Array.isArray(resume.cursors) ? resume.cursors : {},
    exhausted: resume.exhausted && typeof resume.exhausted === "object" && !Array.isArray(resume.exhausted) ? resume.exhausted : {},
    statuses: resume.statuses && typeof resume.statuses === "object" && !Array.isArray(resume.statuses) ? resume.statuses : {},
  };
}

function senderAccountFields(view, order) {
  return {
    accountId: view.id,
    email: view.email || "",
    label: view.label || "",
    name: view.name || "",
    order,
  };
}

function senderSummaries(rows, address, accountId) {
  const out = [];
  for (const row of rows || []) {
    if (!row || !senderHistory.headerMatches(row.from, address)) continue;
    out.push({
      id: row.id,
      accountId,
      subject: row.subject || "",
      date: row.date || "",
      listSortTs: row.listSortTs,
      unread: !!row.unread,
      messageId: row.messageId || "",
    });
  }
  return out;
}

function sortSenderHits(rows) {
  return rows.slice().sort((a, b) => {
    const ta = Number.isFinite(a.listSortTs) ? a.listSortTs : Date.parse(a.date);
    const tb = Number.isFinite(b.listSortTs) ? b.listSortTs : Date.parse(b.date);
    const fa = Number.isFinite(ta);
    const fb = Number.isFinite(tb);
    if (fa && fb && ta !== tb) return tb - ta;
    if (fa && !fb) return -1;
    if (!fa && fb) return 1;
    return String(a.id).localeCompare(String(b.id));
  });
}

function senderFailure(accountId, error) {
  if (http.isRateLimit(error) || (error && error.code === "rate_limit")) {
    noteRateLimit(accountId, error);
    return { status: "rate_limit", message: gmailDiagnosticMessage(error) || "Paused for rate limit", exhausted: false, hits: [], cursor: null };
  }
  const code = error && error.code;
  const status = error && error.status;
  if (code === "auth" || code === "scope_missing" || (!gmailDiagnosticMessage(error) && (status === 401 || status === 403))) {
    return { status: "auth", message: gmailDiagnosticMessage(error) || "Sign in again", exhausted: false, hits: [], cursor: null };
  }
  if (code === "search_unsupported" || code === "filter_unsupported") {
    return { status: "unavailable", message: "Unavailable", exhausted: true, hits: [], cursor: null };
  }
  return { status: "error", message: remote.explain(error), exhausted: false, hits: [], cursor: null };
}

async function refillSenderApi(account, address, cursor, runPage) {
  const exact = [];
  let step = cursor || null;
  let exhausted = false;
  let nextCursor = null;
  for (let round = 0; round < SENDER_REQUESTS && exact.length < SENDER_EXACT; round += 1) {
    const page = await runPage(step, SENDER_EXACT - exact.length);
    const stored = page.stored || (page.hits || []).map((hit) => rememberApiHit(account, hit)).filter(Boolean);
    exact.push(...senderSummaries(stored, address, account.id));
    if (page.short || !page.cursor) {
      exhausted = true;
      nextCursor = null;
      break;
    }
    nextCursor = page.cursor;
    step = page.cursor;
  }
  if (!nextCursor) exhausted = true;
  return { hits: exact, cursor: exhausted ? null : nextCursor, exhausted };
}

async function searchSenderGmailApi(account, address, cursor, token) {
  let pageToken = cursor && cursor.pageToken ? String(cursor.pageToken) : "";
  if (account.mail_transport === "gmail_api") return exclusive(account.id, () => withMailClient(account, token.accessToken, async client => {
    return refillSenderApi(account, address, pageToken ? { pageToken } : null, async (step, limit) => {
      const page = await client.gmail.api.listMessages({ query: senderHistory.gmailFromQuery(address), pageToken: step?.pageToken || "", limit });
      const stored = [];
      for (const row of page.messages) {
        await client.gmail.adopt(await client.gmail.api.getMessage(row.id));
        const cached = db.gmailCopies(account.id, row.id)[0];
        if (cached) stored.push(listRow(cached));
      }
      return { stored, short: !page.nextPageToken, cursor: page.nextPageToken ? { pageToken: page.nextPageToken } : null };
    });
  }));
  return refillSenderApi(account, address, pageToken ? { pageToken } : null, async (step, limit) => {
    const page = await providerApi.searchGmailPage(token.accessToken, senderHistory.gmailFromQuery(address), limit, step && step.pageToken);
    return {
      hits: page.hits,
      short: page.short,
      cursor: page.nextPageToken ? { pageToken: page.nextPageToken } : null,
    };
  });
}

async function searchSenderGraph(account, address, cursor, token) {
  if (cursor && cursor.nextLink && !providerApi.graphSenderNext(String(cursor.nextLink))) {
    return { hits: [], cursor: null, exhausted: true };
  }
  return refillSenderApi(account, address, cursor && cursor.nextLink ? { nextLink: String(cursor.nextLink) } : null, async (step, limit) => {
    const link = step && step.nextLink ? step.nextLink : "";
    const page = await providerApi.searchGraphFromPage(token.accessToken, address, limit, link);
    return {
      hits: page.hits,
      short: page.short,
      cursor: page.nextLink ? { nextLink: page.nextLink } : null,
    };
  });
}

async function searchSenderImapGmail(account, address, cursor) {
  const beforeUid = cursor && Number(cursor.beforeUid) > 0 ? Number(cursor.beforeUid) : 0;
  const password = await secretFor(account);
  return exclusive(account.id, () => withMailClient(account, password, async (client) => {
    let unsupported = null;
    for (const box of GMAIL_ALL) {
      try {
        const found = await remote.findFrom(client, box, address, SENDER_EXACT, { gmail: true, beforeUid });
        if (!found || !found.searched) continue;
        const hits = sortSenderHits(senderSummaries(storeImapHits(account, box, found), address, account.id));
        const more = found.more === true && found.lowestUid > 0;
        return {
          hits,
          cursor: more ? { folderIndex: 0, beforeUid: found.lowestUid } : null,
          exhausted: !more,
        };
      } catch (error) {
        if (http.isRateLimit(error)) throw error;
        if (error && error.code === "mailbox_missing") continue;
        if (error && error.code === "search_unsupported") {
          unsupported = error;
          continue;
        }
        throw error;
      }
    }
    if (unsupported) throw unsupported;
    throw new Error("Gmail All Mail is not available.");
  }));
}

async function searchSenderImap(account, address, cursor) {
  const folders = db.foldersFor(account.id);
  let folderIndex = 0;
  let beforeUid = null;
  const rawIndex = cursor && cursor.folderIndex;
  if (Number.isInteger(rawIndex) && rawIndex >= 0 && rawIndex < folders.length) {
    folderIndex = rawIndex;
    beforeUid = Number(cursor.beforeUid) > 0 ? Number(cursor.beforeUid) : null;
  }
  const password = await secretFor(account);
  return exclusive(account.id, () => withMailClient(account, password, async (client) => {
    const hits = [];
    let scanned = 0;
    let nextCursor = null;
    while (folderIndex < folders.length && scanned < SENDER_REQUESTS) {
      const folder = folders[folderIndex];
      scanned += 1;
      let found = null;
      try {
        found = await remote.findFrom(client, folder.path, address, SENDER_EXACT, { beforeUid: beforeUid || 0 });
      } catch (error) {
        if (http.isRateLimit(error)) throw error;
        if (error && error.code === "mailbox_missing") {
          folderIndex += 1;
          beforeUid = null;
          continue;
        }
        throw error;
      }
      if (found && found.searched) {
        hits.push(...senderSummaries(storeImapHits(account, folder.path, found), address, account.id));
      }
      if (found && found.more && found.lowestUid > 0) {
        nextCursor = { folderIndex, beforeUid: found.lowestUid };
        break;
      }
      folderIndex += 1;
      beforeUid = null;
    }
    const exhausted = !nextCursor && folderIndex >= folders.length;
    if (!nextCursor && folderIndex < folders.length) nextCursor = { folderIndex, beforeUid: null };
    return { hits: sortSenderHits(hits), cursor: nextCursor, exhausted };
  }));
}

async function searchSenderAccount(account, address, cursor) {
  account = bindAccount(account);
  if (account.auth_error) {
    return { status: "auth", message: "Sign in again", exhausted: false, hits: [], cursor: cursor || null };
  }
  if (!gateOpen(account.id)) {
    return { status: "rate_limit", message: "Paused for rate limit", exhausted: false, hits: [], cursor: cursor || null };
  }
  if (account.profile === "gmail") {
    const token = await sidecar.organizeToken(account);
    if (token && token.provider === "google") {
      const page = await searchSenderGmailApi(account, address, cursor, token);
      return { status: "ok", message: "", ...page };
    }
  }
  if (account.profile === "outlook") {
    const token = await sidecar.organizeToken(account);
    if (token && token.provider === "microsoft") {
      const page = await searchSenderGraph(account, address, cursor, token);
      return { status: "ok", message: "", ...page };
    }
  }
  const page = account.profile === "gmail"
    ? await searchSenderImapGmail(account, address, cursor)
    : await searchSenderImap(account, address, cursor);
  return { status: "ok", message: "", ...page };
}

async function senderTask(view, order, address, resume, retryAccountId) {
  const base = senderAccountFields(view, order);
  const id = view.id;
  const prior = resume.statuses && resume.statuses[id] ? resume.statuses[id] : { status: "ok", message: "" };
  const skip = (retryAccountId && retryAccountId !== id) || (!retryAccountId && resume.exhausted[id] === true);
  if (skip) {
    return {
      ...base,
      status: prior.status || "ok",
      message: prior.message || "",
      hits: [],
      cursor: (resume.cursors && resume.cursors[id]) || null,
      exhausted: resume.exhausted[id] === true,
    };
  }
  const account = db.accountById(id);
  if (!account) {
    return { ...base, status: "error", message: "That account is not connected.", hits: [], cursor: null, exhausted: true };
  }
  try {
    const result = await searchSenderAccount(account, address, (resume.cursors && resume.cursors[id]) || null);
    return { ...base, ...result };
  } catch (error) {
    return { ...base, ...senderFailure(id, error) };
  }
}

async function searchSender(params) {
  const raw = String((params && params.address) || "").trim();
  if (!senderHistory.isAddrSpec(raw)) return fail("invalid", "That sender has no email address.");
  const address = raw.toLowerCase();
  try {
    const resume = readSenderResume(params && params.resume);
    const retryAccountId = params && typeof params.retryAccountId === "string" ? params.retryAccountId : "";
    const views = accountViews();
    const accounts = await Promise.all(views.map((view, order) => senderTask(view, order, address, resume, retryAccountId)));
    return ok(senderHistory.pageSenderHistory({
      accounts,
      preferAccountId: params && params.preferAccountId,
      currentId: params && params.currentId,
      currentMessageId: params && params.currentMessageId,
      resume,
    }));
  } catch (error) {
    return fail("search", remote.explain(error));
  }
}

function saveUpload(params) {
  const bytes = params && params.fileBytes ? Buffer.from(params.fileBytes) : null;
  if (!bytes || !bytes.length) return fail("invalid", "That file is empty.");
  if (bytes.length > ATTACHMENT_CAP) {
    return fail("too-large", `That file is ${formatAttachmentSize(bytes.length)}. ${attachmentLimitCopy(null)}`);
  }
  const id = crypto.randomBytes(9).toString("hex");
  const filename = params.filename && String(params.filename).trim() ? String(params.filename).trim() : "attachment";
  const mime = params.mimeType && String(params.mimeType).trim() ? String(params.mimeType).trim() : "application/octet-stream";
  db.saveBlob(id, filename, mime, bytes);
  return ok({ storageUrl: `local:${id}`, pageUrl: null, fileWrapperUrl: `local:${id}`, filename, mimeType: mime, size: bytes.length });
}

const attachmentReaderUrl = pathToFileURL(path.join(__dirname, "../../renderer/index.html")).href;
const attachmentSaveSessions = createAttachmentSaveSessions({
  capture: captureAttachmentSaveSource,
  requests: attachmentRequests,
  async chooseFolder(owner) {
    const { BrowserWindow, dialog } = require("electron");
    const window = BrowserWindow.fromWebContents(owner);
    if (!window || window.isDestroyed()) throw attachmentTransfers.cancelled();
    const choice = await dialog.showOpenDialog(window, {
      title: "Choose an attachment destination", properties: ["openDirectory", "createDirectory"],
    });
    return choice.canceled ? null : choice.filePaths[0];
  },
});

function captureAttachmentSaveSource(params) {
  const { accountId, emailId, attachmentId, folderId, bodyEpoch, filename } = params;
  const validId = value => typeof value === "string" && value.length > 0 && value.length <= 512;
  const unavailable = () => Object.assign(new Error("This attachment is no longer available. Reopen the message before adding it."), { code: "source-unavailable" });
  if (![accountId, emailId, attachmentId].every(validId)
      || bodyEpoch !== (accountEpochs.get(accountId) || 0)) throw unavailable();
  const selection = attachmentSelection({ accountId, emailId, attachmentId });
  if (!selection || selection.row.folder_path !== folderId) throw unavailable();
  const { row, files: [file] } = selection;
  const name = file.filename || "attachment";
  if (name !== filename) throw unavailable();
  const snapshot = attachmentSnapshot(row);
  const url = String(file.storageUrl || "");
  const blobId = !row.local && url.startsWith("local:") ? url.slice(6) : null;
  const blobVersion = blobId && db.blobVersion(blobId);
  const storedSize = blobVersion?.size ?? file.size;
  const decodedSize = row.local || !!blobId || snapshot.account.mail_transport === "gmail_api";
  // IMAP BODYSTRUCTURE often gives the MIME-encoded length. Apply the
  // remaining budget to decoded bytes rather than that estimate.
  const size = Number.isSafeInteger(storedSize) && (decodedSize || storedSize === 0) ? storedSize : undefined;
  const assertCurrent = () => {
    snapshot.assertSnapshot();
    if (row.uid > 0) {
      actions.assertIdentityReady(row.id);
      const folder = db.folderByPath(row.account_id, row.folder_path);
      if (snapshot.account.mail_transport !== "gmail_api" && folder?.uid_validity > 0
          && Number(folder.uid_validity) !== Number(row.uid_validity)) throw unavailable();
    }
    if (blobId) {
      const current = db.blobVersion(blobId);
      if (!blobVersion || !current || Object.keys(blobVersion).some(key => current[key] !== blobVersion[key])) throw unavailable();
    }
  };
  assertCurrent();
  return {
    accountId, emailId, attachmentId, filename: name, size,
    message: { from: row.from_addr || "", subject: row.subject || "", date: row.date_iso || "" },
    assertCurrent,
    async read(options) {
      const [part] = await attachmentParts(row, [file], options);
      if (part.data.length === 0 && decodedSize && size > 0) throw unavailable();
      return part.data;
    },
  };
}

async function attachmentSaveListAnswer(params, event) {
  const owner = event?.sender, frame = event?.senderFrame;
  const page = frame?.url?.split("#", 1)[0];
  if (!owner || owner.isDestroyed() || !frame || frame !== owner.mainFrame
      || (page !== attachmentReaderUrl && page !== attachmentReaderUrl + "?role=reader")) {
    return fail("invalid-review", "Use the attachment save list in the message reader.");
  }
  try { return ok(await attachmentSaveSessions.handle(owner, params)); }
  catch (error) {
    if (["invalid-review", "source-unavailable", "busy", "destination-changed", "cancelled"].includes(error?.code)) {
      return fail(error.code, error.message);
    }
    return fail("attachment", "The attachment save list could not complete this action. Review it and try again.");
  }
}

function attachmentSelection(params, all = false) {
  const id = params && (params.messageId || params.emailId);
  const local = localFolders.isMessage(id) ? localArchive().message(id, false) : null;
  const row = local ? { id: local.id, account_id: localFolders.ACCOUNT_ID, folder_path: local.folderId, subject: local.subject,
    from_addr: local.from, date_iso: local.date, attachments_json: JSON.stringify(local.attachments), local: true } : db.messageById(id);
  if (!row) return null;
  if (params?.accountId && params.accountId !== row.account_id) throw new Error("That attachment does not belong to this mailbox.");
  const attachments = db.jsonList(row.attachments_json);
  if (all) return { row, files: selectableAttachments(attachments, params?.attachmentIds) };
  const explicit = params && params.attachmentId != null;
  const matches = explicit ? attachments.filter(item => String(item.id) === String(params.attachmentId)) : [];
  const wanted = explicit ? (matches.length === 1 ? matches[0] : null) : attachments[0];
  if (!wanted) return null;
  return { row, files: [wanted] };
}

async function bytesFor(params, options) {
  const selection = attachmentSelection(params);
  if (!selection) return null;
  const files = await attachmentParts(selection.row, selection.files, options);
  return { filename: params.filename || files[0].name, data: files[0].data };
}

function selectableAttachments(attachments, ids) {
  const files = (Array.isArray(attachments) ? attachments : []).filter((item) => item && item.id);
  if (ids == null) return files;
  if (!Array.isArray(ids) || !ids.length) return [];
  const wanted = [...new Set(ids.map(id => String(id)))];
  const picked = wanted.map(id => { const matches = files.filter(item => String(item.id) === id); return matches.length === 1 ? matches[0] : null; });
  if (picked.some(item => !item)) throw new Error("An attachment changed or is no longer available. Reopen the message before saving its files.");
  return picked;
}

function attachmentConnection(account) {
  return JSON.stringify([account.created_at, account.auth_kind, account.mail_transport, account.gmail_generation,
    account.username, account.imap_host, account.imap_port, account.imap_tls]);
}

function attachmentSnapshotKey(account, row, connection) {
  return JSON.stringify([account.id, account[ACCOUNT_EPOCH], connection, row.id, row.folder_path, row.uid,
    row.uid_validity, row.gmail_id, row.rfc_message_id, row.attachments_json]);
}

function attachmentPartKey(key, id) {
  return JSON.stringify([key, String(id)]);
}

function attachmentSnapshot(row) {
  if (row.local) {
    const assertSnapshot = () => {
      const current = localArchive().message(row.id, false);
      if (current.folderId !== row.folder_path || JSON.stringify(current.attachments) !== row.attachments_json) throw new Error("This local message changed. Reopen it before saving files.");
    };
    assertSnapshot();
    return { account: { id: localFolders.ACCOUNT_ID }, assertSnapshot, key: row.id };
  }
  const account = bindAccount(db.accountById(row.account_id));
  const connection = attachmentConnection(account);
  const assertSnapshot = () => {
    assertAccountCurrent(account);
    if (attachmentConnection(db.accountById(account.id)) !== connection) throw removedAccountError();
    const current = db.messageById(row.id);
    if (!current || ["account_id", "folder_path", "uid", "uid_validity", "gmail_id", "rfc_message_id", "attachments_json"].some(key => current[key] !== row[key])) {
      throw new Error("The message or its attachments changed. Reopen it before saving its files.");
    }
  };
  assertSnapshot();
  return { account, assertSnapshot, key: attachmentSnapshotKey(account, row, connection) };
}

const DRAFT_INBOX_PAGE_MESSAGES = 20;
const DRAFT_INBOX_PAGE_FILES = 40;
const draftInboxProofKey = crypto.randomBytes(32);

function inboxReviewId(value) {
  return typeof value === "string" && value.length <= 200 && value.trim().length > 0;
}

function validDraftInboxReference({ accountId, draftId, draftRevision, bodyEpoch }) {
  return inboxReviewId(accountId) && inboxReviewId(draftId) && inboxReviewId(draftRevision)
    && Number.isSafeInteger(bodyEpoch) && bodyEpoch >= 0;
}

function assertDraftInboxOwner(owner) {
  if (owner?.isDestroyed?.()) throw attachmentTransfers.cancelled();
  if (!Number.isSafeInteger(owner?.id) || owner.id <= 0
      || !composePage(owner.getURL?.(), path.join(__dirname, "../../renderer/index.html"))) {
    throw new Error("Open the Inbox attachment picker from the draft editor.");
  }
}

function assertDraftInboxBinding(owner, review) {
  const resumed = composeWindows.getResumedDraftOwner(owner);
  if (!resumed || resumed.draftId !== review.draftId
      || resumed.accountId !== review.accountId || resumed.bodyEpoch !== review.bodyEpoch) {
    throw new Error("Open the Inbox attachment picker from the editor for this draft.");
  }
}

function draftInboxReview(params, owner) {
  assertDraftInboxOwner(owner);
  const review = params.inboxAttachmentReview;
  if (params.strictLocal !== true || typeof review?.id !== "string"
      || !/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(review.id)
      || !validDraftInboxReference(review)
      || !Array.isArray(review.recipients) || review.recipients.length !== 3
      || review.recipients.some(value => typeof value !== "string" || value.length > 32_768)) {
    throw new Error("The Inbox attachment review is invalid. Open it again from the draft.");
  }
  assertDraftInboxBinding(owner, review);
  return { id: review.id, accountId: review.accountId, draftId: review.draftId, draftRevision: review.draftRevision,
    bodyEpoch: review.bodyEpoch, recipients: review.recipients, ownerId: owner.id };
}

function savedDraftInboxTarget({ accountId, draftId, draftRevision, bodyEpoch }) {
  const account = bindAccount(db.accountById(accountId));
  if (account[ACCOUNT_EPOCH] !== bodyEpoch) throw removedAccountError();
  const draft = db.messageById(draftId);
  if (!draft?.is_draft || draft.account_id !== account.id || !isSystemDraftFolder(account.id, draft.folder_path)
      || db.draftRevision(draft) !== draftRevision || db.messageHeld(draft.id)) {
    throw Object.assign(new Error("This saved draft changed or was removed. Reopen it before attaching Inbox files."), { code: "draft_conflict" });
  }
  return { account, draft };
}

function resolveResumedDraftOwner(seed) {
  const { ordinaryDraftResume, accountId, draftId, draftRevision, draftBodyEpoch: bodyEpoch } = seed ?? {};
  const reference = { accountId, draftId, draftRevision, bodyEpoch };
  if (ordinaryDraftResume !== true || !validDraftInboxReference(reference) || !ready || !db.isReady()) return null;
  try {
    const { account, draft } = savedDraftInboxTarget(reference);
    return { draftId: draft.id, accountId: account.id, bodyEpoch: account[ACCOUNT_EPOCH] };
  } catch {
    return null;
  }
}

function draftInboxTarget(review) {
  const { account } = savedDraftInboxTarget(review);
  const folder = db.folderByWellKnown(account.id, "inbox");
  const inbox = folder?.path && !remote.isAllMail(folder)
    && (account.mail_transport !== "gmail_api" || folder.provider_id === "INBOX");
  return { account, inbox: inbox ? folder : null };
}

function localInboxParts(row, { account, inbox }) {
  if (!row || !inbox || row.account_id !== account.id || row.folder_path !== inbox.path || row.is_draft || row.draft_pending) return [];
  if (account.mail_transport === "gmail_api" && !row.gmail_id) return [];
  const validity = account.mail_transport === "gmail_api" ? account.gmail_generation : inbox.uid_validity;
  if (row.uid > 0 && validity > 0 && Number(row.uid_validity) !== Number(validity)) return [];
  const files = db.jsonList(row.attachments_json);
  const counts = new Map();
  for (const file of files) {
    const id = file?.id == null ? "" : String(file.id);
    counts.set(id, (counts.get(id) || 0) + 1);
  }
  const snapshot = attachmentSnapshotKey(account, row, attachmentConnection(account));
  const parts = [];
  for (const file of files) {
    if ((typeof file?.id !== "string" && !Number.isSafeInteger(file?.id)) || !inboxReviewId(String(file.id))
        || counts.get(String(file.id)) !== 1) continue;
    if (String(file.storageUrl || "").startsWith("local:")) {
      if (!/^local:[A-Za-z0-9_-]{1,200}$/.test(file.storageUrl)) continue;
      const version = db.blobVersion(file.storageUrl.slice(6));
      if (version && version.size === file.size && version.size > 0 && version.size <= ATTACHMENT_CAP) {
        parts.push({ ...file, generation: version });
      }
    } else if (row.uid > 0) {
      const cacheKey = attachmentPartKey(snapshot, file.id);
      const hit = attachmentCache.describeCompleted(account.id, cacheKey);
      if (hit && hit.size > 0 && hit.size <= ATTACHMENT_CAP) {
        parts.push({ ...file, cacheKey, generation: hit.generation, size: hit.size });
      }
    }
  }
  return parts;
}

function draftInboxSourceProof(review, account, row) {
  // The page issues proofs only for displayed parts. No renderer-supplied blob
  // reference is accepted, and a proof cannot move to another draft or window.
  return crypto.createHmac("sha256", draftInboxProofKey).update(JSON.stringify([review, attachmentConnection(account),
    row.id, row.folder_path, row.uid, row.uid_validity, row.gmail_id, row.rfc_message_id,
    row.from_addr, row.from_display_name, row.subject, row.date_iso, row.attachments_json])).digest();
}

function draftInboxPartProof(sourceProof, file) {
  return crypto.createHmac("sha256", sourceProof).update(JSON.stringify([String(file.id), file.cacheKey || file.storageUrl, file.generation, file.size])).digest("hex");
}

function draftInboxPage(review, cursor) {
  const beforeMessage = cursor?.before;
  const invalidBoundary = beforeMessage !== null && (!Number.isSafeInteger(beforeMessage?.ts) || !inboxReviewId(beforeMessage?.id));
  const invalidResume = cursor?.resumeId == null ? cursor?.resumeIndex != null
    : !inboxReviewId(cursor.resumeId) || !Number.isSafeInteger(cursor.resumeIndex) || cursor.resumeIndex <= 0;
  if (cursor !== null && (invalidBoundary || invalidResume)) {
    throw new Error("This Inbox page is invalid. Reopen the attachment picker.");
  }
  const target = draftInboxTarget(review);
  if (!target.inbox) return { sources: [], nextCursor: null };
  let before = beforeMessage || null;
  const rows = db.selectMessages({ accountId: review.accountId, folderPath: target.inbox.path,
    beforeMessage: before, limit: DRAFT_INBOX_PAGE_MESSAGES + 1 }, { headersOnly: true });
  const memberships = target.account.mail_transport === "gmail_api" ? db.gmailLabelMemberships(rows) : null;
  const sources = [];
  let remaining = DRAFT_INBOX_PAGE_FILES;
  for (const [index, row] of rows.slice(0, DRAFT_INBOX_PAGE_MESSAGES).entries()) {
    const labels = memberships?.get(JSON.stringify([row.account_id, row.gmail_id]))?.labels_json;
    const parts = memberships && row.gmail_id && !db.jsonList(labels).includes("INBOX") ? [] : localInboxParts(row, target);
    const start = cursor?.resumeId === row.id ? cursor.resumeIndex : 0;
    const files = parts.slice(start, start + remaining);
    if (files.length) {
      const proof = draftInboxSourceProof(review, target.account, row);
      sources.push({ id: row.id, from: row.from_addr || row.from_address, subject: row.subject, date: row.date_iso,
        files: files.map(file => ({ id: String(file.id), filename: attachmentName(file), size: file.size,
          proof: draftInboxPartProof(proof, file) })) });
    }
    if (parts.length > start + remaining) return { sources, nextCursor: { before, resumeId: row.id, resumeIndex: start + remaining } };
    remaining -= files.length;
    before = { ts: row.list_sort_ts, id: row.id };
    if (!remaining || index === DRAFT_INBOX_PAGE_MESSAGES - 1) {
      return { sources, nextCursor: rows[index + 1] ? { before } : null };
    }
  }
  return { sources, nextCursor: null };
}

function selectedDraftInboxParts(review, selections) {
  const target = draftInboxTarget(review);
  const sources = new Map();
  const changed = () => new Error("An Inbox message or attachment changed. Open the picker again to review its files.");
  const refs = new Set();
  return selections.map(({ emailId, partId, proof }) => {
    if (!sources.has(emailId)) {
      const row = db.messageById(emailId, { headersOnly: true });
      const files = localInboxParts(row, target);
      if (!files.length) throw changed();
      if (target.account.mail_transport === "gmail_api" && row.gmail_id
          && !db.jsonList(db.gmailMap(review.accountId, row.gmail_id)?.labels_json).includes("INBOX")) throw changed();
      sources.set(emailId, { proof: draftInboxSourceProof(review, target.account, row), files: new Map(files.map(file => [String(file.id), file])) });
    }
    const source = sources.get(emailId);
    const file = source.files.get(partId);
    const ref = file?.cacheKey || file?.storageUrl;
    if (!file || refs.has(ref) || !crypto.timingSafeEqual(Buffer.from(proof, "hex"),
      Buffer.from(draftInboxPartProof(source.proof, file), "hex"))) throw changed();
    refs.add(ref);
    return file;
  });
}

async function draftInboxAttachmentAnswer(channel, params, owner) {
  let request;
  try {
    const review = draftInboxReview(params, owner);
    if (channel === "mail:listFromCache") {
      if (params.checkDraft === true) {
        draftInboxTarget(review);
        return ok({ current: true });
      }
      return ok(draftInboxPage(review, params.cursor ?? null));
    }
    if (channel !== "mail:prepareDraft") throw new Error("This operation is unavailable for Inbox attachment review.");
    const { parts, existingBytes, requestId } = params;
    const pin = params.pinSelection === true;
    if (!inboxReviewId(requestId) || !Array.isArray(parts) || !parts.length || parts.length > DRAFT_INBOX_PAGE_FILES
        || parts.some(part => !inboxReviewId(part?.emailId) || !inboxReviewId(part?.partId)
          || typeof part?.proof !== "string" || !/^[a-f0-9]{64}$/.test(part.proof))
        || (pin ? parts.length !== 1 : parts.some(part => typeof part.contentProof !== "string" || !/^[a-f0-9]{64}$/.test(part.contentProof)))
        || !Number.isSafeInteger(existingBytes) || existingBytes < 0 || existingBytes > ATTACHMENT_CAP) {
      throw new Error("Review the Inbox files again before confirming.");
    }
    request = attachmentRequests.begin(params, owner);
    request.accountId = review.accountId;
    await new Promise(resolve => setImmediate(resolve));
    request.signal.throwIfAborted();
    assertDraftInboxOwner(owner);
    assertDraftInboxBinding(owner, review);
    const files = selectedDraftInboxParts(review, parts);
    if (files.reduce((total, file) => total + file.size, existingBytes) > ATTACHMENT_CAP) {
      throw new Error("These files exceed the draft's 25 MiB outgoing attachment limit.");
    }
    for (const emailId of new Set(parts.map(part => part.emailId))) actions.assertIdentityReady(emailId);
    // Only checked files are read. Bind confirmation to the exact bytes read on
    // selection, including a delete/reinsert that reused a SQLite rowid.
    const attachments = files.map((file, index) => {
      request.signal.throwIfAborted();
      const bytes = file.cacheKey
        ? attachmentCache.readCompleted(review.accountId, file.cacheKey, file.generation, file.size)
        : db.readBlob(file.storageUrl.slice(6), file.generation)?.data;
      if (!bytes || bytes.length !== file.size) throw new Error("The stored Inbox file changed. Select it again.");
      const contentProof = crypto.createHmac("sha256", draftInboxProofKey).update(parts[index].proof).update(bytes).digest("hex");
      if (pin) return { contentProof };
      if (!crypto.timingSafeEqual(Buffer.from(contentProof, "hex"), Buffer.from(parts[index].contentProof, "hex"))) {
        throw new Error("The stored Inbox file changed. Select it again.");
      }
      return { filename: attachmentName(file), mimeType: file.mimeType || file.contentType || "application/octet-stream",
        size: bytes.length, bytes };
    });
    request.signal.throwIfAborted();
    return ok({ attachments });
  } catch (error) {
    if (request?.signal.aborted || error?.code === "cancelled" || error?.name === "AbortError") return fail("cancelled", "cancelled");
    return fail(error.code || "inbox_attachment", error.message);
  } finally { request?.finish(); }
}

async function attachmentParts(row, files, { signal, onProgress = () => {}, maxBytes, useCompleted = false } = {}) {
  signal?.throwIfAborted();
  const fileLimit = maxBytes ?? attachmentTransfers.LIMITS.fileBytes;
  if (row.local) {
    const parts = files.map(file => {
      if (maxBytes != null && Number(file.size) > fileLimit) throw attachmentTransfers.tooLarge();
      const data = localArchive().attachment(row.id, file.id);
      if (maxBytes != null && data.length > fileLimit) throw attachmentTransfers.tooLarge();
      return { name: file.filename || "attachment", data };
    });
    if (parts.reduce((sum, part) => sum + part.data.length, 0) > attachmentTransfers.LIMITS.zipBytes) throw attachmentTransfers.tooLarge();
    return parts;
  }
  const { account, assertSnapshot, key } = attachmentSnapshot(row);
  const parts = new Map(), remoteItems = [];
  let localBytes = 0;
  for (const [index, item] of files.entries()) {
    const stored = String(item.storageUrl || "").startsWith("local:");
    if ((maxBytes == null || stored || account.mail_transport === "gmail_api")
        && Number(item.size) > attachmentTransfers.LIMITS.fileBytes) throw attachmentTransfers.tooLarge();
    if (stored) {
      const blob = db.readBlob(item.storageUrl.slice(6));
      if (!blob?.data) throw new Error("That local attachment is no longer available. Attach the file again.");
      if (blob.data.length > fileLimit) throw attachmentTransfers.tooLarge();
      localBytes += blob.data.length;
      if (localBytes > attachmentTransfers.LIMITS.zipBytes) throw Object.assign(new Error("These files exceed the 128 MiB combined download limit. Save them separately."), { code: "too-large" });
      parts.set(index, { name: item.filename || blob.filename || "attachment", data: Buffer.from(blob.data) });
    } else {
      // A bounded final part must not abort another consumer's full-size read.
      const partKey = attachmentPartKey(key, item.id);
      remoteItems.push({ key: fileLimit === attachmentTransfers.LIMITS.fileBytes ? partKey : JSON.stringify([partKey, fileLimit]), item, index });
    }
  }
  const assertRemote = () => {
    assertSnapshot();
    actions.assertIdentityReady(row.id);
    const folder = db.folderByPath(row.account_id, row.folder_path);
    if (account.mail_transport !== "gmail_api" && folder?.uid_validity > 0 && Number(folder.uid_validity) !== Number(row.uid_validity)) {
      throw Object.assign(new Error("This folder changed. Sync and reopen the message before downloading its files."), { code: "uid_validity_changed" });
    }
  };
  if (remoteItems.length) {
    if (!(row.uid > 0)) throw new Error("That remote attachment is not available on this computer.");
    assertRemote();
    if (useCompleted) {
      // Message preview asks for one part. Reuse an already downloaded full
      // part before starting a separate transfer with a smaller byte cap.
      const item = remoteItems[0];
      const keyForFullRead = attachmentPartKey(key, item.item.id);
      const completed = attachmentCache.describeCompleted(account.id, keyForFullRead);
      if (completed?.size > fileLimit) throw attachedMessage.tooLarge();
      const data = completed && attachmentCache.readCompleted(account.id, keyForFullRead, completed.generation, fileLimit);
      if (data) return [{ name: item.item.filename || "attachment", data }];
    }
    // A large ZIP consumes bounded batches, rather than refusing valid selections
    // just because they contain more files than the pending-transfer budget.
    for (let start = 0; start < remoteItems.length; start += 8) {
      const batch = remoteItems.slice(start, start + 8);
      const downloaded = await attachmentCache.getMany(batch, { accountId: account.id, signal,
        maxTotalBytes: Math.min(maxBytes ?? attachmentTransfers.LIMITS.zipBytes,
          attachmentTransfers.LIMITS.zipBytes - [...parts.values()].reduce((sum, part) => sum + part.data.length, 0)),
        onProgress: value => onProgress({ ...value, index: batch[value.index].index, count: files.length }),
        load: (entries, groupSignal) => updateGate.run(() => exclusive(account.id, async () => {
          groupSignal.throwIfAborted(); assertRemote();
          for (const entry of entries) entry.report({ phase: "connecting", loaded: 0 });
          const password = await secretFor(account);
          groupSignal.throwIfAborted(); assertRemote();
          await withMailClient(account, password, async client => {
            for (const entry of entries) {
              groupSignal.throwIfAborted();
              if (entry.signal.aborted) continue;
              assertRemote(); entry.report({ phase: "downloading", loaded: 0 });
              try {
                const data = await remote.readPart(client, row.folder_path, row.uid, entry.item.item.id, row.uid_validity,
                  { signal: entry.signal, maxBytes: Math.max(1, fileLimit), onProgress: entry.report });
                assertRemote(); if (!entry.signal.aborted) entry.complete(data);
              } catch (error) { entry.fail(entry.signal.aborted ? attachmentTransfers.cancelled() : error); }
            }
          }, { signal: groupSignal });
        }, { queueSignal: groupSignal })) });
      signal?.throwIfAborted(); assertRemote();
      for (const [index, data] of downloaded.entries()) {
        const selected = batch[index];
        parts.set(selected.index, { name: selected.item.filename || "attachment", data });
      }
    }
  }
  signal?.throwIfAborted(); assertSnapshot();
  const result = files.map((_file, index) => parts.get(index));
  if (result.reduce((sum, part) => sum + part.data.length, 0) > attachmentTransfers.LIMITS.zipBytes) throw Object.assign(new Error("These files exceed the 128 MiB combined download limit. Save them separately."), { code: "too-large" });
  return result;
}

// Preserve the old non-overlapping writes, including saves to the same path.
// Recheck each request when it reaches the front; a failed write must not poison it.
let attachmentWriteTail = Promise.resolve();

function queueAttachmentWrite(signal, action) {
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    const cancelQueued = () => {
      // Release the queued action and its attachment bytes without advancing the write tail.
      action = null;
      reject(signal.reason);
    };
    signal.addEventListener("abort", cancelQueued, { once: true });
    const write = attachmentWriteTail.then(() => {
      signal.removeEventListener("abort", cancelQueued);
      return action?.();
    });
    attachmentWriteTail = write.catch(() => {});
    write.then(resolve, reject);
  });
}

async function attachmentOperation(channel, params, owner, frame) {
  let request;
  try {
    request = attachmentRequests.begin(params, owner);
    const zip = channel === "mail:downloadAttachmentsZip";
    const saveLocation = channel === "mail:downloadAttachment"
      ? attachmentRequests.savedLocations.capture(owner, frame, attachmentReaderUrl) : null;
    const selection = attachmentSelection(params, zip);
    if (!selection || !selection.files.length) return fail("not-found", "That attachment is no longer available.");
    const { row, files } = selection;
    const previewMessage = channel === "mail:previewAttachedMessage";
    const previewData = channel === "mail:previewAttachmentData";
    const dataKind = previewData ? attachmentData.kind(files[0]) : "";
    if (previewMessage || previewData) {
      const page = frame?.url?.split("#", 1)[0];
      if (!owner || owner.isDestroyed() || !frame || frame !== owner.mainFrame
          || (page !== attachmentReaderUrl && page !== attachmentReaderUrl + "?role=reader")
          || !params.accountId || params.attachmentId == null
          || !(previewData ? dataKind : attachedMessage.matches(files[0]))) {
        return fail("invalid", previewData ? "Select a CSV, TSV or ZIP attachment in the message reader."
          : "Select an attached email in the message reader.");
      }
    }
    const rename = Object.hasOwn(params || {}, "renameStem");
    let namedSource, proposed;
    if (rename) {
      const page = frame?.url?.split("#", 1)[0];
      if (channel !== "mail:downloadAttachment" || !owner || owner.isDestroyed() || !frame || frame !== owner.mainFrame
          || (page !== attachmentReaderUrl && page !== attachmentReaderUrl + "?role=reader")) {
        return fail("invalid", "Use Save as… in the message reader.");
      }
      namedSource = captureAttachmentSaveSource({ ...params, emailId: row.id });
      proposed = attachmentFilename.proposed(params.renameStem, namedSource.filename);
      if (!proposed) return fail("invalid", "Enter a valid filename without changing the original extension.");
    }
    const snapshot = attachmentSnapshot(row);
    request.accountId = row.account_id;
    const assertCurrent = () => {
      request.signal.throwIfAborted();
      snapshot.assertSnapshot();
      namedSource?.assertCurrent();
    };
    const filename = zip ? zipBytes.zipDownloadName(textEncoding.repairMojibake(row.subject || ""))
      : params.filename || files[0].filename || "attachment";
    let target;
    if (channel === "mail:downloadAttachment" || zip) {
      request.report({ phase: "choosing" });
      const { dialog, BrowserWindow } = require("electron");
      const win = (owner && BrowserWindow.fromWebContents?.(owner)) || BrowserWindow.getFocusedWindow() || BrowserWindow.getAllWindows()[0];
      const picked = await dialog.showSaveDialog(win || undefined, { defaultPath: proposed || filename });
      assertCurrent();
      if (picked.canceled || !picked.filePath) throw attachmentTransfers.cancelled();
      target = picked.filePath;
      if (namedSource && (!path.isAbsolute(target) || !attachmentFilename.nativeSelection(path.basename(target), namedSource.filename))) {
        return fail("invalid", "The chosen filename is invalid or changes the original extension. Try Save as… again.");
      }
    }
    assertCurrent();
    const transfer = { signal: request.signal, onProgress: value => request.report(value) };
    if (previewMessage) {
      try {
        const [part] = await attachmentParts(row, files, { ...transfer, maxBytes: attachedMessage.MAX_BYTES, useCompleted: true });
        assertCurrent();
        const result = await attachedMessage.parse(part.data, request.signal);
        assertCurrent();
        return ok(result);
      } catch (error) {
        if (error?.code === "too-large") throw attachedMessage.tooLarge();
        throw error;
      }
    }
    if (previewData) {
      try {
        const [part] = await attachmentParts(row, files, { ...transfer, maxBytes: attachmentData.maxBytes(dataKind), useCompleted: true });
        assertCurrent();
        const result = await attachmentData.parse(part.data, dataKind, request.signal);
        assertCurrent();
        return ok(result);
      } catch (error) {
        if (error?.code === "too-large") throw attachmentData.tooLarge(dataKind);
        throw error;
      }
    }
    const parts = namedSource ? [{ data: await namedSource.read(transfer) }] : await attachmentParts(row, files, transfer);
    assertCurrent();
    if (zip) request.report({ phase: "packing" });
    const data = zip ? await zipBytes.zipFilesAsync(parts, { signal: request.signal }) : parts[0].data;
    if (channel === "mail:fetchAttachmentBytes") return ok(data);
    assertCurrent();
    if (channel === "mail:openAttachmentExternally") {
      const dir = path.join(os.tmpdir(), "morrow-mail-attachments");
      fs.mkdirSync(dir, { recursive: true });
      const safe = filename.replace(/[^\w.\- ()[\]]+/g, "_").slice(0, 120) || "attachment";
      target = path.join(dir, `${crypto.randomUUID()}-${safe}`);
    }
    // A started write can finish after cancellation; never launch an external
    // application or report a stale request as current after this await.
    request.report({ phase: "waitingToSave" });
    const savedStat = await queueAttachmentWrite(request.signal, () => {
      assertCurrent();
      request.report({ phase: "writing" });
      if (saveLocation) return saveLocation.write(target, data, !!namedSource);
      return fs.promises.writeFile(target, data, { mode: 0o600, ...(namedSource ? { flag: "wx" } : {}) });
    });
    assertCurrent();
    if (channel === "mail:openAttachmentExternally") {
      request.report({ phase: "opening" });
      const opened = await require("electron").shell.openPath(target);
      if (opened) return fail("open", opened);
    }
    if (saveLocation) return ok({ savedLocation: saveLocation.finish(target, savedStat) });
    return ok({ path: target });
  } catch (error) {
    if (request?.signal.aborted || error?.code === "cancelled" || error?.name === "AbortError") return fail("cancelled", "cancelled");
    if (error?.code === "EEXIST" && Object.hasOwn(params || {}, "renameStem")) {
      return fail("name-taken", "That name is already taken. The existing file was kept. Choose another name.");
    }
    return fail(error?.code || "attachment", remote.explain(error));
  } finally { request?.finish(); }
}

async function revealSavedAttachment(params, event) {
  try {
    return ok(await attachmentRequests.savedLocations.reveal(event?.sender, event?.senderFrame, attachmentReaderUrl,
      params, target => require("electron").shell.showItemInFolder(target)));
  } catch {
    return fail("saved-location-unavailable", "This save location is no longer available. The file may have moved or changed.");
  }
}

async function prepareForward(params, owner) {
  let request;
  try {
    request = attachmentRequests.begin(params, owner);
    // A forward owns every original file. A stale renderer selection must not
    // turn preparation into a successful partial forward.
    const selection = attachmentSelection({ ...params, attachmentIds: undefined }, true);
    if (!selection) throw new Error("That message is no longer available.");
    const { row, files } = selection;
    request.accountId = row.account_id;
    const snapshot = attachmentSnapshot(row);
    const check = () => { request.signal.throwIfAborted(); snapshot.assertSnapshot(); };
    check();
    const ids = files.map(file => String(file.id));
    if (!Array.isArray(params.attachmentIds) || JSON.stringify(params.attachmentIds.map(String)) !== JSON.stringify(ids)
        || files.length !== db.jsonList(row.attachments_json).length
        || files.some(file => !file?.id) || new Set(ids).size !== files.length || (!files.length && row.has_attachments)) {
      throw new Error("The original attachments changed. Reopen the message before forwarding.");
    }
    if (files.reduce((sum, file) => sum + (Number(file.size) || 0), 0) > ATTACHMENT_CAP) {
      throw new Error("The original files exceed the 25 MiB outgoing attachment limit.");
    }
    const parts = await attachmentParts(row, files, { signal: request.signal, onProgress: value => request.report(value) });
    check();
    if (parts.some(part => !part.data.length) || parts.reduce((sum, part) => sum + part.data.length, 0) > ATTACHMENT_CAP) {
      throw new Error("An original file is empty or the files exceed the 25 MiB outgoing attachment limit.");
    }
    // Publish only after every read succeeds, without editing the original mail.
    const attachments = db.transaction(() => {
      check();
      return files.map((file, index) => {
        const part = parts[index];
        if (String(file.storageUrl || "").startsWith("local:")) return { ...file, size: part.data.length };
        const id = crypto.randomBytes(9).toString("hex");
        db.saveBlob(id, file.filename || part.name, file.mimeType || "application/octet-stream", part.data);
        return { ...file, id, storageUrl: `local:${id}`, size: part.data.length };
      });
    });
    return ok({ emailId: row.id, accountId: row.account_id, attachments });
  } catch (error) {
    if (request?.signal.aborted || error?.code === "cancelled" || error?.name === "AbortError") return fail("cancelled", "cancelled");
    return fail(error?.code || "forward_prepare", (error.message || String(error)) + " The forward was not opened. Retry from the original message; nothing was sent.");
  } finally { request?.finish(); }
}

async function prepareDraft(params, owner) {
  let request;
  try {
    request = attachmentRequests.begin(params, owner);
    let row = db.messageById(params.emailId);
    if (!row?.is_draft) throw new Error("That draft is no longer available.");
    request.accountId = row.account_id;
    row = await ensureBody(row);
    if (!row?.is_draft || !row.body_complete || row.body_warning) throw new Error("The complete draft body could not be downloaded. Reopen it to retry.");
    const revision = db.draftRevision(row);
    if (params.draftRevision !== revision) throw new Error("This draft changed. Reopen the current revision before editing.");
    const snapshot = attachmentSnapshot(row), files = db.jsonList(row.attachments_json);
    const check = () => {
      request.signal.throwIfAborted(); snapshot.assertSnapshot();
      if (db.draftRevision(db.messageById(row.id)) !== revision) throw new Error("This draft changed while its files were loading. Reopen it.");
    };
    check();
    if (files.some(file => !file?.id) || files.reduce((sum, file) => sum + (Number(file.size) || 0), 0) > ATTACHMENT_CAP) {
      throw new Error("This draft's files cannot be prepared within the 25 MiB outgoing attachment limit.");
    }
    const parts = await attachmentParts(row, files, { signal: request.signal, onProgress: value => request.report(value) });
    check();
    if (parts.some(part => !part.data.length) || parts.reduce((sum, part) => sum + part.data.length, 0) > ATTACHMENT_CAP) {
      throw new Error("This draft contains an empty file or exceeds the 25 MiB outgoing attachment limit.");
    }
    // Hydration is not an edit. Keep the source row/revision intact for queued
    // cleanup proofs; publish all local files atomically after every read succeeds.
    const attachments = db.transaction(() => {
      check();
      return files.map((file, index) => {
        const part = parts[index];
        if (String(file.storageUrl || "").startsWith("local:")) return { ...file, size: part.data.length };
        const id = crypto.randomBytes(9).toString("hex");
        db.saveBlob(id, file.filename || part.name, file.mimeType || "application/octet-stream", part.data);
        return { ...file, id, storageUrl: `local:${id}`, size: part.data.length };
      });
    });
    return ok({ email: { ...detailOf(row), attachments } });
  } catch (error) {
    if (request?.signal.aborted || error?.code === "cancelled") return fail("cancelled", "cancelled");
    return fail(error?.code || "draft_prepare", (error.message || String(error)) + " The saved draft was retained. Retry from Drafts; nothing was sent.");
  } finally { request?.finish(); }
}

function signatureText(value) {
  return typeof value === "string" ? value.trim() : "";
}

function publicSignature(row) {
  const out = { id: row.id, accountId: row.account_id, name: row.name };
  if (row.body_html) out.html = row.body_html;
  else out.text = row.body_text || "";
  return out;
}

function signaturePack(accountId) {
  const rows = db.listSignatures(accountId || null);
  const per = {};
  for (const row of db.signatureDefaults()) per[row.account_id] = row.id;
  const byDomain = {};
  for (const row of db.listSignatureDomains()) {
    if (!byDomain[row.account_id]) byDomain[row.account_id] = {};
    byDomain[row.account_id][row.domain] = row.signature_id;
  }
  return {
    signatures: rows.map(publicSignature),
    defaultSignatureId: accountId ? (per[accountId] || null) : null,
    defaultSignaturePerAccount: per,
    signatureByDomainPerAccount: byDomain,
  };
}

function upsertSignature(params) {
  const accountId = params && params.accountId ? String(params.accountId) : "";
  const id = params && params.id ? String(params.id) : "";
  const existing = id ? db.signatureById(id) : null;
  if (id && !existing) return fail("not-found", "That signature is gone.");
  const owner = accountId || (existing && existing.account_id) || "";
  if (!owner || !db.accountById(owner)) return fail("not-found", "Connect an account before saving a signature.");
  if (existing && existing.account_id !== owner) return fail("not-found", "That signature is gone.");
  const name = signatureText(params && params.name);
  const text = signatureText(params && params.text);
  const html = signatureText(params && params.html);
  if (!name) return fail("invalid", "Add a name.");
  if (!text && !html) return fail("invalid", "Add signature text.");
  let domains;
  if (Array.isArray(params && params.domains)) {
    try { domains = composePolicy.normalizeDomainKeys(params.domains); }
    catch (error) { return fail("invalid", error instanceof Error ? error.message : String(error)); }
  }
  let saved;
  try {
    saved = db.saveSignature({
      id: existing ? existing.id : `sig-${crypto.randomBytes(8).toString("hex")}`,
      accountId: owner,
      name,
      bodyText: html ? null : text,
      bodyHtml: html || null,
      isDefault: params && params.isDefault,
      domains,
    });
  } catch (error) {
    return fail("invalid", error instanceof Error ? error.message : String(error));
  }
  return ok(publicSignature(saved));
}

function deleteSignature(params) {
  const id = params && params.id ? String(params.id) : "";
  const existing = db.signatureById(id);
  if (!existing) return fail("not-found", "That signature is gone.");
  const accountId = params && params.accountId ? String(params.accountId) : "";
  if (accountId && existing.account_id !== accountId) return fail("not-found", "That signature is gone.");
  db.deleteSignature(id);
  return ok(true);
}

function displayAddress(value) {
  if (Array.isArray(value)) return value.map((item) => String(item || "").trim()).filter(Boolean).join(", ");
  return String(value || "").trim();
}

function storedAddress(value) {
  if (Array.isArray(value)) return value.map((item) => String(item || "").trim()).filter(Boolean);
  return String(value || "").trim();
}

function hasRecipient(to, cc, bcc) {
  return !!(displayAddress(to) || displayAddress(cc) || displayAddress(bcc));
}

const scheduledDelivering = new Set();
const outboxWakes = new Map();

function clearOutboxWake(id) {
  const timer = outboxWakes.get(id);
  if (timer) clearTimeout(timer);
  outboxWakes.delete(id);
}

function armOutboxWake(id, sendAt) {
  clearOutboxWake(id);
  const dueAt = Number(sendAt);
  const delay = Math.max(0, dueAt - Date.now());
  const timer = setTimeout(() => {
    outboxWakes.delete(id);
    // The timer clock can lead Date.now() by 1ms. Pumping then misses send_at,
    // and this one-shot wake would not run again until the 15s schedule poll.
    if (Date.now() < dueAt) {
      armOutboxWake(id, dueAt);
      return;
    }
    pumpScheduled().catch(() => {});
  }, delay);
  if (typeof timer.unref === "function") timer.unref();
  outboxWakes.set(id, timer);
}

function armPendingOutboxWakes() {
  let rows = [];
  try { rows = db.listScheduled(""); } catch { return; }
  for (const row of rows) {
    if (!row || row.status !== "pending") continue;
    let payload = {};
    try { payload = JSON.parse(row.payload_json) || {}; } catch { continue; }
    if (payload.outbox === true) armOutboxWake(row.id, row.send_at);
  }
}

function agentTodoOf(input) {
  const todo = input && input.agentTodo;
  if (!todo || typeof todo !== "object" || Array.isArray(todo)) return null;
  const messageId = String(todo.messageId || "").trim().slice(0, 120);
  if (!messageId) return null;
  return { messageId, accountId: String(todo.accountId || "").trim().slice(0, 120) };
}

function outboxNoticeSeed(row, payload, presented) {
  const html = presented && typeof presented.htmlBody === "string" ? presented.htmlBody : (typeof payload.body === "string" ? payload.body : "");
  const seed = {
    recoveredSnapshot: true,
    accountId: row.account_id,
    to: payload.to,
    cc: payload.cc,
    bcc: payload.bcc,
    subject: (presented && presented.subject) || payload.subject || "",
    body: html,
    htmlBody: html,
    fromAddress: payload.fromAddress,
    fromDisplayName: typeof payload.fromDisplayName === "string" ? payload.fromDisplayName : "",
    attachments: payload.attachments,
    draftId: payload.draftId,
    draftRevision: payload.draftRevision,
    inReplyTo: payload.inReplyTo || "",
    sourceMessageId: payload.sourceMessageId || "", kind: payload.kind || "new",
    threadId: payload.threadId || "",
  };
  const todo = agentTodoOf(payload);
  if (todo) seed.agentTodo = todo;
  return seed;
}

function publicScheduled(row) {
  let payload = {};
  try { payload = JSON.parse(row.payload_json) || {}; } catch { payload = {}; }
  let receipt = {};
  try { receipt = JSON.parse(row.receipt_json) || {}; } catch { receipt = {}; }
  const out = {
    id: row.id,
    accountId: row.account_id,
    to: displayAddress(payload.to),
    subject: payload.subject || "",
    sendAt: new Date(row.send_at).toISOString(),
    status: scheduledDelivering.has(row.id) ? "sending" : (row.status || "pending"),
    messageId: row.message_id || undefined,
    acceptedRecipients: deliveryReceipt.addresses(receipt.accepted),
    rejectedRecipients: deliveryReceipt.addresses(receipt.rejected),
  };
  const cc = displayAddress(payload.cc);
  const bcc = displayAddress(payload.bcc);
  if (cc) out.cc = cc;
  if (bcc) out.bcc = bcc;
  if (row.error) out.error = row.error;
  if (payload.outbox === true) {
    out.outbox = true;
    if (payload.fromAddress) out.fromAddress = payload.fromAddress;
    if (typeof payload.fromDisplayName === "string") out.fromDisplayName = payload.fromDisplayName;
    out.htmlBody = typeof payload.body === "string" ? payload.body : "";
    if (payload.draftId) out.draftId = payload.draftId;
    if (typeof payload.draftRevision === "string") out.draftRevision = payload.draftRevision;
    if (payload.inReplyTo) out.inReplyTo = payload.inReplyTo;
    if (payload.sourceMessageId) { out.sourceMessageId = payload.sourceMessageId; out.kind = payload.kind; }
    if (payload.threadId) out.threadId = payload.threadId;
    if (Array.isArray(payload.attachments) && payload.attachments.length) out.attachments = payload.attachments;
    out.hasAttachments = Array.isArray(payload.attachments)
      ? db.hasOutgoingFileAttachments(payload.attachments)
      : payload.hasFileAttachments === true;
  }
  return out;
}

function savedDisposition(accountId, input) {
  const draft = db.messageById(input.draftId || input.emailId);
  if (!draft?.is_draft || draft.account_id !== accountId || !draft.disposition_json) return null;
  try { return JSON.parse(draft.disposition_json); } catch { return null; }
}

function scheduleSend(params) {
  const input = params || {};
  const account = db.accountById(input.accountId);
  if (!account) return fail("not-found", "Choose an account before scheduling.");
  let fromAddress, fromDisplayName;
  try { ({ fromAddress, fromDisplayName } = composeIdentity.outgoingIdentity(account, input.fromAddress, input.fromDisplayName)); }
  catch (error) { return fail("invalid_from", error.message); }
  const to = storedAddress(input.to);
  const cc = storedAddress(input.cc);
  const bcc = storedAddress(input.bcc);
  if (!hasRecipient(to, cc, bcc)) return fail("invalid", "Add a recipient.");
  const outbox = input.outbox === true;
  const when = Date.parse(input.sendAt);
  if (outbox) {
    if (!Number.isFinite(when) || when < Date.now()) return fail("send_at_in_past", "Undo send could not be queued.");
    // shortcut: 31s absorbs a slow IPC hop, the setting max stays 30 seconds
    if (when > Date.now() + 31000) return fail("invalid", "Undo send waits at most 30 seconds.");
  } else if (!Number.isFinite(when) || when <= Date.now() + 1000) {
    return fail("send_at_in_past", "Pick a time in the future.");
  }
  const presented = textEncoding.presentMessage({
    subject: input.subject ? String(input.subject).trim() : "",
    htmlBody: typeof input.body === "string" ? input.body : "",
  });
  const disposition = db.captureDisposition(account.id, input) || savedDisposition(account.id, input);
  const payload = {
    disposition,
    sourceMessageId: input.sourceMessageId, kind: input.kind,
    to,
    cc,
    bcc,
    subject: presented.subject,
    body: presented.htmlBody || "",
    fromAddress,
    fromDisplayName,
  };
  if (input.draftId) payload.draftId = input.draftId;
  if (input.emailId) payload.emailId = input.emailId;
  if (typeof input.draftRevision === "string") payload.draftRevision = input.draftRevision;
  if (input.inReplyTo) payload.inReplyTo = input.inReplyTo;
  if (input.threadId) payload.threadId = input.threadId;
  if (Array.isArray(input.references)) payload.references = input.references;
  const agentTodo = agentTodoOf(input);
  if (agentTodo) payload.agentTodo = agentTodo;
  const agentLearning = require("../agent-learning").sanitize(input.agentLearning);
  if (agentLearning) payload.agentLearning = agentLearning;
  // Outbox is the undo delay on the scheduled queue, not a second send path.
  if (outbox) payload.outbox = true;
  const resolved = resolveAttachments(input.attachments, account);
  if (resolved.error) return fail(resolved.error.code, resolved.error.message);
  if (resolved.meta.length) payload.attachments = resolved.meta;
  const saved = db.insertScheduled({
    id: `sched-${crypto.randomBytes(8).toString("hex")}`,
    accountId: account.id,
    payloadJson: JSON.stringify(payload),
    sendAt: when,
    createdAt: Date.now(),
  });
  if (outbox) {
    armOutboxWake(saved.id, when);
    try { emitAccounts({ scheduledUpdated: true }); } catch { /* the row is queued even if the shell missed the refresh */ }
  }
  return ok(publicScheduled(saved));
}

function listScheduled(params) {
  const accountId = params && params.accountId ? String(params.accountId) : "";
  if (params?.id) {
    const row = db.scheduledById(String(params.id));
    return ok(row && (!accountId || accountId === row.account_id) ? [publicScheduled(row)] : []);
  }
  if (params?.summary === true) {
    const overview = db.scheduledOverview(accountId, params);
    return ok({ ...overview, rows: overview.rows.map(publicScheduled), selected: overview.selected ? publicScheduled(overview.selected) : null });
  }
  return ok(db.listScheduled(accountId).map(publicScheduled));
}

function scheduledSnapshot(row) {
  return {
    id: row.id,
    accountId: row.account_id,
    payloadJson: row.payload_json,
    sendAt: row.send_at,
    status: ["failed", "unknown", "sent", "partial"].includes(row.status) ? row.status : row.status === "sending" ? "unknown" : "pending",
    messageId: row.message_id || null,
    receiptJson: row.receipt_json || null,
    error: row.error || "",
    createdAt: row.created_at,
  };
}

function cancelScheduled(params) {
  const id = params && params.id ? String(params.id) : "";
  if (scheduledDelivering.has(id)) return fail("sending", "Delivery has started. It can no longer be canceled or edited. Check Sent before retrying.");
  const row = db.scheduledById(id);
  if (!row) return fail("not-found", "That scheduled send is gone.");
  const snapshot = scheduledSnapshot(row);
  if (params && params.recoverDraft === true) {
    const recovered = editScheduled(params);
    if (!recovered.success) return recovered;
    clearOutboxWake(id);
    return ok({ id, snapshot, ...recovered.data });
  }
  clearOutboxWake(id);
  let outbox = false;
  try { outbox = JSON.parse(row.payload_json).outbox === true; } catch { outbox = false; }
  if (!db.deleteScheduled(id)) return fail("not-found", "That scheduled send is gone.");
  if (outbox) {
    try { emitAccounts({ scheduledUpdated: true }); } catch { /* the row is already gone */ }
  }
  return ok({ id, snapshot });
}

function restoreScheduled(params) {
  const snap = params && params.snapshot;
  if (!snap || typeof snap !== "object") return fail("invalid", "That scheduled send cannot be restored.");
  const id = String(snap.id || "");
  if (!/^[\w.-]{1,80}$/.test(id)) return fail("invalid", "That scheduled send cannot be restored.");
  const account = db.accountById(String(snap.accountId || ""));
  if (!account) return fail("not-found", "That mailbox is no longer connected.");
  if (scheduledDelivering.has(id)) return fail("sending", "Delivery has started. It can no longer be canceled or edited. Check Sent before retrying.");
  if (db.scheduledById(id)) return fail("conflict", "That scheduled send is already queued.");
  const raw = typeof snap.payloadJson === "string" ? snap.payloadJson : "";
  let payload;
  try { payload = JSON.parse(raw); } catch { return fail("invalid", "That scheduled send cannot be restored."); }
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) return fail("invalid", "That scheduled send cannot be restored.");
  if (!hasRecipient(payload.to, payload.cc, payload.bcc)) return fail("invalid", "That scheduled send cannot be restored.");
  const when = Number(snap.sendAt);
  if (!Number.isFinite(when)) return fail("invalid", "That scheduled send cannot be restored.");
  const status = ["failed", "unknown", "sent", "partial"].includes(snap.status) ? snap.status : snap.status === "sending" ? "unknown" : "pending";
  const saved = db.insertScheduled({
    id,
    accountId: account.id,
    payloadJson: raw,
    sendAt: when,
    createdAt: Number(snap.createdAt) || Date.now(),
    status,
    error: status !== "pending" ? String(snap.error || "Check Sent before recovering this delivery.") : null,
    messageId: typeof snap.messageId === "string" ? snap.messageId : null,
    receiptJson: typeof snap.receiptJson === "string" ? snap.receiptJson : null,
  });
  return ok(publicScheduled(saved));
}

function editScheduled(params) {
  const id = String((params && params.id) || "");
  if (scheduledDelivering.has(id)) return fail("sending", "Delivery has started. It can no longer be canceled or edited. Check Sent before retrying.");
  const row = db.scheduledById(id);
  if (!row) return fail("not-found", "That scheduled send is gone. Refresh the queue and check Sent.");
  if (row.status === "sending") return fail("sending", "Delivery has started. Check Sent before retrying.");
  const needsReview = ["unknown", "sent", "partial"].includes(row.status);
  if (needsReview && params.acknowledgeDelivery !== true) return fail("delivery_review", "Check Sent first. Recovering this copy and sending it may duplicate an earlier delivery.");
  const result = recoverScheduledDraft(row);
  if (result.success) emitAccounts();
  return result;
}

function recoverScheduledDraft(row) {
  const account = db.accountById(row.account_id);
  const drafts = account && db.folderByWellKnown(account.id, "drafts");
  if (!drafts) return fail("not-found", "This mailbox has no Drafts folder. The queued message is unchanged.");
  let payload;
  try { payload = JSON.parse(row.payload_json); } catch { return fail("invalid", "The queued content cannot be read. It has not been changed."); }
  let partialWarning = "";
  if (row.status === "partial") {
    let receipt = {};
    try { receipt = JSON.parse(row.receipt_json) || {}; } catch { /* an unverified receipt yields no recipients */ }
    const retry = deliveryReceipt.retryRecipients(payload, receipt);
    payload = { ...payload, to: retry.to, cc: retry.cc, bcc: retry.bcc };
    partialWarning = "This draft includes only verified rejected recipients; accepted recipients were removed. Review before explicitly sending."
      + (retry.unresolved.length || !retry.to.length && !retry.cc.length && !retry.bcc.length
        ? " Some recipient details could not be safely matched. Add only failed addresses after reviewing the receipt." : "");
  }
  const resolved = resolveAttachments(payload.attachments, account);
  if (resolved.error) return fail(resolved.error.code, resolved.error.message);
  const presented = textEncoding.presentMessage({
    subject: payload.subject || "",
    htmlBody: payload.body || "",
  });
  const html = presented.htmlBody || "";
  const text = presented.textBody || plainFromHtml(html);
  const now = new Date();
  const emailId = db.newMessageId();
  db.scheduledToDraft(row.id, {
    id: emailId, accountId: account.id, folderPath: drafts.path,
    threadId: payload.threadId || emailId, inReplyTo: payload.inReplyTo || null,
    disposition: payload.disposition || null,
    rfcMessageId: rfcMessageId(account.email), subject: presented.subject,
    from: payload.fromAddress || account.email, fromDisplayName: typeof payload.fromDisplayName === "string" ? payload.fromDisplayName : "",
    to: addrList(payload.to), cc: addrList(payload.cc), bcc: addrList(payload.bcc),
    date: now.toISOString(), listSortTs: now.getTime(), isDraft: true,
    hasAttachments: db.hasOutgoingFileAttachments(resolved.meta),
    attachments: resolved.meta,
    htmlBody: html, textBody: text,
    snippet: plainFromHtml(html).replace(/\s+/g, " ").trim().slice(0, 180), bodyComplete: true,
    recipientHeaders: { replyTo: [] },
  });
  const agentTodo = agentTodoOf(payload);
  return ok({ emailId, accountId: account.id, sendAt: new Date(row.send_at).toISOString(),
    ...(agentTodo ? { agentTodo } : {}),
    warning: partialWarning || (["unknown", "sent"].includes(row.status) ? "This message may already have been delivered. Check Sent before explicitly sending or scheduling this recovered draft." : "") });
}

const PRE_ACCEPT_CODES = new Set(["EENVELOPE", "ENOTFOUND", "ECONNREFUSED", "EAI_AGAIN"]);
const CERT_CODES = new Set([
  "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
  "CERT_HAS_EXPIRED",
  "ERR_TLS_CERT_ALTNAME_INVALID",
  "DEPTH_ZERO_SELF_SIGNED_CERT",
  "SELF_SIGNED_CERT_IN_CHAIN",
  "CERT_SIGNATURE_FAILURE",
]);
const PRE_ACCEPT_COMMANDS = new Set(["CONN", "AUTH", "EHLO", "HELO", "STARTTLS", "MAIL FROM", "RCPT TO"]);
let smtpSenderForTest = null;

function setSmtpSenderForTest(fn) {
  smtpSenderForTest = typeof fn === "function" ? fn : null;
}

function provedRefusal(error) {
  if (!error || typeof error !== "object") return "";
  const code = typeof error.code === "string" ? error.code : "";
  const command = typeof error.command === "string" ? error.command.toUpperCase() : "";
  const responseCode = Number(error.responseCode);
  const proved = PRE_ACCEPT_CODES.has(code) || CERT_CODES.has(code)
    || error.operationIssued === false
    || code === "EAUTH" || code === "EMESSAGE" || code === "auth"
    || (Number.isFinite(responseCode) && responseCode >= 400)
    || (PRE_ACCEPT_COMMANDS.has(command) && responseCode >= 400);
  if (!proved) return "";
  return remote.explain(error, "") || code || command || "The mail server refused the message.";
}

async function fileSentMessage(account, password, options, info, messageId, extra) {
  const sent = db.folderByWellKnown(account.id, "sentitems");
  const emailId = db.newMessageId();
  const when = new Date();
  const keptId = (info && info.messageId) || messageId;
  const files = (extra && extra.files) || [];
  const attachments = (extra && extra.meta) || [];
  const receipt = deliveryReceipt.fromSmtp(info, messageId);
  const confirmedRecipient = sentFollowup.confirmation(receipt.accepted, receipt.rejected, options);
  if (sent) {
    db.insertMessage({
      id: emailId,
      accountId: account.id,
      folderPath: sent.path,
      threadId: (extra && extra.threadId) || emailId,
      rfcMessageId: keptId,
      subject: options.subject,
      snippet: plainFromHtml(options.html).replace(/\s+/g, " ").trim().slice(0, 180),
      from: typeof options.from === "object" ? options.from.address : options.from,
      fromDisplayName: typeof options.from === "object" ? options.from.name || "" : "",
      to: options.to,
      cc: options.cc,
      bcc: options.bcc,
      date: when.toISOString(),
      dateSource: "local",
      listSortTs: when.getTime(),
      isDraft: false,
      hasAttachments: db.hasOutgoingFileAttachments(attachments),
      attachments,
      htmlBody: options.html,
      textBody: options.text,
      bodyComplete: true,
      dsnRedraft: !files.length && dsn.messageId(keptId)
        ? dsn.originalEvidence(options.html ? (options.text?.trim() ? "both" : "html") : "text", deliveryReceipt.addresses(info?.accepted)) : null,
      recipientHeaders: { replyTo: [], ...(confirmedRecipient ? { followupConfirmedRecipient: confirmedRecipient } : {}) },
      inReplyTo: (extra && extra.inReplyTo) || null,
    });
    if (account.mail_transport === "gmail_api" && info?.providerId) {
      const mapping = db.rememberGmail(account.id, { providerId: info.providerId, labelIds: ["SENT"] });
      db.updateMessage(emailId, { gmail_id: info.providerId, uid: mapping.local_uid, uid_validity: account.gmail_generation });
      return { emailId, messageId: keptId };
    }
    if (password && account.profile !== "gmail") {
      try {
        const raw = await remote.buildRaw({ ...options, messageId: keptId });
        const appended = await withMailClient(account, password, (client) => remote.appendRaw(client, sent.path, raw, ["\\Seen"]));
        if (appended && appended.uid) {
          db.updateMessage(emailId, {
            uid: Number(appended.uid),
            uid_validity: Number(appended.uidValidity) || 0,
          });
        }
      } catch {
        // The SMTP send already succeeded. The next sync adopts the Sent copy by message id.
      }
    } else if (password) {
      try {
        const report = await withMailClient(account, password, (client) => remote.syncFolder(client, sent.path, { limit: 40 }));
        await db.applyFolderSyncAsync(account.id, sent.path, report);
      } catch {
        // The local Sent row stays until a later sync can adopt it.
      }
    }
  }
  return { emailId, messageId: keptId };
}

async function submitSmtp(input) {
  const account = input && input.account;
  const options = input && input.options;
  const messageId = input && input.messageId;
  if (!account || !options || !messageId) return { kind: "rejected", refusal: "Missing message id." };
  let accepted = false;
  let receipt;
  let authorizationError;
  const dispositionOwner = { ...account, [ACCOUNT_EPOCH]: accountEpochs.get(account.id) || 0 };
  try {
    const sentResult = await exclusive(account.id, async () => {
      let info;
      let password = "";
      let credentialError;
      if (!smtpSenderForTest) {
        try { password = await secretFor(account); } catch (error) { credentialError = error; }
      }
      // Keep this gate synchronous and adjacent to the transport invocation:
      // mailbox queueing and failed/successful credential waits can outlive a
      // bot grant. Revalidation also preserves the authorization error contract.
      if (input.beforeSubmit) {
        try { input.beforeSubmit(); } catch (error) { authorizationError = error; throw error; }
      }
      if (credentialError) throw credentialError;
      const submissionRevision = secrets.revision(account.id);
      if (smtpSenderForTest) info = await smtpSenderForTest({ account, options, messageId });
      else info = await remote.sendSmtp(account, password, { ...options, messageId });
      accepted = true;
      receipt = deliveryReceipt.fromSmtp(info, messageId);
      // Persist acceptance before any best-effort Sent filing can await I/O.
      if (input.onAccepted) await input.onAccepted(receipt);
      // Never turn a verified send into a retryable send failure because an
      // optional local indicator, IMAP flag or subsequent refresh failed.
      if (input.disposition?.transport === "imap" && completeSubmission(options, receipt)) {
        try {
          assertAccountCurrent(dispositionOwner);
          if (db.confirmDisposition(account.id, input.disposition) && password) {
            const check = () => {
              assertAccountCurrent(dispositionOwner);
              if (secrets.revision(account.id) !== submissionRevision) throw removedAccountError();
            };
            check();
            await withMailClient(dispositionOwner, password, client =>
              flushImapDispositions(dispositionOwner, client, [input.disposition], { check }));
          }
        } catch {
          try { db.imapDispositions.settle(input.disposition, "pending"); } catch { /* the send receipt stands */ }
        }
      }
      try {
        return await fileSentMessage(account, password, options, info, messageId, input);
      } catch {
        return { emailId: null, messageId: (info && info.messageId) || messageId };
      }
    });
    return { kind: "accepted", messageId: sentResult.messageId, emailId: sentResult.emailId, receipt };
  } catch (error) {
    if (authorizationError) return { kind: "not_submitted" };
    const refusal = accepted ? "" : provedRefusal(error);
    if (refusal) return { kind: "rejected", refusal };
    return { kind: "unknown", detail: remote.explain(error, ""), receipt };
  }
}

function completeSubmission(options, receipt) {
  const intended = deliveryReceipt.addresses([].concat(options.to || [], options.cc || [], options.bcc || []));
  const accepted = new Set(receipt.accepted.map(address => address.toLowerCase()));
  return intended.length > 0 && !receipt.rejected.length && intended.every(address => accepted.has(address.toLowerCase()));
}

async function flushImapDispositions(account, client, proofs, {
  check = () => assertAccountCurrent(account), shouldYield = () => false,
} = {}) {
  for (const proof of proofs) {
    if (shouldYield()) return;
    try {
      const beforeSubmit = () => {
        check();
        const row = db.imapDispositions.target(proof);
        if (!row) throw removedAccountError();
        actions.assertIdentityReady(row.id);
      };
      beforeSubmit();
      const state = await remote.setDisposition(client, proof, { beforeSubmit });
      beforeSubmit();
      db.imapDispositions.settle(proof, state);
    } catch (error) {
      // Permission/unsupported responses stay local. Transient failures are
      // retried in bounded folder-sync passes after five minutes, never SMTP.
      const state = ["NO", "BAD"].includes(error?.responseStatus) ? "unsupported" : "pending";
      try { db.imapDispositions.settle(proof, state); } catch { /* a send receipt still stands */ }
      return;
    }
  }
}

async function cleanupSubmittedDraft(account, proof) {
  if (!proof) return false; // Legacy snapshots have no evidence of a revision.
  return exclusive(account.id, async () => {
    const matches = row => row?.account_id === account.id && db.draftRevision(row) === proof.revision;
    let current = db.messageById(proof.id);
    if (!current) return true;
    if (!matches(current)) return false;
    if (current.uid > 0) {
      const password = await secretFor(account);
      actions.assertIdentityReady(proof.id);
      current = db.messageById(proof.id);
      if (!matches(current)) return false;
      await withMailClient(account, password, async client => {
        // Connecting can await I/O while another window saves locally.
        if (!matches(db.messageById(proof.id))) return;
        await remote.removeUid(client, current.folder_path, current.uid, current.uid_validity);
      });
    }
    // A save can also arrive while the server deletion is in flight.
    if (!matches(db.messageById(proof.id))) return false;
    db.deleteMessage(proof.id);
    return true;
  });
}

function noteReplyLearning(signal, partial) {
  if (!signal || partial) return;
  try { require("../agent-learning").observe(signal); } catch { /* the send stands */ }
}

async function deliver(params, lifecycle) {
  params = params && typeof params === "object" ? { ...params } : {};
  const agentLearning = require("../agent-learning").sanitize(params.agentLearning);
  delete params.agentLearning;
  delete params.agentTodo;
  delete params.outbox;
  let account = db.accountById(params && params.accountId);
  if (!account) return fail("not-found", "Choose an account before sending.");
  const disposition = lifecycle?.disposition || db.captureDisposition(account.id, params) || savedDisposition(account.id, params);
  const draftId = params && (params.draftId || params.emailId);
  const proof = draftId && /^[a-f0-9]{64}$/.test(params.draftRevision || "")
    ? { id: draftId, revision: params.draftRevision } : null;
  try {
    // Freeze the name before any provider lookup/queue wait. Only the address
    // gets revalidated against provider permissions immediately before sending.
    const identity = composeIdentity.outgoingIdentity(account, params.fromAddress, params.fromDisplayName);
    params = { ...params, ...identity, fromAddress: await composeIdentity.sendingFrom(account, identity.fromAddress) };
  }
  catch (error) { return fail("invalid_from", error.message); }
  account = db.accountById(account.id);
  if (!account) return fail("not-found", "That mailbox is no longer connected.");
  const resolved = resolveAttachments(params && params.attachments, account);
  if (resolved.error) return fail(resolved.error.code, resolved.error.message);
  const files = resolved.files;
  const options = mimeOptions(account, params || {}, files);
  if (!options.to.length && !options.cc.length && !options.bcc.length) {
    return fail("invalid", "Add a recipient.");
  }
  const candidateId = `delivery-${crypto.randomBytes(8).toString("hex")}`;
  let recoveryId = null;
  let receipt;
  try {
    const submitted = await submitSmtp({
      account,
      disposition,
      options,
      messageId: lifecycle?.messageId || rfcMessageId(account.email),
      onAccepted(next) {
        receipt = next;
        const confirmed = completeSubmission(options, next);
        const gmailDisposition = disposition?.transport === "imap" ? null : disposition;
        if (lifecycle?.onAccepted) lifecycle.onAccepted(next, confirmed ? gmailDisposition : null);
        else if (confirmed && gmailDisposition) db.confirmDisposition(account.id, gmailDisposition);
        if (lifecycle) return;
        if (!next.rejected.length) return;
        db.insertScheduled({ id: candidateId, accountId: account.id, status: "partial", sendAt: Date.now(), createdAt: Date.now(),
          messageId: next.messageId, receiptJson: JSON.stringify(next), error: deliveryReceipt.summary(next),
          payloadJson: JSON.stringify({ to: params.to, cc: params.cc, bcc: params.bcc, subject: options.subject, body: options.html,
            disposition, sourceMessageId: params.sourceMessageId, kind: params.kind,
            fromAddress: params.fromAddress, fromDisplayName: params.fromDisplayName, attachments: resolved.meta, inReplyTo: params.inReplyTo, threadId: params.threadId, references: params.references }) });
        recoveryId = candidateId;
        scheduledDelivering.add(candidateId);
      },
      threadId: (params && params.threadId) || null,
      inReplyTo: (params && params.inReplyTo) || null,
      files,
      meta: resolved.meta,
    });
    receipt = submitted.receipt || receipt;
    const partial = !!receipt?.rejected?.length;
    if (submitted.kind !== "accepted" && !partial) {
      const message = submitted.kind === "rejected" && submitted.refusal
        ? submitted.refusal
        : (submitted.detail || "The mail server did not confirm this message.");
      const result = fail("send", message);
      result.error.delivery = submitted.kind === "rejected" ? "not_sent" : "unknown";
      return result;
    }
    let warning = partial ? deliveryReceipt.summary(receipt) : "";
    if (partial && !lifecycle && !recoveryId) {
      // Check a possibly committed outcome; never repeat submission to repair it.
      try { if (db.scheduledById(candidateId)?.status === "partial") recoveryId = candidateId; } catch { /* storage may be unavailable */ }
      if (recoveryId) scheduledDelivering.add(recoveryId);
      if (!recoveryId) warning += " The recovery record could not be saved. Keep or copy this message and the rejected addresses before closing; do not resend to accepted recipients.";
    }
    try {
      if (draftId && (!partial || lifecycle || recoveryId)) {
        if (!(await cleanupSubmittedDraft(account, proof))) {
          warning += " The source draft was kept because its submitted revision could not be verified or has changed.";
        }
      }
    } catch (error) {
      warning += " SMTP accepted the submission, but local cleanup could not finish. Check Sent before any retry.";
    }
    try { emitAccounts(); } catch { warning += " Saved mail could not be refreshed. Keep this receipt and check storage before closing."; }
    noteReplyLearning(agentLearning, partial);
    return ok({ emailId: submitted.emailId, messageId: receipt?.messageId || submitted.messageId, platform: "imap",
      ...(warning ? { warning } : {}), ...(partial ? { partial: true, receipt, recoveryId, recoverySaved: !!recoveryId || !!lifecycle } : {}) });
  } finally {
    if (recoveryId) scheduledDelivering.delete(recoveryId);
    if (receipt?.rejected?.length && !lifecycle) {
      try { emitAccounts({ scheduledUpdated: true }); } catch { /* return the known partial outcome even if storage is unavailable */ }
    }
  }
}

async function pumpScheduled() {
  return updateGate.run(() => pumpScheduledAdmitted());
}

async function pumpScheduledAdmitted() {
  if (!ready || pumping) return [];
  pumping = true;
  const notices = [];
  try {
    const due = db.dueScheduled(Date.now());
    for (const candidate of due) {
      // Another queued item may have been canceled/edited while delivery awaited I/O.
      const current = db.scheduledById(candidate.id);
      if (!current || current.status !== "pending") continue;
      // The claim is durable before validation/submission, not just an in-memory
      // spinner. A crash from here onward requires review, never automatic replay.
      const account = db.accountById(current.account_id);
      const row = db.claimScheduled(current.id, rfcMessageId(account?.email || "morrow.local"));
      if (!row) continue;
      scheduledDelivering.add(row.id);
      clearOutboxWake(row.id);
      let payload = {};
      try { payload = JSON.parse(row.payload_json) || {}; } catch { payload = {}; }
      const presented = textEncoding.presentMessage({
        subject: payload.subject || "",
        htmlBody: typeof payload.body === "string" ? payload.body : "",
      });
      const outbox = payload.outbox === true;
      const agentTodo = agentTodoOf(payload);
      const seed = outbox ? outboxNoticeSeed(row, payload, presented) : null;
      delete payload.outbox;
      delete payload.agentTodo;
      let result;
      try {
        result = await deliver({
          ...payload,
          fromDisplayName: typeof payload.fromDisplayName === "string" ? payload.fromDisplayName : "",
          accountId: row.account_id,
          subject: presented.subject,
          body: presented.htmlBody || "",
        }, { messageId: row.message_id, disposition: payload.disposition, onAccepted(receipt, disposition) {
          if (!db.acceptScheduled(row.id, receipt.messageId, receipt, disposition)) throw new Error("The delivery receipt could not be saved. Check Sent before retrying.");
        } });
      } catch (error) {
        result = fail("send", error instanceof Error ? error.message : String(error));
        result.error.delivery = "unknown";
      }
      let extra = null;
      try {
        const status = db.scheduledById(row.id)?.status;
        if (status === "sent") {
          if (result && result.success) {
            if (result.data?.warning) db.noteScheduledWarning(row.id, result.data.warning);
            else db.deleteScheduled(row.id);
            if (!(result.data && result.data.partial) && agentTodo) {
              try {
                require("../agent").setTodo({
                  messageId: agentTodo.messageId,
                  accountId: agentTodo.accountId,
                  status: "done",
                });
              } catch { /* the send stands; the todo stays open if the list cannot be saved */ }
            }
          }
        } else if (status === "partial" && result?.data?.warning) {
          db.noteScheduledWarning(row.id, result.data.warning);
        } else if (status !== "partial") {
          db.failScheduled(row.id, result?.error?.message || result?.data?.warning, result?.error?.delivery === "unknown", result?.data?.receipt);
        }
        if (outbox && status === "partial") {
          extra = { outboxReceipt: { message: result?.data?.warning || "Partly sent. Review rejected recipients in Scheduled delivery review; accepted recipients will not be resent automatically.", seed } };
        } else if (outbox && db.scheduledById(row.id)?.status === "unknown") {
          extra = { outboxReceipt: { uncertain: true, message: "Delivery is uncertain. Check Sent, then review this message in Scheduled delivery review before recovering it. The durable record has been kept." } };
        } else if (outbox) {
          const failed = db.scheduledById(row.id);
          if (failed?.status === "failed") {
            let recovered;
            try { recovered = recoverScheduledDraft(failed); } catch { /* The atomic conversion retains the failed row. */ }
            const draft = recovered?.data;
            const message = draft
              ? "Message was not sent. A recovery copy is saved in Drafts."
              : "Message was not sent. The failed message is saved in Scheduled mail for recovery.";
            const detail = result?.error?.message || result?.data?.warning;
            extra = { outboxRestore: { draft, message: detail ? message + " " + detail : message } };
          }
        }
        if (extra) notices.push(extra);
      } finally {
        scheduledDelivering.delete(row.id);
        try { emitAccounts({ scheduledUpdated: true, ...(extra || {}) }); } catch { /* the delivery outcome is already stored */ }
      }
    }
  } finally {
    pumping = false;
  }
  return notices;
}

const GOOGLE_OAUTH_IMPORT_MESSAGES = new Set([
  "That file is not valid JSON.",
  "That file is too large to be a Google Desktop OAuth client JSON.",
  "That file is not a Google Desktop OAuth client JSON.",
  "Use a Google Desktop OAuth client JSON (installed), not a web client.",
  "Google Desktop OAuth JSON is missing client_id or client_secret.",
  "Google Desktop OAuth JSON could not be read.",
]);

async function importGoogleOauthClient(event) {
  let release;
  try { release = oauthConfig.acquireGoogleClient(); }
  catch (error) { return fail(error.code, error.message); }
  try { return await importGoogleOauthClientAdmitted(event); }
  finally { release(); }
}

async function importGoogleOauthClientAdmitted(event) {
  let picked;
  try {
    const { dialog, BrowserWindow } = require("electron");
    const owner = event && event.sender;
    const win = (owner && BrowserWindow.fromWebContents?.(owner))
      || BrowserWindow.getFocusedWindow()
      || BrowserWindow.getAllWindows()[0];
    picked = await dialog.showOpenDialog(win || undefined, {
      title: "Import Google Desktop OAuth client",
      filters: [
        { name: "JSON", extensions: ["json"] },
        { name: "All files", extensions: ["*"] },
      ],
      properties: ["openFile"],
    });
  } catch {
    return fail("invalid_google_oauth", "Could not open the file picker.");
  }
  if (!picked || picked.canceled || !picked.filePaths || !picked.filePaths[0]) {
    return ok({ ...oauthConfig.googleOauthStatus(), cancelled: true });
  }
  try {
    const stat = fs.statSync(picked.filePaths[0]);
    if (!stat.isFile() || stat.size > 65536) {
      return fail("invalid_google_oauth", "Choose a Google Desktop OAuth client JSON file.");
    }
    oauthConfig.importGoogleDesktopJson(fs.readFileSync(picked.filePaths[0], "utf8"));
  } catch (error) {
    const message = error && GOOGLE_OAUTH_IMPORT_MESSAGES.has(error.message)
      ? error.message
      : "Could not save the imported Google OAuth client.";
    return fail("invalid_google_oauth", message);
  }
  return ok(oauthConfig.googleOauthStatus());
}

const templateWriteChannels = new Set(["mail:saveTemplate", "mail:deleteTemplate"]);

const templateBodyTags = new Set("p div span br hr b strong i em u s small sub sup blockquote pre code ul ol li table tbody thead tfoot tr td th col colgroup caption center font h1 h2 h3 h4 h5 h6 a".split(" "));
const templateBodyAttributes = new Set("width height align valign border cellpadding cellspacing bgcolor nowrap color face size colspan rowspan span type class id style href target rel title".split(" "));

function hasCleanTemplateMarkup(html) {
  const { Parser } = require("htmlparser2");
  let clean = true;
  // Compose performs canonical formatting. Reject active markup at the storage boundary, too.
  const parser = new Parser({
    onopentag(tag, attributes) {
      if (!templateBodyTags.has(tag)) clean = false;
      for (const [name, value] of Object.entries(attributes)) {
        if (!templateBodyAttributes.has(name)
            || (name === "href" && (tag !== "a" || !/^(https?:\/\/|mailto:)[^\s"'<>]+$/i.test(value)))
            || (name === "style" && /\\|\/\*|url\s*\(|image-set\s*\(|@/i.test(value))) clean = false;
      }
    },
  });
  parser.end(html);
  return clean;
}

function listMailTemplates(params) {
  const storageReady = ready && db.isReady();
  const accountId = params?.accountId;
  const rows = storageReady && typeof accountId === "string" && accountId.length <= 256 && db.accountById(accountId)
    ? db.mailTemplates(accountId) : null;
  const jsReply = () => {
    if (!storageReady) return fail("mail_not_ready", "Local mail is still opening. Try again when the mailbox is ready.");
    if (!rows) return fail("template_mailbox", "Choose a connected mailbox for templates.");
    return ok(rows);
  };
  const executable = process.env.MORROW_TEMPLATE_LIST_RUST;
  if (!executable) return jsReply();
  return require("./templates-rust").listWithRust(executable, { ready: storageReady, rows }, jsReply);
}

function mailTemplateAnswer(channel, params) {
  if (!ready || !db.isReady()) return fail("mail_not_ready", "Local mail is still opening. Try again when the mailbox is ready.");
  const { accountId, id = "", name, subject, htmlBody } = params || {};
  if (typeof accountId !== "string" || accountId.length > 256 || !db.accountById(accountId)) {
    return fail("template_mailbox", "Choose a connected mailbox for templates.");
  }
  if (typeof id !== "string" || (id && !/^[0-9a-f-]{36}$/.test(id))) {
    return fail("template_id", "Invalid template ID.");
  }
  try {
    if (channel === "mail:deleteTemplate") {
      if (!id) return fail("template_id", "Choose a template to delete.");
      db.deleteMailTemplate(accountId, id);
      return ok(true);
    }
    if (typeof name !== "string" || !name.trim() || name.length > 120 || /[\r\n\0]/.test(name)
        || typeof subject !== "string" || subject.length > 998 || /[\r\n\0]/.test(subject)
        || typeof htmlBody !== "string" || htmlBody.length > 100000) {
      return fail("template_fields", "Enter a template name and keep the formatted message under 100,000 characters.");
    }
    if (!hasCleanTemplateMarkup(htmlBody)) return fail("template_markup", "Remove unsupported formatting and try saving again.");
    return ok(db.saveMailTemplate(accountId, { id, name: name.trim(), subject, htmlBody }));
  } catch (error) {
    return fail("template_write", error.message);
  }
}

function answer(channel, args, event) {
  const params = args && args.length ? args[0] : undefined;
  if (channel === "mail:listTemplates") return listMailTemplates(params);
  if (templateWriteChannels.has(channel)) return mailTemplateAnswer(channel, params);
  if (params && (Object.hasOwn(params, "strictLocal") || Object.hasOwn(params, "inboxAttachmentReview"))) {
    if (!ready || !db.isReady()) return fail("mail_not_ready", "Local mail is still opening. Try again when the mailbox is ready.");
    return draftInboxAttachmentAnswer(channel, params, event?.sender);
  }
  if (!ready) return undefined;
  // This reviewed two-account channel validates its own captured source and
  // destination owners, rather than the single-account legacy action guard.
  if (channel === "mail:crossMailboxCopy") return crossMailboxCopyAnswer(params || {});
  if (channel === "mail:crossMailboxMove") return crossMailboxMoveAnswer(params || {}, event);
  if (channel === "mail:attachmentSaveList") return attachmentSaveListAnswer(params, event);
  if (channel === "mail:revealSavedAttachment") return revealSavedAttachment(params, event);
  let assertContextCurrent;
  try { assertContextCurrent = contextMessageAdmission(channel, params); }
  catch (error) { return fail(error.code || "invalid_context", error.message); }
  if (["mail:emlPick", "mail:mboxPick", "mail:mboxJobs", "mail:mboxStatus", "mail:mboxStart", "mail:mboxCancel", "mail:mboxDiscard"].includes(channel)) return mboxAnswer(channel, params || {}, event);
  if (channel === "mail:transferToLocal") return transferToLocal(params || {}, assertContextCurrent || undefined);
  if (channel === "mail:folderManagement") return folderManagementAnswer(params || {});
  if (channel === "mail:exportLocalMbox") return updateGate.run(() => mboxExportAnswer(params, event));
  if (channel === "mail:unsubscribe") return updateGate.run(() => unsubscribeAnswer(params || {}, event));
  if (channel === "mail:reviewForwardOriginals" || channel === "mail:stageForwardOriginals") {
    return updateGate.run(() => localAnswer(channel, params, event));
  }
  const localTarget = channel.startsWith("mail:") && (params?.accountId === localFolders.ACCOUNT_ID || localFolders.isMessage(params?.emailId || params?.messageId)
    || (Array.isArray(params?.items) && params.items.some(item => localFolders.isMessage(item.emailId || item.id))));
  if (["mail:localFolders", "mail:manageLocalFolder", "mail:moveLocalMessage", "mail:exportLocalMessage"].includes(channel) || localTarget) return localAnswer(channel, params || {}, event);
  if (["mail:createProviderFolder", "mail:renameProviderFolder", "mail:moveProviderFolder", "mail:moveFolder", "mail:createFolder"].includes(channel)) {
    try { managedFolders().assertStorage(); }
    catch { return fail("folder_recovery", "Folder recovery storage could not be verified. Folder writes are disabled; browsing remains available. Keep its files for recovery."); }
  }
  if (sidecar.handles(channel)) return sidecar.answer(channel, args, { assertContextCurrent });
  if (channel === "mail:cancelAttachmentRequest") return ok(attachmentRequests.cancel(params?.requestId, event?.sender));
  if (channel === "mail:listImapSmtpPresets") {
    const reply = ok(presets.CARDS);
    return event ? require("./imap-smtp-presets-rust").listWithRust(reply) : reply;
  }
  if (channel === "mail:discoverMail") return discoverMail(params || {});
  if (channel === "mail:connectImapSmtp") return connectAccount(params || {});
  if (channel === "mail:uploadAttachment" || channel === "mail:uploadInlineImage" || channel === "mail:uploadAgentFile") {
    return saveUpload(params || {});
  }
  if (channel === "mail:removeAccount") return removeAccount(params || {});
  if (channel === "mail:clearAuthFailures") {
    if (ready) {
      db.clearAuthError(params && params.accountId);
      if (params && params.accountId) syncRetryScheduler.clear(String(params.accountId));
      else syncRetryScheduler.stop();
    }
    return ok(true);
  }
  if (channel === "mail:cancelOAuth") return cancelOAuth();
  if (channel === "mail:migrateGmail") {
    const account = db.accountById(params?.accountId);
    if (!account || account.profile !== "gmail" || account.auth_kind !== "oauth2") return fail("invalid", "Choose a connected Google OAuth mailbox.");
    if (params?.confirmed !== true) return fail("confirmation_required", "Review Gmail API migration and reauthorization before continuing.");
    if (db.gmailMigrationBlockers(account.id)) return fail("conflict", "Finish or resolve pending mail actions before migrating Gmail.");
    return connectOAuthAccount("google", account.id, { migrateGmail: true });
  }
  if (channel === "mail:setOnline") {
    const online = !params || params.online !== false;
    if (online) idleOnline();
    else idleOffline();
    return ok({ online });
  }
  if (channel === "mail:googleOauthStatus") return ok(oauthConfig.googleOauthStatus());
  if (channel === "mail:clearGoogleOauth") {
    let release;
    try { release = oauthConfig.acquireGoogleClient(); }
    catch (error) { return fail(error.code, error.message); }
    try {
      oauthConfig.clearImportedGoogleDesktopJson();
      return ok(oauthConfig.googleOauthStatus());
    } catch { return fail("invalid_google_oauth", "Could not remove the imported Google OAuth client."); }
    finally { release(); }
  }
  if (channel === "mail:importGoogleOauth") return importGoogleOauthClient(event);
  if (channel === "mail:addAccount") {
    return (async () => {
      try {
        const provider = (params && (params.provider || params.platform || params.type)) || "google";
        const result = await connectOAuthAccount(provider, params && params.expectedAccountId);
        return result;
      } catch (error) {
        return fail("oauth", error instanceof Error ? error.message : String(error));
      }
    })();
  }

  switch (channel) {
    case "mail:getComposeContext":
      return (async () => {
        const account = db.accountById(params && params.accountId);
        if (!account) return fail("not-found", "Choose a connected mailbox.");
        try {
          let message = null;
          if (params.sourceMessageId) {
            let row = db.messageById(params.sourceMessageId);
            if (!row || row.account_id !== account.id) return fail("invalid", "The source message does not belong to this mailbox.");
            const replying = ["reply", "all"].includes(params.kind);
            if (replying) row = localSentReplyHeaders(row, account);
            const fresh = await ensureBody(row, { replyHeaders: replying });
            if (replying && !Array.isArray(JSON.parse(fresh.recipient_headers_json || "{}").replyTo)) {
              return fail("read", "Reply headers could not be downloaded. Reopen the message to retry before replying.");
            }
            message = detailOf(fresh);
          }
          return ok({ ...await composeIdentity.context(account, message, params.kind || "new", params.fromAddress, params.refresh === true),
            ...(message ? { replyTo: message.replyTo } : {}) });
        } catch (error) { return fail("compose_identity", error.message); }
      })();
    case "mail:refreshAccounts":
      setTimeout(() => { syncAll().catch(() => {}); }, 0);
      return ok({ refreshed: true, refreshedAt: Date.now() });
    case "mail:setAccountLabel": {
      const id = params && params.accountId ? String(params.accountId) : "";
      const account = id && db.accountById(id);
      if (!account) return fail("account", "Choose an account.");
      const trimmed = String(params.label == null ? "" : params.label).trim();
      if (trimmed.length > 200) return fail("label", "Use 200 characters or fewer.");
      db.saveAccountLabel(id, trimmed || null);
      emitAccounts();
      return ok(accountViews().find((item) => item.id === id) || null);
    }
    case "mail:listAccounts":
    case "mail:refreshUnreadCounts":
    case "mail:unreadCounts":
      return ok(accountViews());
    case "mail:listFromCacheAggregate":
    case "mail:listFromCache":
    case "mail:listWindowRead":
    case "mail:loadMoreAggregate": {
      if (params?.revealId) {
        const row = db.messageById(params.revealId, { headersOnly: true });
        if (!row || row.account_id !== params.accountId || row.folder_path !== params.folderId
            || !db.folderByPath(params.accountId, params.folderId)) {
          return fail("email-gone", "This message or folder is no longer available in downloaded mail.");
        }
      }
      if (params && !params.cacheOnly && !params.filterAttachments && params.accountId && params.folderId && !virtuals.get(params.folderId)) {
        noteActive(params.accountId, params.folderId);
      }
      const payload = cachedList(params, channel === "mail:listFromCache" && !params?.revealId
        && !!process.env.MORROW_CACHED_MAIL_PAGE_RUST);
      return payload instanceof Promise ? payload.then(ok) : ok(payload);
    }
    case "mail:getSyncStatus":
      return ok(publicSync(params));
    case "mail:sentFollowups":
      try {
        const result = followups.answer(params);
        if (!["open", "openPersonal", "openReceipt"].includes(params?.action)) return ok(result);
        const row = db.messageById(result.emailId);
        return ok({ email: detailOf(row) });
      } catch (error) {
        return fail("sent_followup", error.message);
      }
    case "mail:getBodySyncStatus":
      return ok(bodySyncSnapshot());
    case "mail:getIncompleteBodyTarget": {
      const accountId = params?.accountId;
      if (typeof accountId !== "string" || !accountId || accountId.length > 512 || !db.accountById(accountId)) return ok(null);
      return ok(bodyProgress.incompleteTarget(accountId, accountEpochs.get(accountId) || 0));
    }
    case "mail:listFromNetwork":
      return (async () => {
        const query = params || {};
        if (virtuals.get(query.folderId)) {
          return ok(cachedList(query));
        }
        const account = query.accountId ? db.accountById(query.accountId) : null;
        if (account && query.folderId) noteActive(account.id, query.folderId);
        // A manual Sync starts a fresh sequence. The in-flight read is the attempt.
        if (account) syncRetryScheduler.clear(account.id);
        try {
          if (account && query.folderId) {
            await syncFolderPath(account, query.folderId);
          } else if (account) {
            await syncAccount(account, { onlyInbox: true });
          }
        } catch (error) {
          if (!(error && error.syncReported) && account) {
            reportSyncFailure(account, error, { folderId: query.folderId, emitAuth: true });
          }
          if (!http.isRateLimit(error) && db.countMessages(queryFrom(query)) === 0) return fail("sync", remote.explain(error));
        }
        emitAccounts();
        return ok(cachedList(query));
      })();
    case "mail:kickoffAggregateSync":
      setTimeout(() => { syncAll({ folderKey: params && params.folderKey }).catch(() => {}); }, 0);
      return ok({ started: true });
    case "mail:folderStats":
      return ok({
        flagged: db.countMessages({ ...queryFrom(params), filterFlagged: true }),
        unread: db.countMessages({ ...queryFrom(params), filterUnread: true }),
      });
    case "mail:countInboxUnread":
      return ok({ count: params && params.accountId ? db.inboxUnread(params.accountId) : accountViews().reduce((sum, item) => sum + item.unreadCount, 0) });
    case "mail:countDrafts":
      return ok({ count: db.draftCount(params && params.accountId) });
    case "mail:maskedFolderUnread":
      return ok({ revision: 1, overrides: [] });
    case "mail:getUnifiedCategorySettings":
      return ok({ enabled: true });
    case "mail:getNotificationSettings":
      return ok({ ...notifications.status(), enhanced_notifications_enabled: false });
    case "mail:takeNotificationTarget":
      return ok(notifications.takeTarget());
    case "mail:getNotificationBadgeCount":
      return ok(accountViews().reduce((sum, item) => sum + item.unreadCount, 0));
    case "mail:listFailedDraftIds":
      return ok([]);
    case "mail:listSignatures":
      return ok(signaturePack(params && params.accountId ? String(params.accountId) : ""));
    case "mail:upsertSignature":
      return upsertSignature(params || {});
    case "mail:deleteSignature":
      return deleteSignature(params || {});
    case "mail:ops:queueSummary":
      return ok({ pending: 0, dead: 0, sends: 0 });
    case "mail:ops:getNetworkState":
      return ok({ state: "connected" });
    case "mail:searchLocal":
      if ((params?.accountId && !db.accountById(params.accountId))
          || (params?.folderId && (!params.accountId || !db.folderByPath(params.accountId, params.folderId)))) {
        return fail("search_scope", "The search account or folder is unavailable. Choose an available scope and search again.");
      }
      return ok(searchLocal(params || {}));
    case "mail:search":
      return (async () => {
        try {
          return ok(await searchRemote(params || {}));
        } catch (error) {
          if (http.isRateLimit(error) || (error && error.code === "rate_limit")) {
            return fail("rate_limit", "Paused for rate limit");
          }
          return fail("search", remote.explain(error));
        }
      })();
    case "mail:searchSender":
      return searchSender(params || {});
    case "mail:suggestRecipients":
      return recipientSuggest.list(params && params.query).then(suggestions => ok({ suggestions }));
    case "mail:openEmail":
      return (async () => {
        const stored = db.messageById(params && params.emailId);
        if (!stored) return fail("email-gone", "That message is no longer in the mailbox.");
        if (params?.accountId && params.accountId !== stored.account_id) return fail("email-gone", "That message is no longer in this mailbox.");
        const generation = accountEpochs.get(stored.account_id) || 0;
        const cacheOnly = params?.cacheOnly === true;
        const paintFirst = !cacheOnly && !(params && (params.full === true || params.retry === true))
          && stored.body_complete !== 1
          && usableStoredBody(stored);
        let row;
        try { row = cacheOnly ? stored : assertReadableBody(paintFirst ? stored : await ensureBody(stored, { retry: params?.full === true || params?.retry === true, reload: params?.retry === true })); }
        catch (error) { return fail(error.code || "read", error.message); }
        if (!row) return fail("email-gone", "That message is no longer in the mailbox.");
        if (generation !== (accountEpochs.get(stored.account_id) || 0)) return fail("message_changed", "The mailbox connection changed. Reopen the message.");
        row = db.messageById(row.id);
        if (!row || row.account_id !== stored.account_id) return fail("email-gone", "That message is no longer in the mailbox.");
        if (paintFirst) queueOpenFill(stored);
        const members = params?.includeThread === false ? []
          : listRows(conversationRows(db.messagesByThread(row.account_id, row.thread_id, { headersOnly: true }), row.id));
        const email = detailOf(row);
        if (params?.includeReplyParent === true && row.in_reply_to) email.replyParent = cachedReplyParent(row);
        if (cacheOnly && !email.bodyComplete && !email.bodyWarning) {
          email.bodyWarning = "Only downloaded content is shown. Use Retry download for the complete message.";
        }
        return ok({
          email,
          isThread: members.length > 1,
          threadMessages: members,
        });
      })();
    case "mail:prepareSummary":
      return messageSummaries.prepare(params, event?.sender);
    case "mail:summarizeEmail":
      return messageSummaries.summarize(params, event?.sender);
    case "mail:cancelSummary":
      return messageSummaries.cancel(params, event?.sender);
    case "mail:readCachedBody": {
      const row = db.messageById(params?.emailId);
      if (!row || row.account_id !== params?.accountId || !db.accountById(row.account_id)) return fail("email-gone", "That message is no longer in this mailbox.");
      if (!Number.isSafeInteger(params?.bodyEpoch) || params.bodyEpoch !== (accountEpochs.get(row.account_id) || 0)) return fail("message_changed", "The mailbox connection changed. Reopen the message.");
      return ok({ email: cachedBody(row) });
    }
    case "mail:prepareForward":
      return updateGate.run(() => prepareForward(params || {}, event?.sender));
    case "mail:dsnRedraft":
      return dsnRedraftAnswer(params, event);
    case "mail:readDraftWording": {
      const row = db.messageById(params?.emailId);
      if (!row?.is_draft || row.account_id !== params?.accountId || !db.accountById(row.account_id)
          || !isSystemDraftFolder(row.account_id, row.folder_path) || db.messageHeld(row.id)) {
        return fail("draft_unavailable", "That draft is no longer available in this mailbox.");
      }
      const bodyEpoch = accountEpochs.get(row.account_id) || 0;
      if (params.bodyEpoch !== bodyEpoch) return fail("message_changed", "The mailbox connection changed. Reopen the draft.");
      if (row.body_complete !== 1 || row.body_warning) return fail("draft_unavailable", "The complete wording is not available on this computer. Open the draft to finish downloading it.");
      const revision = db.draftRevision(row);
      if (params.purpose === "compare" && (!/^[a-f0-9]{64}$/.test(params.revision || "") || params.revision === revision)) {
        return fail("draft_unavailable", "A newer saved draft is no longer available for comparison.");
      }
      if (params.purpose === "reuse") {
        // Synced drafts use the RFC root as their thread key. The draft’s own
        // Message-ID is the root of a new message; a reply uses an earlier ID.
        const ownRoot = row.rfc_message_id?.replace(/[<>\s]/g, "").slice(0, 180);
        const ordinaryThread = !row.thread_id || row.thread_id === row.id || (ownRoot && row.thread_id === "thr:" + ownRoot);
        if (!ordinaryThread || row.in_reply_to || row.dsn_redraft_json || row.disposition_json) {
          return fail("draft_unavailable", "Only ordinary new-message drafts can be reused. Copy the wording manually.");
        }
      }
      if (params.purpose !== "compare" && params.purpose !== "reuse") return fail("invalid", "Choose how to read the draft.");
      const stored = [row.subject, row.text_body, row.html_body, row.to_json, row.cc_json, row.bcc_json];
      if (stored.reduce((length, field) => length + (field?.length || 0), 0) > 500_000) {
        return fail("draft_unavailable", "This draft is too large for this action. Copy the wording manually.");
      }
      const draft = detailOf(row);
      const wording = { id: row.id, accountId: row.account_id, bodyEpoch, revision,
        subject: draft.subject || "", textBody: draft.textBody || "", htmlBody: draft.htmlBody || "" };
      if (params.purpose === "compare") {
        return ok({ ...wording, to: addrList(draft.to).join(", "), cc: addrList(draft.cc).join(", "),
          bcc: addrList(draft.bcc).join(", ") });
      }
      return ok({ ...wording, hasEmbeddedContent: db.jsonList(row.attachments_json).some(file => file?.contentId || file?.inline === true) });
    }
    case "mail:prepareDraft":
      return updateGate.run(() => prepareDraft(params || {}, event?.sender));
    case "mail:readEmail":
      return (async () => {
        let row;
        try { row = assertReadableBody(await ensureBody(db.messageById(params && params.emailId), { retry: params?.retry === true, reload: params?.retry === true })); }
        catch (error) { return fail(error.code || "read", error.message); }
        if (!row) return fail("email-gone", "That message is no longer in the mailbox.");
        return ok(detailOf(row));
      })();
    case "mail:getLocalThreadMembers":
    case "mail:listThreadMessages": {
      const threadId = params && params.threadId;
      const accountId = params && params.accountId;
      if (!threadId) return ok([]);
      const headersOnly = params && params.headersOnly === true;
      const reply = items => ok(listRows(conversationRows(items, params?.emailId), !headersOnly));
      const rows = accountId
        ? db.messagesByThread(accountId, threadId, { headersOnly, finishRustThread: reply })
        : db.selectMessages({ tokens: [], limit: 50 }, { headersOnly }).filter((row) => row.thread_id === threadId);
      return Array.isArray(rows) ? reply(rows) : rows;
    }
    case "mail:markRead":
    case "mail:markReadBatch":
    case "mail:toggleStar":
    case "mail:toggleStarBatch":
    case "mail:archive":
    case "mail:threadArchive":
    case "mail:delete":
    case "mail:threadTrash":
    case "mail:markSpam":
    case "mail:markNotSpam":
    case "mail:archiveBatch":
    case "mail:deleteBatch":
    case "mail:moveToFolder":
    case "mail:threadMove":
    case "mail:moveToFolderBatch":
    case "mail:undoRemoval":
      return actions.handle(channel, params);
    case "mail:snoozeThread": {
      const when = Date.parse(params && params.snoozedUntil);
      if (!Number.isFinite(when) || when <= Date.now() + 1000) {
        return { success: false, error: { code: "snoozed_until_in_past", message: "Pick a time in the future." } };
      }
      if (when - Date.now() > SNOOZE_MAX_MS) {
        return { success: false, error: { code: "snoozed_until_too_far", message: "Snooze stays within a year." } };
      }
      if (!params.accountId || !params.threadId) return { success: false, error: { code: "invalid", message: "Missing thread." } };
      db.setSnooze(params.accountId, params.threadId, new Date(when).toISOString());
      emitAccounts();
      return { success: true, data: { snoozedUntil: new Date(when).toISOString() } };
    }
    case "mail:unsnoozeThread":
      if (params && params.accountId && params.threadId) db.clearSnooze(params.accountId, params.threadId);
      emitAccounts();
      return { success: true, data: true };
    case "mail:listSnoozed": {
      const records = db.snoozeRows(params && params.accountId, "active").map((row) => ({
        threadId: row.thread_id,
        accountId: row.account_id,
        state: "snoozed",
        snoozedUntil: row.until_iso,
      }));
      return ok({ records });
    }
    case "mail:listSnoozedEmails": {
      const accountId = params && params.accountId;
      const active = db.snoozeRows(accountId, "active");
      const untilByThread = {};
      for (const row of active) untilByThread[row.thread_id] = row.until_iso;
      const emails = listRows(db.selectMessages({ accountId, onlySnoozed: true, limit: 200 }));
      return ok({ emails, snoozedUntilByThread: untilByThread, threads: threadMeta(emails), total: emails.length });
    }
    case "mail:listResurfaced":
      return ok(db.snoozeRows(params && params.accountId, "due").map((row) => ({
        threadId: row.thread_id,
        accountId: row.account_id,
        snoozedUntil: row.until_iso,
        resurfacedAt: row.until_iso,
        acknowledged: false,
      })));
    case "mail:moveFolder":
      return (async () => {
        const account = db.accountById(params && params.accountId);
        if (!account) return fail("not-found", "That account is not connected.");
        const delimiter = account.delimiter || "/";
        const sourceId = params && params.folderId ? String(params.folderId) : "";
        const destinationId = params && params.destinationId ? String(params.destinationId) : "";
        const records = db.foldersFor(account.id).map((folder) => ({
          path: folder.path,
          name: folder.name,
          wellKnown: folder.well_known,
          providerId: folder.provider_id,
        }));
        const plan = db.planImapPathMove(records, sourceId, destinationId, delimiter);
        if (!plan.ok) return fail(plan.code || "invalid", plan.message);
        let listed = null, checkOwner = null;
        try {
          const access = ownedFolderAccess(), proof = access.owner(account.id);
          await access.withAccount(account.id, async managed => {
            checkOwner = managed.check;
            managed.check();
            await remote.renameBox(managed.transport, plan.source, plan.next); managed.check();
            listed = await remote.listFolderRecords(managed.transport); managed.check();
          }, proof);
          // IMAP logout can also await account replacement after the callback.
          checkOwner();
        } catch (error) {
          return fail("PROVIDER_ERROR", remote.explain(error));
        }
        const serverFolders = listed && Array.isArray(listed.folders) ? listed.folders : [];
        const confirmed = db.confirmedImapRenames(plan, serverFolders);
        // Stable-id Gmail discovery may already have reconciled the rename.
        const reconciled = account.mail_transport === "gmail_api" ? confirmed.filter(move => {
          const providerId = records.find(row => row.path === move.from)?.providerId;
          return providerId && !db.folderByPath(account.id, move.from) && db.folderByPath(account.id, move.to)?.provider_id === providerId;
        }) : [];
        const rewritten = db.rewriteFolderPaths(account.id, confirmed.filter(move => !reconciled.includes(move)));
        const rewrite = { moved: [...reconciled.map(({ from, to }) => ({ from, to })), ...rewritten.moved], skipped: rewritten.skipped };
        const sourceMoved = rewrite.moved.some((row) => row.from === plan.source);
        if (!sourceMoved || rewrite.skipped.length) {
          const message = rewrite.skipped.length
            ? "The server renamed the folder, but the local cache already had the new path, so cached mail was left in place."
            : "The server did not show the folder at its new path, so cached mail was left in place.";
          return fail("partial", message);
        }
        if (serverFolders.length) db.replaceFolders(account.id, serverFolders, (listed && listed.delimiter) || delimiter);
        const movedFrom = new Set(rewrite.moved.map((row) => row.from));
        const missed = plan.renames.filter((step) => !movedFrom.has(step.from));
        const accounts = accountViews();
        broadcast("mail:accountsUpdated", { source: "server", accounts });
        broadcast("mail:emailsUpdated", { accountId: account.id, folderId: plan.next, folderIds: null });
        return ok({
          id: plan.next,
          from: plan.source,
          renames: rewrite.moved,
          warning: missed.length ? `These folders stayed at their old paths: ${missed.map((step) => step.from).join(", ")}` : "",
        });
      })();
    case "mail:createFolder":
      return (async () => {
        const account = db.accountById(params && params.accountId);
        const name = params && typeof params.folderName === "string" ? params.folderName.trim() : "";
        if (!account) return fail("not-found", "That account is not connected.");
        if (!name) return fail("INVALID_NAME", "Enter a folder name.");
        if (name.includes("/")) return fail("INVALID_NAME", "Folder names cannot include a slash.");
        const parent = params.parentFolderId;
        const delimiter = account.delimiter || "/";
        const folderPath = parent ? `${parent}${delimiter}${name}` : name;
        if (db.folderByPath(account.id, folderPath)) return fail("DUPLICATE_NAME", "A folder with that name already exists.");
        let checkOwner = null;
        try {
          const access = ownedFolderAccess(), proof = access.owner(account.id);
          await access.withAccount(account.id, async managed => {
            checkOwner = managed.check;
            managed.check();
            await remote.createBox(managed.transport, folderPath); managed.check();
            const listed = await remote.listFolderRecords(managed.transport); managed.check();
            db.replaceFolders(account.id, listed.folders, listed.delimiter); managed.check();
          }, proof);
          checkOwner();
        } catch (error) {
          return fail("PROVIDER_ERROR", remote.explain(error));
        }
        if (!db.folderByPath(account.id, folderPath)) {
          if (account.mail_transport === "gmail_api") return fail("partial", "Gmail accepted the label creation but has not returned its identity. Refresh folders before moving mail; do not repeat creation.");
          db.replaceFolders(account.id, [...db.foldersFor(account.id).map((folder) => ({
            path: folder.path,
            name: folder.name,
            wellKnown: folder.well_known,
          })), { path: folderPath, name, wellKnown: null }], account.delimiter);
        }
        const created = {
          id: folderPath,
          name,
          wellKnownName: null,
          unreadCount: 0,
          totalCount: 0,
          type: "user",
          children: [],
        };
        const accounts = accountViews();
        broadcast("mail:accountsUpdated", {
          accounts,
          createdFolderId: folderPath,
          createdFolderAccountId: account.id,
        });
        return ok(created);
      })();
    case "mail:upsertDraft":
      return (async () => {
        const account = db.accountById(params && params.accountId);
        if (!account) return fail("not-found", "Choose an account before saving a draft.");
        let fromAddress, fromDisplayName;
        try { ({ fromAddress, fromDisplayName } = composeIdentity.outgoingIdentity(account, params.fromAddress, params.fromDisplayName)); }
        catch (error) { return fail("invalid_from", error.message); }
        const drafts = db.folderByWellKnown(account.id, "drafts");
        if (!drafts) return fail("not-found", "This account has no Drafts folder.");
        const emailId = (params && params.emailId) || db.newMessageId();
        const existing = db.messageById(emailId);
        if (existing && (existing.account_id !== account.id || !existing.is_draft)) return fail("invalid", "That draft does not belong to this mailbox.");
        if (existing && params.draftRevision && params.draftRevision !== db.draftRevision(existing)) {
          return fail("draft_conflict", "This draft changed in another window. Your text is still here; keep a copy before reopening the saved draft.");
        }
        // A legacy UID is not a Gmail identity. Preserve the remote draft rather
        // than replacing its RFC id locally and then trying to resolve that new id.
        const detachedGmailDraft = account.mail_transport === "gmail_api" && existing?.uid > 0
          && !db.gmailAlias(account.id, existing.folder_path, existing.uid, existing.uid_validity);
        const resolved = resolveAttachments(params && params.attachments, account);
        if (resolved.error) return fail(resolved.error.code, resolved.error.message);
        const files = resolved.files;
        const presented = textEncoding.presentMessage({
          subject: params.subject || "",
          htmlBody: typeof params.body === "string" ? params.body : "",
        });
        const html = presented.htmlBody || "";
        const when = new Date();
        // A distinct RFC identity prevents an older server copy from adopting a
        // newer local revision, including after an interrupted APPEND.
        const messageId = rfcMessageId(account.email);
        const record = {
          id: emailId,
          accountId: account.id,
          folderPath: drafts.path,
          uid: existing && !detachedGmailDraft ? existing.uid : 0,
          uidValidity: existing && !detachedGmailDraft ? existing.uid_validity : 0,
          threadId: (params && params.threadId) || emailId,
          rfcMessageId: messageId,
          subject: presented.subject,
          snippet: plainFromHtml(html).replace(/\s+/g, " ").trim().slice(0, 180),
          from: fromAddress,
          fromDisplayName,
          to: addrList(params.to),
          cc: addrList(params.cc),
          bcc: addrList(params.bcc),
          date: when.toISOString(),
          listSortTs: when.getTime(),
          unread: false,
          isDraft: true,
          hasAttachments: db.hasOutgoingFileAttachments(resolved.meta),
          attachments: resolved.meta,
          htmlBody: html,
          textBody: presented.textBody || plainFromHtml(html),
          bodyComplete: true,
          recipientHeaders: { replyTo: [] },
          draftPending: true,
          inReplyTo: params.inReplyTo || null,
          disposition: db.captureDisposition(account.id, params) || savedDisposition(account.id, params),
        };
        if (existing) {
          db.updateMessage(emailId, {
            ...(detachedGmailDraft ? { uid: 0, uid_validity: 0, gmail_id: null } : {}),
            folder_path: drafts.path,
            thread_id: record.threadId,
            subject: record.subject,
            snippet: record.snippet,
            from_addr: record.from,
            from_address: record.from,
            from_display_name: record.fromDisplayName,
            rfc_message_id: messageId,
            to_json: JSON.stringify(record.to),
            cc_json: JSON.stringify(record.cc),
            bcc_json: JSON.stringify(record.bcc),
            date_iso: record.date,
            list_sort_ts: record.listSortTs,
            is_draft: 1,
            has_attachments: record.hasAttachments ? 1 : 0,
            attachments_json: JSON.stringify(resolved.meta),
            html_body: html,
            text_body: record.textBody,
            decoding_json: null,
            body_complete: 1,
            recipient_headers_json: JSON.stringify(record.recipientHeaders),
            draft_pending: 1,
            in_reply_to: record.inReplyTo,
            disposition_json: record.disposition ? JSON.stringify(record.disposition) : null,
          });
        } else {
          db.insertMessage(record);
        }
        let remoteSaved = false;
        let warning = detachedGmailDraft ? "The earlier Gmail draft could not be linked safely and was retained on the server. This Save creates a new server copy." : "";
        const revision = db.draftRevision(db.messageById(emailId));
        try {
          await exclusive(account.id, async () => {
            const matches = () => db.draftRevision(db.messageById(emailId)) === revision;
            if (!matches()) { warning = "A newer draft revision was saved. This upload was skipped."; return; }
            const password = await secretFor(account);
            const raw = await remote.buildRaw({
              ...mimeOptions(account, { ...params, fromAddress, fromDisplayName, subject: presented.subject, body: html }, files),
              messageId,
              keepBcc: account.mail_transport === "gmail_api",
            });
            await withMailClient(account, password, async (client) => {
              if (!matches()) { warning = "A newer draft revision was saved. This upload was skipped."; return; }
              actions.assertIdentityReady(emailId);
              const prior = db.messageById(emailId);
              if (client.gmail && prior.uid > 0) await client.gmail.resolve(prior.folder_path, prior.uid, prior.uid_validity, emailId);
              if (prior.uid > 0 && prior.uid_validity > 0) await remote.checkUidValidity(client, prior.folder_path, prior.uid_validity);
              if (!matches()) { warning = "A newer draft revision was saved. This upload was skipped."; return; }
              // Keep the old remote copy until the replacement is confirmed and
              // the matching local revision has been durably updated.
              const appended = await remote.appendRaw(client, drafts.path, raw, ["\\Draft", "\\Seen"]);
              if (!appended) throw new Error("The server did not confirm the draft upload.");
              if (!matches()) { warning = "A newer draft revision was saved and kept. An older server copy may remain."; return; }
              const confirmed = Number(appended.uid) > 0 && Number(appended.uidValidity) > 0;
              db.updateMessage(emailId, {
                uid: confirmed ? Number(appended.uid) : 0,
                uid_validity: confirmed ? Number(appended.uidValidity) : 0,
                ...(client.gmail ? { gmail_id: appended.providerId } : {}),
                draft_pending: 0,
              });
              remoteSaved = true;
              if (prior.uid > 0) {
                if (confirmed && prior.uid_validity === Number(appended.uidValidity) && prior.uid !== Number(appended.uid)) {
                  try { await remote.removeUid(client, prior.folder_path, prior.uid, prior.uid_validity); }
                  catch { warning = "The new draft is saved. An older server copy could not be removed and may remain."; }
                } else warning = "The new draft is saved. An older server copy was retained because its replacement identity could not be verified.";
              }
            });
          });
        } catch (error) {
          warning = error?.code === "uid_validity_changed" || error?.code === "message_moving" ? error.message
            : "Local changes are protected. The server copy could not be updated; Save draft to retry.";
        }
        emitAccounts();
        return ok({ emailId, draftId: emailId, draftRevision: revision, remoteSaved, warning });
      })();
    case "mail:deleteDraft":
      return (async () => {
        const row = db.messageById(params && params.emailId);
        if (row) {
          try {
            actions.assertIdentityReady(row.id);
            const account = db.accountById(row.account_id);
            if (account && row.uid) {
              await exclusive(account.id, async () => {
                const password = await secretFor(account);
                actions.assertIdentityReady(row.id);
                const current = db.messageById(row.id);
                if (account.mail_transport === "gmail_api" && current && db.draftRevision(current) !== db.draftRevision(row)) throw Object.assign(new Error("This draft changed while deletion was waiting. Review the current draft before discarding it."), { code: "draft_changed" });
                if (current) await withMailClient(account, password, (client) => remote.removeUid(client, current.folder_path, current.uid, current.uid_validity));
              });
            }
          } catch (error) {
            if (db.accountById(row.account_id)?.mail_transport === "gmail_api" || error?.code === "uid_validity_changed" || error?.code === "message_moving") return fail(error.code || "draft_cleanup", error.message || "The Gmail draft could not be moved to Trash. The local copy was retained.");
            // Drop the local row even if the server delete fails.
          }
          const current = db.messageById(row.id);
          if (db.accountById(row.account_id)?.mail_transport === "gmail_api" && current && db.draftRevision(current) !== db.draftRevision(row)) return fail("draft_changed", "The server copy was moved to Trash. New local edits were retained; review the current draft.");
          db.deleteMessage(row.id);
          emitAccounts();
        }
        return ok(true);
      })();
    case "mail:getPendingDraft":
      return ok(null);
    case "mail:send":
      return deliver(params || {});
    case "mail:scheduleSend":
      return scheduleSend(params || {});
    case "mail:editScheduled":
      return editScheduled(params || {});
    case "mail:cancelScheduled":
      return cancelScheduled(params || {});
    case "mail:restoreScheduled":
      return restoreScheduled(params || {});
    case "mail:downloadAttachment":
    case "mail:downloadAttachmentsZip":
    case "mail:fetchAttachmentBytes":
    case "mail:previewAttachedMessage":
    case "mail:previewAttachmentData":
    case "mail:openAttachmentExternally":
      return attachmentOperation(channel, params || {}, event?.sender, event?.senderFrame);
    case "mail:listScheduled":
      return listScheduled(params);
    default:
      return undefined;
  }
}

function messagesForAi(limit = 12) {
  if (!ready || !db.hasAccounts()) return [];
  return db.recentForAi(limit);
}

async function syncAccountById(id, options) {
  const account = db.accountById(id);
  if (!account) return null;
  await syncAccount(account, options || { background: true });
  return publicSync();
}

function noteBotSent(receipt) {
  try {
    if (!receipt || !receipt.accountId || !receipt.messageId) return;
    if (db.messageByRfc(receipt.accountId, receipt.messageId)) return;
    const sent = db.folderByWellKnown(receipt.accountId, "sentitems");
    if (!sent) return;
    const when = new Date();
    const emailId = db.newMessageId();
    db.insertMessage({
      id: emailId,
      accountId: receipt.accountId,
      folderPath: sent.path,
      threadId: emailId,
      rfcMessageId: receipt.messageId,
      subject: receipt.subject || "",
      snippet: String(receipt.text || "").slice(0, 180),
      from: receipt.fromAddress || "",
      fromDisplayName: receipt.fromDisplayName || "",
      to: receipt.to || [],
      cc: receipt.cc || [],
      bcc: receipt.bcc || [],
      date: when.toISOString(),
      listSortTs: when.getTime(),
      isDraft: false,
      htmlBody: receipt.html || "",
      textBody: receipt.text || "",
      bodyComplete: true,
      recipientHeaders: { replyTo: [] },
      inReplyTo: receipt.inReplyTo || null,
    });
  } catch {
    // A durable submit already happened. A missing local Sent row can be adopted later.
  }
}

actions.install({ exclusive, secretFor, withMailClient, emitAccounts, broadcast,
  assertContextOwner: owner => assertMessageContextOwner(owner, false) });

module.exports = {
  privateChecklist(source, params) {
    if (!ready || !db.isReady()) throw new Error("Local mail is still opening.");
    return readerChecklist(db, source, params, accountId => accountEpochs.get(accountId) || 0);
  },
  closeMailboxCopyForTest() {
    if (mailboxCopyService?.active || mailboxMoveService?.active) throw new Error("Finish mailbox transfers before closing recovery storage.");
    mailboxCopyJournal?.close(); mailboxCopyJournal = null; mailboxCopyService = null; mailboxCopyStorageFailed = false;
  },
  closeMailboxMoveForTest() {
    if (mailboxMoveService?.active) throw new Error("Finish source Moves before closing recovery storage.");
    mailboxMoveService?.pause(); mailboxMoveJournal?.close(); mailboxMoveJournal = null; mailboxMoveService = null; mailboxMoveStorageFailed = false;
  },
  async stopLocalImports() { folderManager?.pause(); mailboxMoveService?.pause(); await mboxImporter?.stop(); mboxImporter = null; },
  closeLocalArchiveForTest() { if (mboxImporter) throw new Error("Stop imports before closing the local archive."); localStore?.close(); localStore = null; },
  timelineAccountStamp(id) {
    const account = db.accountById(id);
    if (!account) throw removedAccountError();
    return JSON.stringify([account.created_at, accountEpochs.get(id) || 0, account.auth_kind, account.profile,
      account.username, account.imap_host, account.imap_port, account.imap_tls, account.mail_transport, account.gmail_generation]);
  },
  async timelineDownload(id, accountId) {
    const row = db.messageById(id);
    if (!row || row.account_id !== accountId) throw removedAccountError();
    const account = bindAccount(db.accountById(accountId));
    await ensureBody(row, { retry: true });
    assertAccountCurrent(account);
  },
  init,
  answer,
  resolveResumedDraftOwner,
  localMessageLinkProof,
  readLocalMessageLink,
  settleActions: actions.settleActions,
  submitBotAction: actions.submitBotAction,
  settleAccount: actions.settleAccount,
  bytesFor,
  attachmentCacheForTest: attachmentCache,
  submitSmtp,
  setSmtpSenderForTest,
  noteBotSent,
  STARRED_FOLDER_ID,
  UNREAD_FOLDER_ID,
  messagesForAi,
  pumpScheduled,
  startBackgroundSync,
  stopIdle,
  idleSleep,
  idleWake,
  idleOffline,
  idleOnline,
  accountViews,
  dataFile,
  markMissingOAuthSecrets,
  syncGates,
  noteActive,
  mailQueueForTest,
  syncAccountById,
  syncAllForTest,
  fillOvernightBodies,
  resetOvernightForTest,
  syncPolicy: {
    get syncDays() { return syncHorizonDays(); },
    headerBatch: HEADER_BATCH,
    outlookBatch: OUTLOOK_BATCH,
    refreshPages: REFRESH_PAGES.slice(),
    pageDelayMs: PAGE_DELAY_MS,
    maxPages: MAX_PAGES,
    tickMs: TICK_MS,
    rateLimitMs: RATE_LIMIT_MS,
    stormMs: STORM_MS,
    gmailSyncPage: gmailPace.SYNC_PAGE,
    gmailReadUnitsPerMin: gmailPace.READ_UNITS_PER_MIN,
    pollMs: POLL_MS,
    syncRetryDelaysMs: syncRetry.SYNC_RETRY_DELAYS_MS.slice(),
    vacationRetryDelaysMs: syncRetry.OOO_RETRY_DELAYS_MS.slice(),
    idleRenewMs: idle.IDLE_RENEW_MS,
    idleSafetyPollMs: idle.IDLE_SAFETY_POLL_MS,
    idleBackoffCapMs: idle.IDLE_BACKOFF_CAP_MS,
    searchLimit: SEARCH_LIMIT,
  },
};

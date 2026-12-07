const { Persistence } = require("./persistence");
const crypto = require("crypto");
const listFilter = require("./list-filter");
const { dateBounds, dateConditions } = require("./search-date-range");
const primaryFolderLib = require("../../shared/primary-mailboxes");
const senderHeader = require("./sender-header");
const dsn = require("./dsn-report");
const perf = require("../performance-diagnostics");
const { performance } = require("node:perf_hooks");
const imapDispositions = require("./imap-dispositions").createStore({
  run, get, all, transaction, accountById, messageById, folderByPath, updateChanged,
});

let db = null;
let filePath = "";
let storage = null;
let closing = Promise.resolve();
let writes = null;
const observedSync = new Map();
let admitted = false;
let internalDepth = 0;
let opening = null;
let storeGeneration = 0;
let indexState = { phase: "idle", completed: 0, total: 0, resumed: false };
const indexListeners = new Set();
const STARTUP_STAGES = Object.freeze({ copy: "startup.copy", journal: "startup.journal", migrate: "startup.migrate",
  initialize: "startup.initialize", "body-backfill": "startup.body-backfill", summaries: "startup.summaries",
  search: "startup.index", admit: "startup.admit" });
let startupState = Object.freeze({ phase: "idle", elapsedMs: 0 });
let startupPhaseBegan = 0;
const startupListeners = new Set();
const listSummaries = new Map();
let pendingSummaries = null;

function openingError(code = "mail_not_ready") {
  return Object.assign(new Error(code === "mail_open_cancelled" ? "Opening the mailbox was cancelled."
    : "The mailbox is still opening. Retry when local search is ready."), { code, operationIssued: false, retryable: true });
}

function assertAdmitted() {
  if (!db || (!admitted && !internalDepth)) throw openingError();
}

function internal(work) {
  internalDepth++;
  try { return work(); } finally { internalDepth--; }
}

function reportIndex(next) {
  indexState = Object.freeze({ ...next });
  for (const listener of indexListeners) {
    try { listener({ ...indexState }); } catch { /* UI observers cannot change storage */ }
  }
  if (opening && !opening.cancelled && startupState.phase === "search") {
    reportStartup({ phase: "search", searchPhase: next.phase, completed: next.completed, total: next.total, resumed: next.resumed });
  }
}

function reportStartup(next) {
  if (!Object.hasOwn(STARTUP_STAGES, next.phase) && !["idle", "ready", "failed", "cancelled"].includes(next.phase)) return;
  if (startupState.phase !== next.phase) {
    const previous = STARTUP_STAGES[startupState.phase];
    if (previous) perf.phase?.(previous, ["failed", "cancelled"].includes(next.phase) ? next.phase : "complete");
    startupPhaseBegan = performance.now();
    const stage = STARTUP_STAGES[next.phase];
    if (stage) perf.phase?.(stage, "start");
  }
  const value = { phase: next.phase, elapsedMs: Math.max(0, Math.round(performance.now() - startupPhaseBegan)) };
  for (const key of ["completed", "total", "sourceBytes", "completedBytes", "totalBytes"]) {
    if (Number.isSafeInteger(next[key]) && next[key] >= 0) value[key] = next[key];
  }
  if (["idle", "building", "ready"].includes(next.searchPhase)) value.searchPhase = next.searchPhase;
  if (next.resumed === true) value.resumed = true;
  startupState = Object.freeze(value);
  for (const listener of startupListeners) {
    try { listener({ ...startupState }); } catch {}
  }
}

async function startupPhase(operation, phase, stage, work) {
  reportStartup({ phase });
  await new Promise(resolve => setImmediate(resolve));
  assertOpening(operation);
  return perf.measure(stage, work);
}

function all(sql, params = []) {
  assertAdmitted();
  const stmt = db.prepare(sql);
  stmt.bind(params);
  const rows = [];
  while (stmt.step()) rows.push(stmt.getAsObject());
  stmt.free();
  return rows;
}

function get(sql, params = []) {
  return all(sql, params)[0] || null;
}

function assertAccountPresent(id) {
  if (accountById(id)) return;
  const error = new Error("This mailbox was removed. Refresh before continuing.");
  error.code = "account_removed";
  error.operationIssued = false;
  throw error;
}

function run(sql, params = []) {
  if (!writes) throw new Error("Mail writes require a transaction.");
  db.run(sql, params);
  recordWrite(sql, params);
}

function recordWrite(sql, params) {
  if (!writes) throw new Error("Mail writes require a transaction.");
  if (!storage.initialized) return;
  const last = writes[writes.length - 1];
  if (last && last.sql === sql) last.bindings.push(params);
  else writes.push({ sql, bindings: [params] });
}

function changeStamp() {
  return `${get("SELECT total_changes() AS n").n}:${get("PRAGMA schema_version").schema_version}`;
}

function transaction(fn) {
  assertAdmitted();
  if (writes) return fn();
  return perf.sync("db.transaction", () => transact(fn));
}

function transact(fn) {
  if (writes) return fn();
  db.run("BEGIN");
  const before = changeStamp();
  writes = [];
  const summaries = new Map();
  pendingSummaries = summaries;
  let journalOffset = null;
  let value;
  try {
    value = fn();
    if (value && typeof value.then === "function") throw new Error("Mail transactions must be synchronous.");
    const changed = changeStamp() !== before;
    if (changed && storage.initialized) {
      db.run("UPDATE morrow_storage SET sequence = ? WHERE id = 1", [storage.sequence + 1]);
      journalOffset = storage.append(writes);
    }
    db.run("COMMIT");
  } catch (error) {
    if (journalOffset != null) {
      try { storage.rewind(journalOffset); } catch { error.storageUncertain = true; }
    }
    try { db.run("ROLLBACK"); } catch { /* already closed */ }
    // If even truncating/syncing an unsuccessful append failed, continuing could
    // put another transaction behind an uncertain tail. Require a fresh open.
    if (error.storageUncertain) close();
    throw error;
  } finally {
    writes = null;
    pendingSummaries = null;
  }
  for (const [key, summary] of summaries) cacheSummary(key, summary);
  if (journalOffset != null) storage.committed();
  return value;
}

function updateChanged(table, patch, where, whereParams) {
  const entries = Object.entries(patch);
  if (!entries.length) return false;
  const values = entries.map(([, value]) => value);
  run(`UPDATE ${table} SET ${entries.map(([key]) => `${key} = ?`).join(", ")}
    WHERE ${where} AND (${entries.map(([key]) => `${key} IS NOT ?`).join(" OR ")})`,
  [...values, ...whereParams, ...values]);
  return db.getRowsModified() > 0;
}

function migrate() {
  run(`CREATE TABLE IF NOT EXISTS accounts (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL,
    username TEXT NOT NULL,
    profile TEXT NOT NULL,
    imap_host TEXT NOT NULL,
    imap_port INTEGER NOT NULL,
    imap_tls INTEGER NOT NULL,
    smtp_host TEXT NOT NULL,
    smtp_port INTEGER NOT NULL,
    smtp_tls INTEGER NOT NULL,
    delimiter TEXT NOT NULL DEFAULT '/',
    auth_error TEXT,
    created_at INTEGER NOT NULL,
    display_name TEXT,
    label TEXT
  )`);
  
  try {
    const cols = all("PRAGMA table_info(accounts)").map((row) => row.name);
    if (!cols.includes("auth_kind")) {
      run("ALTER TABLE accounts ADD COLUMN auth_kind TEXT NOT NULL DEFAULT 'password'");
    }
    if (!cols.includes("display_name")) {
      run("ALTER TABLE accounts ADD COLUMN display_name TEXT");
    }
  } catch { /* fresh DB */ }

  run(`CREATE TABLE IF NOT EXISTS folders (
    account_id TEXT NOT NULL,
    path TEXT NOT NULL,
    name TEXT NOT NULL,
    well_known TEXT,
    uid_validity INTEGER,
    unread INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    synced_at INTEGER,
    uid_cursor INTEGER NOT NULL DEFAULT 0,
    window_done INTEGER NOT NULL DEFAULT 0,
    sync_horizon_days INTEGER,
    PRIMARY KEY (account_id, path)
  )`);
  run(`CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    uid INTEGER NOT NULL,
    uid_validity INTEGER NOT NULL,
    thread_id TEXT NOT NULL,
    rfc_message_id TEXT,
    in_reply_to TEXT,
    subject TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    from_addr TEXT NOT NULL DEFAULT '',
    to_json TEXT NOT NULL DEFAULT '[]',
    cc_json TEXT NOT NULL DEFAULT '[]',
    bcc_json TEXT NOT NULL DEFAULT '[]',
    date_iso TEXT NOT NULL,
    list_sort_ts INTEGER NOT NULL,
    unread INTEGER NOT NULL DEFAULT 0,
    starred INTEGER NOT NULL DEFAULT 0,
    is_draft INTEGER NOT NULL DEFAULT 0,
    has_attachments INTEGER NOT NULL DEFAULT 0,
    html_body TEXT,
    text_body TEXT,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    body_complete INTEGER NOT NULL DEFAULT 0
  )`);
  try {
    const folderCols = all("PRAGMA table_info(folders)").map((row) => row.name);
    if (!folderCols.includes("uid_cursor")) {
      run("ALTER TABLE folders ADD COLUMN uid_cursor INTEGER NOT NULL DEFAULT 0");
    }
    if (!folderCols.includes("window_done")) {
      run("ALTER TABLE folders ADD COLUMN window_done INTEGER NOT NULL DEFAULT 0");
    }
    if (!folderCols.includes("sync_horizon_days")) {
      run("ALTER TABLE folders ADD COLUMN sync_horizon_days INTEGER");
    }
  } catch { /* fresh table already has the columns */ }

  run(`CREATE INDEX IF NOT EXISTS messages_folder ON messages(account_id, folder_path, list_sort_ts)`);
  run(`CREATE INDEX IF NOT EXISTS messages_uid ON messages(account_id, folder_path, uid_validity, uid)`);
  if (!all("PRAGMA table_info(messages)").some((row) => row.name === "recipient_headers_json")) {
    run("ALTER TABLE messages ADD COLUMN recipient_headers_json TEXT");
  }
  if (!all("PRAGMA table_info(messages)").some(row => row.name === "list_unsubscribe_json")) {
    run("ALTER TABLE messages ADD COLUMN list_unsubscribe_json TEXT");
  }
  if (!all("PRAGMA table_info(messages)").some((row) => row.name === "body_warning")) {
    run("ALTER TABLE messages ADD COLUMN body_warning TEXT");
  }
  if (!all("PRAGMA table_info(messages)").some((row) => row.name === "decoding_json")) {
    run("ALTER TABLE messages ADD COLUMN decoding_json TEXT");
  }
  if (!all("PRAGMA table_info(messages)").some(row => row.name === "dsn_redraft_json")) {
    run("ALTER TABLE messages ADD COLUMN dsn_redraft_json TEXT");
  }
  if (!all("PRAGMA table_info(messages)").some(row => row.name === "date_source")) {
    run("ALTER TABLE messages ADD COLUMN date_source TEXT");
  }
  for (const column of ["body_retry_blocked", "body_retry_after"]) {
    if (!all("PRAGMA table_info(messages)").some(row => row.name === column)) run(`ALTER TABLE messages ADD COLUMN ${column} INTEGER NOT NULL DEFAULT 0`);
  }
  // NULL distinguishes old caches and unsupported providers from observed flags.
  for (const column of ["replied", "forwarded"]) {
    if (!all("PRAGMA table_info(messages)").some(row => row.name === column)) run(`ALTER TABLE messages ADD COLUMN ${column} INTEGER`);
  }
  if (!all("PRAGMA table_info(messages)").some(row => row.name === "disposition_json")) run("ALTER TABLE messages ADD COLUMN disposition_json TEXT");
  for (const column of ["disposition_provider_replied", "disposition_provider_forwarded", "reply_inference_eligible"]) {
    if (!all("PRAGMA table_info(messages)").some(row => row.name === column)) run(`ALTER TABLE messages ADD COLUMN ${column} INTEGER`);
  }
  run(`CREATE TABLE IF NOT EXISTS gmail_dispositions (
    account_id TEXT NOT NULL, provider_id TEXT NOT NULL, replied INTEGER NOT NULL DEFAULT 0,
    forwarded INTEGER NOT NULL DEFAULT 0, inferred INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(account_id, provider_id))`);
  run("CREATE INDEX IF NOT EXISTS messages_rfc_identity ON messages(account_id, rfc_message_id)");
  run("CREATE INDEX IF NOT EXISTS messages_reply_parent ON messages(account_id, in_reply_to)");
  run("CREATE INDEX IF NOT EXISTS messages_reply_candidates ON messages(account_id, folder_path, in_reply_to) WHERE reply_inference_eligible = 1 AND is_draft = 0");
  run("CREATE INDEX IF NOT EXISTS messages_reply_uninspected ON messages(account_id, folder_path, uid) WHERE reply_inference_eligible IS NULL AND is_draft = 0 AND in_reply_to IS NOT NULL");
  run(`CREATE TRIGGER IF NOT EXISTS body_retry_identity AFTER UPDATE OF account_id, folder_path, uid, uid_validity, gmail_id ON messages
    WHEN OLD.account_id IS NOT NEW.account_id OR OLD.folder_path IS NOT NEW.folder_path OR OLD.uid IS NOT NEW.uid
      OR OLD.uid_validity IS NOT NEW.uid_validity OR OLD.gmail_id IS NOT NEW.gmail_id
    BEGIN UPDATE messages SET body_retry_blocked = 0, body_retry_after = 0 WHERE id = NEW.id; END`);
  if (!all("PRAGMA table_info(messages)").some((row) => row.name === "draft_pending")) {
    run("ALTER TABLE messages ADD COLUMN draft_pending INTEGER NOT NULL DEFAULT 0");
  }
  if (!all("PRAGMA table_info(messages)").some((row) => row.name === "from_display_name")) {
    run("ALTER TABLE messages ADD COLUMN from_display_name TEXT");
  }
  if (!all("PRAGMA table_info(messages)").some((row) => row.name === "from_address")) {
    run("ALTER TABLE messages ADD COLUMN from_address TEXT");
  }
  if (!all("PRAGMA table_info(accounts)").some((row) => row.name === "send_as_json")) {
    run("ALTER TABLE accounts ADD COLUMN send_as_json TEXT");
  }
  if (!all("PRAGMA table_info(accounts)").some((row) => row.name === "label")) {
    run("ALTER TABLE accounts ADD COLUMN label TEXT");
  }
  for (const [table, column, type] of [["accounts", "mail_transport", "TEXT NOT NULL DEFAULT 'imap'"],
    ["accounts", "gmail_generation", "INTEGER"], ["folders", "provider_id", "TEXT"], ["messages", "gmail_id", "TEXT"]]) {
    if (!all(`PRAGMA table_info(${table})`).some(row => row.name === column)) run(`ALTER TABLE ${table} ADD COLUMN ${column} ${type}`);
  }
  imapDispositions.schema();
  run(`CREATE TABLE IF NOT EXISTS gmail_messages (
    account_id TEXT NOT NULL, provider_id TEXT NOT NULL, local_uid INTEGER NOT NULL,
    thread_id TEXT, draft_id TEXT, labels_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (account_id, provider_id), UNIQUE (account_id, local_uid)
  )`);
  if (!all("PRAGMA table_info(gmail_messages)").some(row => row.name === "trash_labels_json")) run("ALTER TABLE gmail_messages ADD COLUMN trash_labels_json TEXT");
  run(`CREATE TABLE IF NOT EXISTS gmail_aliases (
    account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL,
    provider_id TEXT NOT NULL, PRIMARY KEY (account_id, folder_path, uid, uid_validity)
  )`);
  run(`CREATE TABLE IF NOT EXISTS gmail_sync (
    account_id TEXT NOT NULL, folder_path TEXT NOT NULL, state_json TEXT NOT NULL,
    PRIMARY KEY (account_id, folder_path)
  )`);
  run(`CREATE TABLE IF NOT EXISTS mail_notification_state (
    account_id TEXT PRIMARY KEY, state_json TEXT NOT NULL
  )`);
  run(`CREATE TABLE IF NOT EXISTS sent_followups (
    account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, due_at INTEGER NOT NULL, source_json TEXT NOT NULL,
    PRIMARY KEY (account_id, rfc_id)
  )`);
  run(`CREATE TABLE IF NOT EXISTS personal_followups (
    account_id TEXT NOT NULL, message_id TEXT NOT NULL, due_at INTEGER NOT NULL, label TEXT NOT NULL, source_json TEXT NOT NULL,
    PRIMARY KEY (account_id, message_id)
  )`);
  run(`CREATE TABLE IF NOT EXISTS sent_followup_history (
    account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, cleared_at INTEGER NOT NULL, subject TEXT NOT NULL, reply_json TEXT NOT NULL,
    PRIMARY KEY (account_id, rfc_id)
  )`);
  run(`CREATE TABLE IF NOT EXISTS reader_private_checklist (
    account_id TEXT NOT NULL, message_id TEXT NOT NULL, source_identity TEXT NOT NULL,
    item_id TEXT NOT NULL, excerpt TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, message_id, source_identity, item_id)
  )`);
  run(`CREATE TRIGGER IF NOT EXISTS reader_private_checklist_forget_message AFTER DELETE ON messages
    BEGIN DELETE FROM reader_private_checklist WHERE account_id = old.account_id AND message_id = old.id; END`);
  run("CREATE INDEX IF NOT EXISTS messages_gmail ON messages(account_id, gmail_id, folder_path)");
  run(`CREATE INDEX IF NOT EXISTS messages_thread ON messages(account_id, thread_id)`);
  run(`CREATE TABLE IF NOT EXISTS snooze (
    account_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    until_iso TEXT NOT NULL,
    PRIMARY KEY (account_id, thread_id)
  )`);
  run(`CREATE TABLE IF NOT EXISTS blobs (
    id TEXT PRIMARY KEY,
    filename TEXT NOT NULL,
    mime TEXT NOT NULL,
    data BLOB NOT NULL
  )`);
  run(`CREATE TABLE IF NOT EXISTS ops (
    id TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL
  )`);
  run(`CREATE TABLE IF NOT EXISTS mail_actions (
    id TEXT PRIMARY KEY,
    batch_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    intent_json TEXT NOT NULL,
    prior_json TEXT NOT NULL,
    prior_row_json TEXT,
    source_json TEXT NOT NULL,
    phase TEXT NOT NULL,
    receipt TEXT,
    error TEXT,
    undo_op_id TEXT,
    created_at INTEGER NOT NULL
  )`);
  run(`CREATE INDEX IF NOT EXISTS mail_actions_message ON mail_actions(message_id, generation)`);
  run(`CREATE INDEX IF NOT EXISTS mail_actions_account ON mail_actions(account_id, phase, created_at)`);
  run(`CREATE TABLE IF NOT EXISTS mail_templates (
    account_id TEXT NOT NULL,
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    subject TEXT NOT NULL,
    html_body TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
  )`);
  run(`CREATE TABLE IF NOT EXISTS signatures (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    name TEXT NOT NULL,
    body_text TEXT,
    body_html TEXT,
    is_default INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
  )`);
  run(`CREATE INDEX IF NOT EXISTS signatures_account ON signatures(account_id, created_at)`);
  run(`CREATE TABLE IF NOT EXISTS signature_domains (
    account_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    signature_id TEXT NOT NULL,
    PRIMARY KEY (account_id, domain)
  )`);
  run(`CREATE TABLE IF NOT EXISTS scheduled_sends (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    send_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    error TEXT,
    message_id TEXT,
    receipt_json TEXT,
    created_at INTEGER NOT NULL
  )`);
  if (!all("PRAGMA table_info(scheduled_sends)").some(row => row.name === "message_id")) {
    run("ALTER TABLE scheduled_sends ADD COLUMN message_id TEXT");
    // Legacy pending/failed rows have no durable proof that submission never
    // started. Preserve their payload but require review after this upgrade.
    run("UPDATE scheduled_sends SET status = 'unknown', error = ? WHERE status IN ('pending', 'failed')",
      ["This saved delivery needs review after the safety upgrade. Check Sent before recovering a copy; it will not send automatically."]);
  }
  if (!all("PRAGMA table_info(scheduled_sends)").some(row => row.name === "receipt_json")) {
    run("ALTER TABLE scheduled_sends ADD COLUMN receipt_json TEXT");
  }
  if (!all("PRAGMA table_info(scheduled_sends)").some(row => row.name === "summary_json")) run("ALTER TABLE scheduled_sends ADD COLUMN summary_json TEXT");
  run(`CREATE INDEX IF NOT EXISTS scheduled_due ON scheduled_sends(status, send_at)`);
  run(`CREATE TABLE IF NOT EXISTS inbox_rules (
    account_id TEXT NOT NULL,
    id TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    enabled INTEGER NOT NULL DEFAULT 1,
    match_json TEXT NOT NULL,
    actions_json TEXT NOT NULL,
    since_uid INTEGER NOT NULL DEFAULT 0,
    position INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
  )`);
  run(`CREATE INDEX IF NOT EXISTS inbox_rules_account ON inbox_rules(account_id, position)`);
  run("CREATE TABLE IF NOT EXISTS recipient_revision (id INTEGER PRIMARY KEY, value INTEGER NOT NULL)");
  run("INSERT OR IGNORE INTO recipient_revision VALUES (1, 0)");
  run("CREATE TABLE IF NOT EXISTS recipient_changes (id TEXT PRIMARY KEY, revision INTEGER NOT NULL)");
  run("CREATE INDEX IF NOT EXISTS recipient_changes_revision ON recipient_changes(revision)");
  run("CREATE INDEX IF NOT EXISTS recipient_headers_page ON messages(is_draft, id)");
  const headerFields = ["account_id", "gmail_id", "from_addr", "from_address", "from_display_name", "to_json", "cc_json", "bcc_json", "list_sort_ts", "is_draft"];
  for (const operation of ["INSERT", "UPDATE", "DELETE"]) {
    const source = operation === "DELETE" ? "OLD" : "NEW";
    const condition = operation === "UPDATE"
      ? `(OLD.is_draft = 0 OR NEW.is_draft = 0) AND (${headerFields.map(field => `OLD.${field} IS NOT NEW.${field}`).join(" OR ")})`
      : `${source}.is_draft = 0`;
    run(`CREATE TRIGGER IF NOT EXISTS recipient_headers_${operation.toLowerCase()} AFTER ${operation} ON messages
      WHEN ${condition} BEGIN
        UPDATE recipient_revision SET value = value + 1 WHERE id = 1;
        INSERT OR REPLACE INTO recipient_changes(id, revision) SELECT ${source}.id, value FROM recipient_revision WHERE id = 1;
      END`);
  }
  if (!all("PRAGMA table_info(messages)").some(row => row.name === "has_body")) run("ALTER TABLE messages ADD COLUMN has_body INTEGER");
  run("CREATE INDEX IF NOT EXISTS messages_body_metadata_pending ON messages(id) WHERE has_body IS NULL");
  for (const operation of ["INSERT", "UPDATE OF html_body, text_body"]) {
    run(`CREATE TRIGGER IF NOT EXISTS message_body_metadata_${operation === "INSERT" ? "insert" : "update"} AFTER ${operation} ON messages
      BEGIN UPDATE messages SET has_body = (COALESCE(trim(NEW.html_body, ${BODY_SPACE}), '') != ''
        OR COALESCE(trim(NEW.text_body, ${BODY_SPACE}), '') != '') WHERE id = NEW.id; END`);
  }
  run("CREATE INDEX IF NOT EXISTS messages_folder_page ON messages(account_id, folder_path, list_sort_ts DESC, id DESC)");
  run("CREATE INDEX IF NOT EXISTS messages_global_page ON messages(list_sort_ts DESC, id DESC)");
  // Eligibility belongs in the index; completed history must not be visited on
  // each idle body poll. Retry time and folder exclusions remain query filters.
  run(`CREATE INDEX IF NOT EXISTS messages_pending_body_page ON messages(list_sort_ts DESC, id DESC)
    WHERE uid > 0 AND body_complete != 1 AND is_draft = 0 AND body_retry_blocked = 0`);
  run("CREATE INDEX IF NOT EXISTS messages_unread_page ON messages(account_id, list_sort_ts DESC, id DESC, folder_path, thread_id) WHERE unread = 1");
  run("CREATE INDEX IF NOT EXISTS messages_starred_page ON messages(account_id, list_sort_ts DESC, id DESC, folder_path, thread_id) WHERE starred = 1");
  run("CREATE INDEX IF NOT EXISTS snooze_expiry ON snooze(until_iso)");
  run("CREATE TABLE IF NOT EXISTS mail_list_revision (id INTEGER PRIMARY KEY, value INTEGER NOT NULL)");
  run("INSERT OR IGNORE INTO mail_list_revision VALUES (1, 0)");
  run("CREATE TABLE IF NOT EXISTS mail_changes (account_id TEXT NOT NULL, folder_path TEXT NOT NULL, revision INTEGER NOT NULL, PRIMARY KEY(account_id, folder_path))");
  run("CREATE INDEX IF NOT EXISTS mail_changes_revision ON mail_changes(revision)");
  const summaryFields = ["account_id", "folder_path", "thread_id", "uid", "list_sort_ts", "unread", "starred", "is_draft", "has_attachments", "body_complete", "body_retry_blocked", "body_retry_after", "subject", "from_addr", "from_display_name", "from_address", "draft_pending", "to_json", "cc_json", "snippet", "replied", "forwarded"];
  for (const table of ["messages", "folders", "snooze", "accounts"]) {
    for (const operation of ["INSERT", "UPDATE", "DELETE"]) {
      const condition = table === "messages" && operation === "UPDATE"
        ? `WHEN ${summaryFields.map(field => `OLD.${field} IS NOT NEW.${field}`).join(" OR ")}` : "";
      // Snooze always notices folder_path '' — OLD+NEW would duplicate the same PK.
      // Prefer NEW-only on UPDATE; messages still need OLD+NEW when folder_path moves.
      const sources = operation === "UPDATE"
        ? (table === "snooze" ? ["NEW"] : ["OLD", "NEW"])
        : [operation === "DELETE" ? "OLD" : "NEW"];
      // INSERT OR REPLACE inside an AFTER UPDATE fired by INSERT…ON CONFLICT DO UPDATE
      // raises UNIQUE on mail_changes when the row already exists (nested UPSERT quirk).
      // Explicit ON CONFLICT DO UPDATE is safe under setSnooze and plain updates.
      const notices = ["messages", "snooze"].includes(table) ? sources.map(source =>
        `INSERT INTO mail_changes(account_id, folder_path, revision)
          SELECT ${source}.account_id, ${table === "messages" ? `${source}.folder_path` : "''"}, value FROM mail_list_revision WHERE id = 1
          ON CONFLICT(account_id, folder_path) DO UPDATE SET revision = excluded.revision;`).join("\n") : "";
      const trigger = `mail_list_${table}_${operation.toLowerCase()}`;
      const sql = `CREATE TRIGGER ${trigger} AFTER ${operation} ON ${table}
        ${condition} BEGIN UPDATE mail_list_revision SET value = value + 1 WHERE id = 1; ${notices} END`;
      // DROP+CREATE every migrate rewrites sqlite_master (fails persistence reopen=0).
      // Refresh only when missing or body differs (upgrades OR REPLACE → ON CONFLICT).
      const existing = get("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?", [trigger])?.sql;
      if (existing !== sql) {
        run(`DROP TRIGGER IF EXISTS ${trigger}`);
        run(sql);
      }
    }
  }
  ensureSummarySchema();
  ensureSearchSchema();
  require("../timeline/storage").migrate({ run, all });
}

function ensureSummarySchema() {
  run(`CREATE TABLE IF NOT EXISTS mail_folder_counts (account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
    total INTEGER NOT NULL, unread INTEGER NOT NULL, PRIMARY KEY(account_id, folder_path))`);
  for (const operation of ["INSERT", "UPDATE", "DELETE"]) {
    const condition = operation === "UPDATE"
      ? "WHEN OLD.account_id IS NOT NEW.account_id OR OLD.folder_path IS NOT NEW.folder_path OR OLD.unread IS NOT NEW.unread" : "";
    run(`CREATE TRIGGER IF NOT EXISTS mail_folder_counts_${operation.toLowerCase()} AFTER ${operation} ON messages ${condition} BEGIN
      ${operation !== "INSERT" ? `UPDATE mail_folder_counts SET total = total - 1, unread = unread - (OLD.unread = 1)
        WHERE account_id = OLD.account_id AND folder_path = OLD.folder_path;` : ""}
      ${operation !== "DELETE" ? `UPDATE mail_folder_counts SET total = total + 1, unread = unread + (NEW.unread = 1)
        WHERE account_id = NEW.account_id AND folder_path = NEW.folder_path;` : ""}
    END`);
  }
  const dependencies = {
    membership: ["id", "account_id", "folder_path"],
    unread: ["unread"], flagged: ["starred"], attachments: ["has_attachments"], ordering: ["list_sort_ts"],
    snoozed: ["thread_id"],
  };
  const columns = Object.keys(dependencies);
  run(`CREATE TABLE IF NOT EXISTS mail_summary_revision (account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
    ${columns.map(column => `${column} INTEGER NOT NULL DEFAULT 0`).join(", ")}, PRIMARY KEY(account_id, folder_path))`);
  for (const operation of ["INSERT", "UPDATE", "DELETE"]) {
    const changed = fields => fields.map(field => `OLD.${field} IS NOT NEW.${field}`).join(" OR ");
    const condition = operation === "UPDATE" ? `WHEN ${changed(Object.values(dependencies).flat())}` : "";
    const values = columns.map(column => operation === "UPDATE" ? `(${changed(dependencies[column])})` : column === "membership" ? "1" : "0");
    const sources = operation === "UPDATE" ? ["OLD", "NEW"] : [operation === "DELETE" ? "OLD" : "NEW"];
    const scopes = sources.flatMap(source => [
      `SELECT ${source}.account_id AS account_id, ${source}.folder_path AS folder_path`,
      `SELECT ${source}.account_id, ''`,
    ]).join(" UNION ");
    run(`CREATE TRIGGER IF NOT EXISTS mail_summary_messages_${operation.toLowerCase()} AFTER ${operation} ON messages ${condition}
      BEGIN INSERT INTO mail_summary_revision(account_id, folder_path, ${columns.join(", ")})
        SELECT account_id, folder_path, ${values.join(", ")} FROM (${scopes}) WHERE true
        ON CONFLICT(account_id, folder_path) DO UPDATE SET
        ${columns.map(column => `${column} = ${column} + excluded.${column}`).join(", ")}; END`);
    const snoozeSources = sources.map(source => `SELECT ${source}.account_id AS account_id`).join(" UNION ");
    run(`CREATE TRIGGER IF NOT EXISTS mail_summary_snooze_${operation.toLowerCase()} AFTER ${operation} ON snooze
      BEGIN INSERT INTO mail_summary_revision(account_id, folder_path, snoozed)
        SELECT account_id, '', 1 FROM (${snoozeSources}) WHERE true
        ON CONFLICT(account_id, folder_path) DO UPDATE SET snoozed = snoozed + 1; END`);
  }
}

function open(target, options = {}) {
  if (options.signal?.aborted) return Promise.reject(openingError("mail_open_cancelled"));
  if (writes) return Promise.reject(openingError("mail_open_busy"));
  if (opening) {
    if (opening.target === target && !opening.cancelled && (!options.signal || options.signal === opening.signal)) return opening.promise;
    return Promise.reject(openingError("mail_open_busy"));
  }
  const operation = { target, signal: options.signal, cancelled: !!options.signal?.aborted };
  const abort = () => { operation.cancelled = true; };
  operation.signal?.addEventListener("abort", abort, { once: true });
  admitted = false;
  opening = operation;
  operation.promise = Promise.resolve().then(() => perf.measure("startup.db", () => openDatabase(target, operation))).finally(() => {
    operation.signal?.removeEventListener("abort", abort);
    if (opening === operation) opening = null;
  });
  return operation.promise;
}

function assertOpening(operation) {
  if (opening !== operation || operation.cancelled) throw openingError("mail_open_cancelled");
}

async function openDatabase(target, operation) {
  assertOpening(operation);
  closeStore();
  await closing;
  assertOpening(operation);
  reportIndex({ phase: "idle", completed: 0, total: 0, resumed: false });
  reportStartup({ phase: "idle" });
  assertOpening(operation);
  filePath = target;
  storeGeneration++;
  const ownedStorage = new Persistence(target, { startup: true, onProgress: progress => {
    if (opening === operation && !operation.cancelled) reportStartup(progress);
  } });
  let ownedDb;
  try {
    ownedDb = await ownedStorage.open();
    assertOpening(operation);
    ownedDb.raw.function("morrow_list_text", { deterministic: true }, listFilter.connectedText);
    ownedDb.raw.function("morrow_list_draft_to", { deterministic: true }, listFilter.matchesDraftTo);
    ownedDb.raw.function("morrow_first_draft_to", { deterministic: true }, listFilter.firstDraftTo);
    ownedDb.raw.function("morrow_has_file", { deterministic: true }, (raw) => Number(hasListFileAttachments(1, jsonList(raw))));
    ownedDb.raw.function("morrow_to_me", { deterministic: true }, require("./to-me").matches);
    ownedDb.raw.function("morrow_scheduled_header", { deterministic: true }, scheduledHeader);
    ownedDb.raw.function("morrow_search_excerpt", { deterministic: true }, searchExcerpt);
    db = ownedDb;
    storage = ownedStorage;
    await startupPhase(operation, "migrate", "startup.migrate", () => internal(() => transaction(migrate)));
    if (!storage.initialized) await startupPhase(operation, "initialize", "startup.initialize", () => storage.initialize(db));
    assertOpening(operation);
    await startupPhase(operation, "body-backfill", "startup.body-backfill", () => ensureBodyMetadata(operation));
    await startupPhase(operation, "summaries", "startup.summaries", async () => {
      await ensureScheduledSummaries(operation);
      await ensureGmailDispositions(operation);
    });
    await startupPhase(operation, "search", "startup.index", () => ensureSearchIndex(operation));
    assertOpening(operation);
    await startupPhase(operation, "admit", "startup.admit", () => {
      admitted = true;
      ownedStorage.finishStartup();
    });
    reportStartup({ phase: "ready" });
    assertOpening(operation);
  } catch (error) {
    reportStartup({ phase: operation.cancelled ? "cancelled" : "failed" });
    if (storage === ownedStorage) await closeStore();
    else {
      if (ownedDb) ownedDb.close();
      await ownedStorage.close();
    }
    throw error;
  }
}

async function ensureGmailDispositions(operation) {
  let cursor = 0;
  while (true) {
    assertOpening(operation);
    const rows = internal(() => all(`SELECT m.rowid AS position, m.account_id, m.in_reply_to FROM messages m
      JOIN accounts a ON a.id = m.account_id JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path
      WHERE a.mail_transport = 'gmail_api' AND m.gmail_id IS NOT NULL AND f.well_known = 'sentitems'
      AND m.reply_inference_eligible = 1 AND m.is_draft = 0 AND m.in_reply_to IS NOT NULL
      AND m.rowid > ? ORDER BY m.rowid LIMIT 100`, [cursor]));
    if (!rows.length) return;
    internal(() => transaction(() => {
      for (const row of rows) refreshGmailDisposition(row.account_id, row.in_reply_to);
    }));
    cursor = rows[rows.length - 1].position;
    await new Promise(resolve => setImmediate(resolve));
  }
}

function close() {
  admitted = false;
  if (opening) {
    opening.cancelled = true;
    const current = closeStore();
    return Promise.all([current, opening.promise.catch(() => {})]).then(() => {});
  }
  return closeStore();
}

function closeStore() {
  admitted = false;
  if (storage) closing = storage.close();
  if (db) db.close();
  db = null;
  storage = null;
  observedSync.clear();
  listSummaries.clear();
  return closing;
}

function hasAccounts() {
  if (!isReady()) return false;
  return get("SELECT COUNT(*) AS n FROM accounts").n > 0;
}

// Capture synchronously between transactions so metadata and projection describe one commit.
function captureSyntheticInbox(profile, accountId, folderPath) {
  const { realpathSync } = require("node:fs");
  const path = require("node:path");
  if (!isReady() || writes || folderPath !== "INBOX" || typeof accountId !== "string"
      || !/^[a-z0-9-]{1,64}$/.test(accountId)
      || realpathSync(filePath) !== path.join(profile, "mail.sqlite")) {
    throw new Error("A ready synthetic Inbox is required.");
  }
  const account = accountById(accountId);
  const folder = folderByPath(accountId, folderPath);
  if (account?.email !== accountId + "@example.invalid" || folder?.well_known !== "inbox"
      || Buffer.byteLength(folder.name) > 256) {
    throw new Error("A ready synthetic Inbox is required.");
  }
  const fields = "id, subject, from_addr, from_display_name, date_iso, list_sort_ts, unread";
  const text = "CASE WHEN body_complete = 1 THEN text_body END";
  const scope = "FROM messages WHERE account_id COLLATE BINARY = ? AND folder_path COLLATE BINARY = ? ORDER BY id LIMIT 257";
  // Do not materialize a large field or silently return a partial Inbox.
  const bounded = ["id", "subject", "from_addr", "from_display_name", "date_iso", text]
    .map(field => `COALESCE(length(CAST((${field}) AS BLOB)), 0)`).join(" + ");
  const sizes = all(`SELECT ${bounded} AS size ${scope}`, [accountId, folderPath]);
  if (sizes.length > 256 || sizes.reduce((total, row) => total + row.size, 0) > 1024 * 1024) {
    throw new Error("Synthetic Inbox exceeds the handoff limit.");
  }
  const { generation, sequence } = get("SELECT generation, sequence FROM morrow_storage WHERE id = 1");
  const rows = all(`SELECT ${fields}, ${text} AS text_body ${scope}`, [accountId, folderPath]);
  return Buffer.from(JSON.stringify({ version: 1, generation, sequence, accountId, folderPath, name: folder.name, rows }));
}

function isReady() {
  return !!db && admitted;
}

function listAccountRows() {
  return all("SELECT * FROM accounts ORDER BY created_at ASC, id ASC");
}

function accountById(id) {
  if (!id) return null;
  return get("SELECT * FROM accounts WHERE id = ?", [id]);
}

function accountByEmail(email) {
  return get("SELECT * FROM accounts WHERE lower(email) = lower(?)", [email]);
}

function insertAccount(row) {
  transaction(() => {
    run(
      `INSERT INTO accounts (
        id, email, username, profile, imap_host, imap_port, imap_tls,
        smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, auth_kind, display_name
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?)`,
      [
        row.id, row.email, row.username, row.profile,
        row.imapHost, row.imapPort, row.imapTls ? 1 : 0,
        row.smtpHost, row.smtpPort, row.smtpTls ? 1 : 0,
        row.delimiter || "/", row.createdAt,
        row.authKind || "password",
        row.displayName || null,
      ]
    );
  });
}

function updateAccountLogin(id, row) {
  transaction(() => {
    const priorKey = require("./imap-dispositions").accountKey(accountById(id));
    run(
      `UPDATE accounts SET
        username = ?, profile = ?, imap_host = ?, imap_port = ?, imap_tls = ?,
        smtp_host = ?, smtp_port = ?, smtp_tls = ?, auth_error = NULL,
        auth_kind = COALESCE(?, auth_kind),
        display_name = COALESCE(?, display_name)
      WHERE id = ?`,
      [
        row.username, row.profile, row.imapHost, row.imapPort, row.imapTls ? 1 : 0,
        row.smtpHost, row.smtpPort, row.smtpTls ? 1 : 0,
        row.authKind || null,
        row.displayName == null ? null : String(row.displayName),
        id,
      ]
    );
    if (priorKey !== require("./imap-dispositions").accountKey(accountById(id))) imapDispositions.resetAccount(id);
  });
}

function setAuthError(id, message) {
  transaction(() => updateChanged("accounts", { auth_error: message }, "id = ?", [id]));
}

function clearAuthError(id) {
  transaction(() => {
    if (id) run("UPDATE accounts SET auth_error = NULL WHERE id = ? AND auth_error IS NOT NULL", [id]);
    else run("UPDATE accounts SET auth_error = NULL WHERE auth_error IS NOT NULL");
  });
}

function removeAccount(id) {
  transaction(() => {
    module.exports.timeline.removeAccount(id);
    forgetIds(all("SELECT id FROM messages WHERE account_id = ?", [id]));
    run("DELETE FROM messages WHERE account_id = ?", [id]);
    run("DELETE FROM mail_folder_counts WHERE account_id = ?", [id]);
    run("DELETE FROM folders WHERE account_id = ?", [id]);
    run("DELETE FROM snooze WHERE account_id = ?", [id]);
    run("DELETE FROM signature_domains WHERE account_id = ?", [id]);
    run("DELETE FROM signatures WHERE account_id = ?", [id]);
    run("DELETE FROM mail_templates WHERE account_id = ?", [id]);
    run("DELETE FROM scheduled_sends WHERE account_id = ?", [id]);
    run("DELETE FROM inbox_rules WHERE account_id = ?", [id]);
    run("DELETE FROM mail_actions WHERE account_id = ?", [id]);
    for (const table of ["gmail_messages", "gmail_aliases", "gmail_sync", "mail_notification_state", "gmail_dispositions", "imap_dispositions", "sent_followups", "personal_followups", "sent_followup_history", "reader_private_checklist"]) run(`DELETE FROM ${table} WHERE account_id = ?`, [id]);
    run("DELETE FROM accounts WHERE id = ?", [id]);
  });
}

function replaceFolders(accountId, folders, delimiter) {
  transaction(() => {
    assertAccountPresent(accountId);
    if (delimiter) updateChanged("accounts", { delimiter }, "id = ?", [accountId]);
    const existing = new Set(all("SELECT path FROM folders WHERE account_id = ?", [accountId]).map((row) => row.path));
    const next = new Set(folders.map((folder) => folder.path));
    for (const folder of folders) {
      if (existing.has(folder.path)) {
        updateChanged("folders", { name: folder.name, well_known: folder.wellKnown, ...(folder.providerId ? { provider_id: folder.providerId } : {}) },
          "account_id = ? AND path = ?", [accountId, folder.path]);
      } else {
        run(
          `INSERT INTO folders (account_id, path, name, well_known, uid_validity, unread, total, synced_at, provider_id)
           VALUES (?, ?, ?, ?, NULL, 0, 0, NULL, ?)`,
          [accountId, folder.path, folder.name, folder.wellKnown, folder.providerId || null]
        );
      }
    }
    for (const pathName of existing) {
      if (next.has(pathName)) continue;
      if (accountById(accountId)?.mail_transport === "gmail_api") {
        updateChanged("folders", { provider_id: null }, "account_id = ? AND path = ?", [accountId, pathName]);
        continue; // old cached folders remain readable until their identity is reconciled
      }
      forgetIds(all("SELECT id FROM messages WHERE account_id = ? AND folder_path = ?", [accountId, pathName]));
      run("DELETE FROM messages WHERE account_id = ? AND folder_path = ?", [accountId, pathName]);
      run("DELETE FROM folders WHERE account_id = ? AND path = ?", [accountId, pathName]);
    }
  });
}

function foldersFor(accountId) {
  return all("SELECT * FROM folders WHERE account_id = ? ORDER BY path ASC", [accountId]).map(withObservedSync);
}

function folderByPath(accountId, folderPath) {
  return withObservedSync(get("SELECT * FROM folders WHERE account_id = ? AND path = ?", [accountId, folderPath]));
}

function withObservedSync(row) {
  if (!row) return row;
  const seen = observedSync.get(JSON.stringify([row.account_id, row.path, row.uid_validity]));
  return seen ? { ...row, synced_at: Math.max(row.synced_at || 0, seen) } : row;
}

function folderByWellKnown(accountId, wellKnown) {
  return withObservedSync(get(
    "SELECT * FROM folders WHERE account_id = ? AND well_known = ? ORDER BY path ASC LIMIT 1",
    [accountId, wellKnown]
  ));
}

function primaryMailboxes() {
  if (!db) return [];
  return primaryFolderLib.primaryMailboxes(listAccountRows(), (account) => foldersFor(account.id));
}

function mailboxPairs(list) {
  if (!Array.isArray(list)) return [];
  const out = [];
  const seen = new Set();
  for (const box of list) {
    if (!box || typeof box !== "object") continue;
    const accountId = String(box.accountId || box.account_id || "");
    const path = box.path == null ? "" : String(box.path);
    if (!accountId || !path) continue;
    const key = JSON.stringify([accountId, path]);
    if (seen.has(key)) continue;
    seen.add(key);
    out.push({ accountId, path });
  }
  return out;
}

function applyPrimaryScope(next, boxes) {
  // This view is inbox-like: snoozed threads stay hidden here.
  // Opening that account's All Mail folder still lists them.
  next.excludeSnoozed = true;
  if (!boxes.length) {
    next.mailboxes = [];
    next.folderPaths = ["__missing__"];
    return next;
  }
  next.mailboxes = boxes;
  return next;
}

function pathsForKey(accountId, folderKey) {
  const well = {
    inbox: "inbox",
    drafts: "drafts",
    sent: "sentitems",
    trash: "deleteditems",
    archive: "archive",
    spam: "junkemail",
    all: "all",
  }[folderKey];
  if (!well) return [];
  const sql = accountId
    ? "SELECT account_id, path FROM folders WHERE well_known = ? AND account_id = ?"
    : "SELECT account_id, path FROM folders WHERE well_known = ?";
  const params = accountId ? [well, accountId] : [well];
  return all(sql, params);
}

function newMessageId() {
  return `m-${Date.now().toString(36)}-${Math.random().toString(16).slice(2, 10)}`;
}

function newInboxRuleId() {
  return `rule-${Date.now().toString(36)}-${Math.random().toString(16).slice(2, 10)}`;
}

function decodeInboxRule(row) {
  if (!row) return null;
  let match = {};
  let actions = {};
  try {
    match = JSON.parse(row.match_json || "{}");
    actions = JSON.parse(row.actions_json || "{}");
  } catch {
    return null;
  }
  if (!match || typeof match !== "object" || !actions || typeof actions !== "object") return null;
  const labels = Array.isArray(actions.addLabelIds) ? actions.addLabelIds.map((item) => String(item || "")).filter(Boolean) : [];
  return {
    id: row.id,
    name: row.name || "",
    enabled: row.enabled === 1,
    editable: true,
    unsupported: "",
    sequence: Number(row.position) || 0,
    sinceUid: Number(row.since_uid) || 0,
    position: Number(row.position) || 0,
    match: {
      from: String(match.from || ""),
      to: String(match.to || ""),
      subject: String(match.subject || ""),
      text: String(match.text || ""),
      hasAttachment: match.hasAttachment === true ? true : match.hasAttachment === false ? false : null,
    },
    actions: {
      markRead: actions.markRead === true,
      star: actions.star === true,
      archive: actions.archive === true,
      trash: actions.trash === true,
      moveToId: String(actions.moveToId || ""),
      addLabelIds: labels,
      stopProcessing: actions.stopProcessing !== false,
    },
  };
}

function listInboxRules(accountId) {
  return all(
    "SELECT * FROM inbox_rules WHERE account_id = ? ORDER BY position ASC, id ASC",
    [accountId]
  ).map(decodeInboxRule).filter(Boolean);
}

function inboxRuleById(accountId, id) {
  if (!accountId || !id) return null;
  return decodeInboxRule(get(
    "SELECT * FROM inbox_rules WHERE account_id = ? AND id = ?",
    [accountId, id]
  ));
}

function countInboxRules(accountId) {
  const row = get("SELECT COUNT(*) AS n FROM inbox_rules WHERE account_id = ?", [accountId]);
  return row ? Number(row.n) || 0 : 0;
}

function nextInboxRulePosition(accountId) {
  const row = get("SELECT COALESCE(MAX(position), 0) AS n FROM inbox_rules WHERE account_id = ?", [accountId]);
  return (row ? Number(row.n) || 0 : 0) + 1;
}

function saveInboxRule(accountId, rule) {
  const existing = get(
    "SELECT since_uid, position FROM inbox_rules WHERE account_id = ? AND id = ?",
    [accountId, rule.id]
  );
  const inbox = folderByWellKnown(accountId, "inbox");
  const sinceUid = existing ? Number(existing.since_uid) || 0 : (inbox ? Number(inbox.uid_cursor) || 0 : 0);
  const position = existing ? Number(existing.position) || 0 : nextInboxRulePosition(accountId);
  const now = new Date().toISOString();
  const matchJson = JSON.stringify(rule.match || {});
  const actionsJson = JSON.stringify(rule.actions || {});
  transaction(() => {
    if (existing) {
      run(
        `UPDATE inbox_rules
         SET name = ?, enabled = ?, match_json = ?, actions_json = ?, updated_at = ?
         WHERE account_id = ? AND id = ?`,
        [rule.name || "", rule.enabled ? 1 : 0, matchJson, actionsJson, now, accountId, rule.id]
      );
    } else {
      run(
        `INSERT INTO inbox_rules (
          account_id, id, name, enabled, match_json, actions_json, since_uid, position, updated_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`,
        [accountId, rule.id, rule.name || "", rule.enabled ? 1 : 0, matchJson, actionsJson, sinceUid, position, now]
      );
    }
  });
  return inboxRuleById(accountId, rule.id);
}

function deleteInboxRule(accountId, id) {
  if (!inboxRuleById(accountId, id)) return false;
  transaction(() => run("DELETE FROM inbox_rules WHERE account_id = ? AND id = ?", [accountId, id]));
  return true;
}

function resetInboxRuleWatermarks(accountId) {
  transaction(() => run("UPDATE inbox_rules SET since_uid = 0 WHERE account_id = ?", [accountId]));
}

function horizonWrite(report) {
  if (!report || !Object.prototype.hasOwnProperty.call(report, "horizonDays")) {
    return { touch: 0, value: null };
  }
  if (report.horizonDays == null || report.horizonDays === "") return { touch: 1, value: null };
  const days = Number(report.horizonDays);
  if (!Number.isFinite(days)) return { touch: 1, value: null };
  return { touch: 1, value: days };
}

// Local full-text index for synced mail. Subject, from, and body are tokenized
// into message_fts (not an FTS5 table). The list filter stays a separate
// in-memory match and does not read this index.
const SEARCH_INDEX_VERSION = "1";
const SEARCH_BODY_CAP = 200000;
const SEARCH_TERM_CAP = 4000;
const SEARCH_QUERY_CAP = 16;
const SEARCH_RESULT_CAP = 100;
const SEARCH_SCOPE_PROBE = 2048;
const SEARCH_ACCOUNT_PROBE = 8192;
const SEARCH_ACCOUNT_TERM_PROBE = 65536;
const INDEXED_PATCH = new Set(["subject", "from_addr", "text_body", "html_body", "snippet"]);

function safePoint(code) {
  if (!Number.isFinite(code) || code < 0 || code > 0x10FFFF || (code >= 0xD800 && code <= 0xDFFF)) return " ";
  return String.fromCodePoint(code);
}

function htmlToText(html) {
  return String(html || "")
    .replace(/<script[\s\S]*?<\/script>/gi, " ")
    .replace(/<style[\s\S]*?<\/style>/gi, " ")
    .replace(/<[^>]+>/g, " ")
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/&quot;/gi, "\"")
    .replace(/&#(\d+);/g, (_match, n) => safePoint(Number(n)))
    .replace(/&#x([0-9a-f]+);/gi, (_match, n) => safePoint(parseInt(n, 16)));
}

function squash(value) {
  return String(value || "").replace(/\s+/g, " ").trim().slice(0, SEARCH_BODY_CAP);
}

function plainBody(row) {
  const text = squash(row.text_body);
  if (text) return text;
  const html = squash(htmlToText(row.html_body));
  if (html) return html;
  return squash(row.snippet);
}

function foldTerm(value) {
  return String(value || "").normalize("NFKC").toLowerCase().normalize("NFD").replace(/\p{M}+/gu, "");
}

function tokenize(value) {
  const found = foldTerm(value).match(/[\p{L}\p{N}]+/gu) || [];
  const terms = [];
  const seen = new Set();
  for (const term of found) {
    if (!term || term.length > 80) continue;
    if (seen.has(term)) continue;
    seen.add(term);
    terms.push(term);
    if (terms.length >= SEARCH_TERM_CAP) break;
  }
  return terms;
}

function termUpper(term) {
  const chars = Array.from(term);
  for (let i = chars.length - 1; i >= 0; i -= 1) {
    const code = chars[i].codePointAt(0);
    if (code < 0x10FFFD) {
      chars[i] = String.fromCodePoint(code + 1);
      return chars.slice(0, i + 1).join("");
    }
  }
  return `${term}\u{10FFFD}`;
}

const searchGraphemes = new Intl.Segmenter();
const SEARCH_PREVIEW_LENGTH = 144;

function searchExcerpt(text, tokenPattern) {
  const ascii = !/[^\x00-\x7f]/.test(text);
  const folded = ascii ? text.toLowerCase() : foldTerm(text);
  const matches = new RegExp(String.raw`(?:${tokenPattern})[\p{L}\p{N}]*`, "gu");
  for (const match of folded.matchAll(matches)) {
    const before = folded.slice(Math.max(0, match.index - 2), match.index);
    if (match[0].length > 80 || /[\p{L}\p{N}]$/u.test(before)) continue;
    // Find the anchor in the original text. Folding can expand a ligature,
    // remove accents or change case, so folded offsets are not source offsets.
    const segments = searchGraphemes.segment(text);
    let anchor = match.index;
    if (!ascii) {
      let offset = 0;
      for (let start = 0; start < text.length;) {
        // Count complete graphemes in chunks. Only the chunk containing the
        // anchor needs individual grapheme offsets.
        const end = segments.containing(Math.min(start + 1023, text.length - 1));
        const next = end.index + end.segment.length;
        const chunk = text.slice(start, next);
        const length = foldTerm(chunk).length;
        if (offset + length > match.index) {
          for (const { segment, index } of searchGraphemes.segment(chunk)) {
            offset += foldTerm(segment).length;
            if (offset > match.index) { anchor = start + index; break; }
          }
          break;
        }
        offset += length;
        start = next;
      }
      if (offset <= match.index) return "";
    }
    // Put the hit near the start so it is visible in a narrow result row.
    const start = Math.max(0, anchor - 12);
    const end = Math.min(text.length, start + SEARCH_PREVIEW_LENGTH);
    const first = segments.containing(start);
    const last = segments.containing(end - 1);
    // Trim at grapheme boundaries without exceeding the output budget.
    const left = first.index === start ? start : first.index + first.segment.length;
    const right = last.index + last.segment.length === end ? end : last.index;
    if (left >= right || anchor < left || anchor >= right) return "";
    const excerpt = text.slice(left, right).replace(/\s+/g, " ").trim();
    return (left ? "…" : "") + excerpt + (right < text.length ? "…" : "");
  }
  return "";
}

function addSearchPreviews(rows, terms) {
  if (!rows.length) return rows;
  const ids = rows.map(row => row.id);
  const tokenPattern = terms.map(({ token }) => token.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|");
  // Probe postings only by IDs from the ordered, limited result page.
  const matches = all(`WITH fields AS (
    SELECT message_id, MAX(CASE field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight
    FROM message_fts WHERE message_id IN (${ids.map(() => "?").join(", ")})
      AND (${terms.map(() => "(term >= ? AND term < ?)").join(" OR ")})
    GROUP BY message_id
  )
  SELECT d.message_id, CASE f.weight WHEN 6 THEN 'subject' WHEN 4 THEN 'sender' ELSE 'body' END AS field,
    morrow_search_excerpt(CASE f.weight WHEN 6 THEN d.subject WHEN 4 THEN d.sender ELSE d.body END, ?) AS excerpt
  FROM fields f JOIN message_fts_doc d ON d.message_id = f.message_id`,
  [...ids, ...terms.flatMap(({ token, upper }) => [token, upper]), tokenPattern]);
  const previews = new Map(matches.map(match => [match.message_id, match]));
  for (const row of rows) {
    const preview = previews.get(row.id);
    if (preview?.excerpt) row.searchPreview = { field: preview.field, text: preview.excerpt };
  }
  return rows;
}

function forgetIndex(messageId) {
  if (!messageId) return;
  run("DELETE FROM message_fts WHERE message_id = ?", [messageId]);
  run("DELETE FROM message_fts_doc WHERE message_id = ?", [messageId]);
}

function forgetIds(rows) {
  for (const row of rows) forgetIndex(row.id);
}

function indexText(messageId) {
  return perf.sync("db.index", () => indexMessageText(messageId));
}

function indexMessageText(messageId) {
  forgetIndex(messageId);
  const row = get(
    "SELECT id, subject, from_addr, text_body, html_body, snippet FROM messages WHERE id = ?",
    [messageId]
  );
  if (!row) return;
  const subject = row.subject || "";
  const sender = row.from_addr || "";
  const body = plainBody(row);
  run(
    "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?, ?, ?, ?)",
    [messageId, subject, sender, body]
  );
  const sql = "INSERT INTO message_fts (term, message_id, field) VALUES (?, ?, ?)";
  const stmt = db.prepare(sql);
  try {
    const fields = [
      ["subject", subject],
      ["sender", sender],
      ["body", body],
    ];
    for (const [field, text] of fields) {
      for (const term of tokenize(text)) {
        const params = [term, messageId, field];
        stmt.run(params);
        recordWrite(sql, params);
      }
    }
  } finally {
    stmt.free();
  }
}

function ensureSearchSchema() {
  run(`CREATE TABLE IF NOT EXISTS message_fts_meta (
    meta_key TEXT PRIMARY KEY,
    meta_value TEXT NOT NULL
  )`);
  run(`CREATE TABLE IF NOT EXISTS message_fts_doc (
    message_id TEXT PRIMARY KEY,
    subject TEXT NOT NULL,
    sender TEXT NOT NULL,
    body TEXT NOT NULL
  )`);
  run(`CREATE TABLE IF NOT EXISTS message_fts (
    term TEXT NOT NULL,
    message_id TEXT NOT NULL,
    field TEXT NOT NULL,
    PRIMARY KEY (term, message_id, field)
  )`);
  run("CREATE INDEX IF NOT EXISTS message_fts_message ON message_fts(message_id)");
}

const INDEX_BATCH_IDS = 64;
const INDEX_SLICE_MS = 8;

function indexMeta(key) {
  return get("SELECT meta_value AS value FROM message_fts_meta WHERE meta_key = ?", [key])?.value;
}

function saveIndexMeta(key, value) {
  run("INSERT OR REPLACE INTO message_fts_meta (meta_key, meta_value) VALUES (?, ?)", [key, value]);
}

function indexDocumentsMatch() {
  return !get(`SELECT 1 AS missing FROM messages m WHERE NOT EXISTS (
    SELECT 1 FROM message_fts_doc d WHERE d.message_id = m.id) LIMIT 1`)
    && !get(`SELECT 1 AS orphan FROM message_fts_doc d WHERE NOT EXISTS (
      SELECT 1 FROM messages m WHERE m.id = d.message_id) LIMIT 1`);
}

function indexResume(total) {
  try {
    const saved = JSON.parse(indexMeta("rebuild"));
    if (!saved || saved.target !== SEARCH_INDEX_VERSION || saved.generation !== storage.generation
        || saved.total !== total || !["messages", "orphan-docs", "orphan-terms"].includes(saved.stage)
        || !(saved.cursor === null || typeof saved.cursor === "string")
        || !(saved.orphanCursor === null || typeof saved.orphanCursor === "string")
        || !Number.isSafeInteger(saved.completed) || saved.completed < 0 || saved.completed > total) return null;
    const prefix = saved.cursor == null ? 0 : get("SELECT COUNT(*) AS n FROM messages WHERE id <= ?", [saved.cursor]).n;
    if (prefix !== saved.completed || (saved.stage !== "messages" && prefix !== total)) return null;
    if (saved.cursor != null && get(`SELECT 1 AS missing FROM messages m WHERE id <= ? AND NOT EXISTS (
      SELECT 1 FROM message_fts_doc d WHERE d.message_id = m.id) LIMIT 1`, [saved.cursor])) return null;
    return saved;
  } catch { return null; }
}

async function ensureSearchIndex(operation) {
  assertOpening(operation);
  const total = internal(() => get("SELECT COUNT(*) AS n FROM messages").n);
  const current = internal(() => indexMeta("version") === SEARCH_INDEX_VERSION && indexMeta("rebuild") == null && indexDocumentsMatch());
  if (current) return;
  const resumed = internal(() => indexResume(total));
  let state = resumed || { target: SEARCH_INDEX_VERSION, generation: storage.generation, total,
    completed: 0, cursor: null, orphanCursor: null, stage: "messages" };
  internal(() => transaction(() => {
    // Old app versions also see an unfinished index as requiring repair.
    saveIndexMeta("version", "building:" + SEARCH_INDEX_VERSION);
    saveIndexMeta("rebuild", JSON.stringify(state));
  }));
  reportIndex({ phase: "building", completed: state.completed, total, resumed: !!resumed });
  await new Promise(resolve => setImmediate(resolve));
  while (true) {
    assertOpening(operation);
    const next = { ...state };
    internal(() => transaction(() => {
      const began = performance.now();
      if (state.stage === "messages") {
        const rows = all(`SELECT id FROM messages ${state.cursor == null ? "" : "WHERE id > ?"}
          ORDER BY id LIMIT ?`, [...(state.cursor == null ? [] : [state.cursor]), INDEX_BATCH_IDS]);
        for (const row of rows) {
          indexText(row.id);
          next.cursor = row.id;
          next.completed++;
          if (performance.now() - began >= INDEX_SLICE_MS) break;
        }
        if (!rows.length) next.stage = "orphan-docs";
      } else {
        const table = state.stage === "orphan-docs" ? "message_fts_doc" : "message_fts";
        const rows = all(`SELECT DISTINCT f.message_id AS id FROM ${table} f
          WHERE ${state.orphanCursor == null ? "" : "f.message_id > ? AND"} NOT EXISTS (
            SELECT 1 FROM messages m WHERE m.id = f.message_id) ORDER BY f.message_id LIMIT ?`,
        [...(state.orphanCursor == null ? [] : [state.orphanCursor]), INDEX_BATCH_IDS]);
        for (const row of rows) {
          forgetIndex(row.id); next.orphanCursor = row.id;
          if (performance.now() - began >= INDEX_SLICE_MS) break;
        }
        if (!rows.length) {
          next.stage = state.stage === "orphan-docs" ? "orphan-terms" : "complete";
          next.orphanCursor = null;
        }
      }
      if (next.stage === "complete") {
        if (next.completed !== total || !indexDocumentsMatch()
            || get("SELECT 1 AS orphan FROM message_fts f WHERE NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = f.message_id) LIMIT 1")) {
          throw new Error("The rebuilt local search index could not be verified.");
        }
        saveIndexMeta("version", SEARCH_INDEX_VERSION);
        run("DELETE FROM message_fts_meta WHERE meta_key = 'rebuild'");
      } else saveIndexMeta("rebuild", JSON.stringify(next));
    }));
    state = next;
    reportIndex({ phase: state.stage === "complete" ? "ready" : "building", completed: state.completed, total, resumed: !!resumed });
    assertOpening(operation);
    if (state.stage === "complete") return;
    await new Promise(resolve => setImmediate(resolve));
  }
}

function indexedContentChanged(id, values) {
  const entries = Object.entries(values);
  return !!get(`SELECT 1 AS changed FROM messages WHERE id = ? AND (
    ${entries.map(([name]) => `${name} IS NOT ?`).join(" OR ")}
    OR NOT EXISTS (SELECT 1 FROM message_fts_doc WHERE message_id = ?))`,
  [id, ...entries.map(([,value]) => value), id]);
}

function searchResultLimit(value) {
  const n = Number(value);
  if (!Number.isFinite(n)) return SEARCH_RESULT_CAP;
  return Math.min(Math.max(Math.trunc(n), 1), SEARCH_RESULT_CAP);
}

function inspectSearchTokens(value) {
  const found = foldTerm(value).match(/[\p{L}\p{N}]+/gu) || [];
  let overlong = 0;
  const tokens = [];
  const seen = new Set();
  for (const term of found) {
    if (!term) continue;
    if (term.length > 80) {
      overlong += 1;
      continue;
    }
    if (seen.has(term)) continue;
    seen.add(term);
    tokens.push(term);
  }
  return { tokens, overlong };
}

function searchMessages(options, { headersOnly = false, timelineLimit = false, includeSearchPreview = false } = {}) {
  return perf.sync("db.search", () => searchMessageRows(options, { headersOnly, timelineLimit, includeSearchPreview }));
}

function searchMessageRows(options, { headersOnly, timelineLimit, includeSearchPreview }) {
  if (!db) return [];
  const query = options || {};
  if (query.accountRequired && !query.accountId) return [];
  let tokens;
  if (Array.isArray(query.tokens)) {
    tokens = [];
    for (const term of query.tokens) {
      if (typeof term !== "string" || !term || term.length > 80) continue;
      tokens.push(term);
      if (tokens.length >= SEARCH_QUERY_CAP) break;
    }
  } else {
    tokens = tokenize(query.query).slice(0, SEARCH_QUERY_CAP);
  }
  if (!tokens.length) return [];
  // Bounded probes choose access paths, never truncate matching candidates.
  // Put a selective term first even when it appears last in the user's query.
  const terms = tokens.map((token, index) => {
    const upper = termUpper(token);
    const size = get(`SELECT COUNT(*) AS n FROM
      (SELECT 1 FROM message_fts WHERE term >= ? AND term < ? LIMIT ?)`, [token, upper, SEARCH_SCOPE_PROBE + 1]).n;
    return { token, upper, size, index };
  }).sort((a, b) => a.size - b.size || a.index - b.index);
  const accountSize = query.accountId ? get(`SELECT COUNT(*) AS n FROM
    (SELECT 1 FROM messages WHERE account_id = ? LIMIT ?)`, [query.accountId, SEARCH_ACCOUNT_PROBE + 1]).n : Infinity;
  const params = [];
  const weightColumn = query.sortBy ? "" : ", MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight";
  const seed = terms[0];
  let accountFirst = accountSize < seed.size;
  if (!accountFirst && accountSize <= SEARCH_ACCOUNT_PROBE && seed.size > SEARCH_SCOPE_PROBE) {
    // A saturated probe is an unknown cardinality, not a count of 2,049.
    // Refine only for a bounded small account: avoid global common-term work
    // for a 5k account, without forcing a 95k account through message postings.
    // Eight covering postings per account row is a conservative access heuristic,
    // not a result cap or a native-device latency threshold.
    const threshold = Math.min(SEARCH_ACCOUNT_TERM_PROBE, accountSize * 8);
    const postings = get(`SELECT COUNT(*) AS n FROM
      (SELECT 1 FROM message_fts WHERE term >= ? AND term < ? LIMIT ?)`, [seed.token, seed.upper, threshold + 1]).n;
    accountFirst = postings > threshold;
  }
  const dates = dateConditions(dateBounds(query), "scoped.date_iso", "scoped.date_source");
  const seedFrom = !query.accountId && !query.folderId && !dates.clauses.length ? "message_fts f" : accountFirst
    ? "messages scoped CROSS JOIN message_fts f ON f.message_id = scoped.id"
    : "message_fts f CROSS JOIN messages scoped ON scoped.id = f.message_id";
  params.push(seed.token, seed.upper);
  if (query.accountId) params.push(query.accountId);
  if (query.folderId) params.push(query.folderId);
  params.push(...dates.params);
  const ctes = [`search_seed AS MATERIALIZED (SELECT f.message_id${weightColumn}
    FROM ${seedFrom} WHERE f.term >= ? AND f.term < ? ${query.accountId ? "AND scoped.account_id = ?" : ""}
    ${query.folderId ? "AND scoped.folder_path = ?" : ""}
    ${dates.clauses.map(clause => "AND " + clause).join(" ")}
    GROUP BY f.message_id)`];
  const joins = [];
  terms.slice(1).forEach((term, index) => {
    // Small seeds constrain the other terms before grouping. Broad terms keep
    // their covering term-range access rather than walking every account row.
    const candidateFirst = accountFirst || seed.size <= SEARCH_SCOPE_PROBE;
    const from = candidateFirst
      ? "search_seed s CROSS JOIN message_fts f ON f.message_id = s.message_id"
      : "message_fts f";
    ctes.push(`search_term_${index + 1} AS MATERIALIZED (SELECT f.message_id${weightColumn}
      FROM ${from} WHERE f.term >= ? AND f.term < ? GROUP BY f.message_id)`);
    params.push(term.token, term.upper);
    joins.push(`CROSS JOIN search_term_${index + 1} t${index + 1} ON t${index + 1}.message_id = t0.message_id`);
  });
  const rank = tokens.map((_token, index) => `t${index}.weight`).join(" + ");
  const clauses = [];
  if (query.accountId) {
    clauses.push("m.account_id = ?");
    params.push(query.accountId);
  }
  if (query.filterToMe === true) clauses.push(toMeClause());
  const where = clauses.length ? `WHERE ${clauses.join(" AND ")}` : "";
  const sort = messageSort(query.sortBy ? query : {});
  const rankColumn = query.sortBy ? "" : `, (${rank}) AS relevance`;
  const innerOrder = (query.sortBy ? "" : "relevance DESC, ") + pageKeyOrder(sort);
  const outerOrder = (query.sortBy ? "" : "page.relevance DESC, ") + pageKeyOrder(sort, "page");
  params.push(timelineLimit ? 1001 : searchResultLimit(query.limit));
  // Limit the materialized ordering keys before reading the wide result rows.
  const rows = all(
    `WITH ${ctes.join(",\n")},
     search_page AS MATERIALIZED (
       SELECT m.id AS message_key, ${sort.expression} AS sort_key${rankColumn} FROM search_seed t0
       ${joins.join("\n")}
       CROSS JOIN messages m ON m.id = t0.message_id
       CROSS JOIN accounts connected ON connected.id = m.account_id
       ${where}
       ORDER BY ${innerOrder} LIMIT ?
     )
     SELECT ${headersOnly ? metadataColumns("m") : "m.*"}
     FROM search_page page CROSS JOIN messages m ON m.id = page.message_key
     ORDER BY ${outerOrder}`,
    params
  );
  return headersOnly && !timelineLimit && includeSearchPreview ? addSearchPreviews(rows, terms) : rows;
}

function localOutgoingAttachments(json) {
  let stored;
  try { stored = JSON.parse(json || "[]"); } catch { return null; }
  if (!Array.isArray(stored)) return null;
  const local = stored.filter((item) => item && typeof item.storageUrl === "string" && item.storageUrl.startsWith("local:"));
  return local.length ? local : null;
}

function retainedFollowupHeaders(row, incoming) {
  let previous;
  try { previous = JSON.parse(row.recipient_headers_json || "{}") || {}; } catch { return {}; }
  if (!(previous.followupUnprovenAdoption || (!(row.uid > 0) && previous.followupConfirmedRecipient))) return {};
  return { recipientHeaders: { ...incoming.recipientHeaders, followupUnprovenAdoption: true } };
}

function applyFolderSync(accountId, folderPath, report, budget = null) {
  if (report.gmail) {
    for (const message of report.messages) applyGmailMessage(accountId, [folderPath], message);
    return true;
  }
  let flagsChanged = false;
  const result = transaction(() => {
    assertAccountPresent(accountId);
    const before = changeStamp();
    const previous = get(
      "SELECT uid_validity, well_known FROM folders WHERE account_id = ? AND path = ?",
      [accountId, folderPath]
    );
    if (previous && previous.uid_validity && report.validity && previous.uid_validity !== report.validity) {
      run("DELETE FROM imap_dispositions WHERE account_id = ? AND folder_path = ?", [accountId, folderPath]);
      forgetIds(all("SELECT id FROM messages WHERE account_id = ? AND folder_path = ? AND uid > 0 AND draft_pending = 0", [accountId, folderPath]));
      run("DELETE FROM messages WHERE account_id = ? AND folder_path = ? AND uid > 0 AND draft_pending = 0", [accountId, folderPath]);
      run("UPDATE messages SET uid = 0, uid_validity = 0 WHERE account_id = ? AND folder_path = ? AND draft_pending = 1", [accountId, folderPath]);
      run(
        "UPDATE folders SET uid_cursor = 0, window_done = 0, sync_horizon_days = NULL WHERE account_id = ? AND path = ?",
        [accountId, folderPath]
      );
    }
    if (Array.isArray(report.uids) && !report.keepOthers && !report.pruned) {
      const stored = missingFolderRows(accountId, folderPath, report);
      for (const row of stored) {
        // uid <= 0 is a local-only copy (a send or draft not yet given a server uid).
        if (messageHeld(row.id)) continue;
        forgetIndex(row.id);
        run("DELETE FROM messages WHERE id = ?", [row.id]);
      }
    }
    const began = performance.now();
    for (let message of report.messages) {
      if (budget) {
        if (budget.processed && performance.now() - began >= SYNC_SLICE_MS) break;
        const bytes = Buffer.byteLength(message.textBody || "") + Buffer.byteLength(message.htmlBody || "");
        if (budget.processed && budget.bytes + bytes > SYNC_BODY_BYTES) break;
        budget.processed++; budget.bytes += bytes;
      }
      let found = get(
        `SELECT id, draft_pending, dsn_redraft_json FROM messages
         WHERE account_id = ? AND folder_path = ? AND uid = ? AND uid_validity = ?`,
        [accountId, folderPath, message.uid, report.validity]
      );
      if (!found && message.rfcMessageId) {
        const candidates = all(
          `SELECT id, dsn_redraft_json FROM messages
           WHERE account_id = ? AND folder_path = ? AND rfc_message_id = ? AND uid <= 0 AND draft_pending = 0`,
          [accountId, folderPath, message.rfcMessageId]
        );
        if (candidates.length === 1) found = candidates[0];
      }
      // An old server revision cannot overwrite an unuploaded local edit.
      if (found?.draft_pending) continue;
      if (found && !message.bodyComplete) {
        const priorBody = get(`SELECT uid, uid_validity, body_complete, html_body, text_body, snippet, body_warning, decoding_json,
          dsn_redraft_json, rfc_message_id, subject, from_addr, date_iso, to_json, cc_json, bcc_json, recipient_headers_json FROM messages WHERE id = ?`, [found.id]);
        if (priorBody?.body_complete === 1) message = { ...message, htmlBody: priorBody.html_body, textBody: priorBody.text_body,
          snippet: priorBody.snippet, bodyComplete: true, bodyWarning: priorBody.body_warning, decoding: require("./mime-decoding").parse(priorBody.decoding_json),
          ...retainedFollowupHeaders(priorBody, message),
          ...(priorBody.uid === message.uid && priorBody.uid_validity === report.validity ? { dsnRedraft: dsnForRetainedBody(priorBody, message) } : {}) };
      }
      const id = found ? found.id : (message.id || newMessageId());
      let unreadBit = message.unread ? 1 : 0;
      let starredBit = message.starred ? 1 : 0;
      if (found && messageHeld(found.id)) {
        const existing = get("SELECT unread, starred FROM messages WHERE id = ?", [found.id]);
        if (existing) {
          unreadBit = existing.unread;
          starredBit = existing.starred;
        }
      }
      let attachmentRows = Array.isArray(message.attachments) ? message.attachments : [];
      let attachmentBit = message.hasAttachments ? 1 : 0;
      if (found) {
        const prior = get("SELECT is_draft, attachments_json FROM messages WHERE id = ?", [found.id]);
        const kept = prior && Number(prior.is_draft) === 1 ? localOutgoingAttachments(prior.attachments_json) : null;
        if (kept) {
          attachmentRows = kept;
          attachmentBit = Number(hasOutgoingFileAttachments(kept));
        }
      }
      const fields = [
        message.threadId || null, message.rfcMessageId || null, message.inReplyTo || null,
        message.subject || "", message.snippet || "",
        message.from || "", JSON.stringify(message.to || []), JSON.stringify(message.cc || []),
        JSON.stringify(message.bcc || []), message.date || null, Number(message.listSortTs) || 0,
        unreadBit, starredBit, message.isDraft ? 1 : 0,
        attachmentBit, message.htmlBody || null, message.textBody || null,
        JSON.stringify(attachmentRows), message.bodyComplete ? 1 : 0,
        JSON.stringify(message.recipientHeaders || {}),
        typeof message.fromDisplayName === "string" ? message.fromDisplayName : null,
        senderHeader.bareAddress(message.fromAddress) || senderHeader.bareAddress(message.from) || null,
      ];
      const reindex = !found || indexedContentChanged(id, { subject: message.subject || "", from_addr: message.from || "",
        text_body: message.textBody || null, html_body: message.htmlBody || null, snippet: message.snippet || "" });
      if (found) {
        run(
          `UPDATE messages SET
            uid = ?, uid_validity = ?,
            thread_id = ?, rfc_message_id = ?, in_reply_to = ?, subject = ?, snippet = ?,
            from_addr = ?, to_json = ?, cc_json = ?, bcc_json = ?, date_iso = ?, list_sort_ts = ?,
            unread = ?, starred = ?, is_draft = ?, has_attachments = ?, html_body = ?, text_body = ?,
            attachments_json = ?, body_complete = ?, recipient_headers_json = ?, from_display_name = ?, from_address = ?
          WHERE id = ?`,
          [message.uid, report.validity, ...fields, id]
        );
      } else {
        run(
          `INSERT INTO messages (
            id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to,
            subject, snippet, from_addr, to_json, cc_json, bcc_json, date_iso, list_sort_ts,
            unread, starred, is_draft, has_attachments, html_body, text_body, attachments_json, body_complete, recipient_headers_json, from_display_name, from_address
          ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
          [
            id, accountId, folderPath, message.uid, report.validity,
            ...fields,
          ]
        );
      }
      if (reindex) indexText(id);
      imapDispositions.refresh(id, message);
      updateChanged("messages", { body_warning: message.bodyWarning || null }, "id = ?", [id]);
      updateChanged("messages", { decoding_json: require("./mime-decoding").serialize(message.decoding) }, "id = ?", [id]);
      const redraft = dsn.forFolder(message.dsnRedraft, previous?.well_known);
      if (redraft || found?.dsn_redraft_json) updateChanged("messages", { dsn_redraft_json: redraft }, "id = ?", [id]);
      updateChanged("messages", { date_source: message.dateSource || null }, "id = ?", [id]);
      if (message.listUnsubscribe != null) {
        updateChanged("messages", { list_unsubscribe_json: JSON.stringify(message.listUnsubscribe) }, "id = ?", [id]);
      }
    }
    for (const flags of Array.isArray(report.flags) ? report.flags : []) {
      const row = get("SELECT id FROM messages WHERE account_id = ? AND folder_path = ? AND uid = ? AND uid_validity = ?",
        [accountId, folderPath, Number(flags.uid), report.validity]);
      if (!row || messageHeld(row.id)) continue;
      const patch = {};
      if (typeof flags.unread === "boolean" && !flagHeld(row.id, "read")) patch.unread = flags.unread ? 1 : 0;
      if (typeof flags.starred === "boolean" && !flagHeld(row.id, "star")) patch.starred = flags.starred ? 1 : 0;
      if (updateChanged("messages", patch, "id = ?", [row.id])) flagsChanged = true;
      if (imapDispositions.refresh(row.id, flags)) flagsChanged = true;
    }
    const cursor = report.uidCursor == null ? null : Number(report.uidCursor);
    const done = report.windowDone === true ? 1 : (report.windowDone === false ? 0 : null);
    const horizon = horizonWrite(report);
    if (report.keepOthers) {
      if (cursor != null || done != null || report.validity || horizon.touch) {
        const patch = {};
        if (report.validity) patch.uid_validity = report.validity;
        if (Number.isFinite(cursor)) patch.uid_cursor = cursor;
        if (done != null) patch.window_done = done;
        if (horizon.touch) patch.sync_horizon_days = horizon.value;
        updateChanged("folders", patch, "account_id = ? AND path = ?", [accountId, folderPath]);
      }
      return;
    }
    const unread = typeof report.unseen === "number" ? report.unseen : get(
      "SELECT COUNT(*) AS n FROM messages WHERE account_id = ? AND folder_path = ? AND unread = 1",
      [accountId, folderPath]
    ).n;
    const total = typeof report.exists === "number" ? report.exists : get(
      "SELECT COUNT(*) AS n FROM messages WHERE account_id = ? AND folder_path = ?",
      [accountId, folderPath]
    ).n;
    const patch = { uid_validity: report.validity || null, unread, total };
    if (Number.isFinite(cursor)) patch.uid_cursor = cursor;
    if (done != null) patch.window_done = done;
    if (horizon.touch) patch.sync_horizon_days = horizon.value;
    const folder = folderByPath(accountId, folderPath);
    if (folder && (changeStamp() !== before || !folder.synced_at
        || Object.entries(patch).some(([key, value]) => folder[key] !== value))) {
      patch.synced_at = Date.now();
      updateChanged("folders", patch, "account_id = ? AND path = ?", [accountId, folderPath]);
    }
  });
  // Observation-only freshness is session state, like engine syncScopes. It must
  // not make an otherwise unchanged mailbox dirty on every background poll.
  if (!report.keepOthers) observedSync.set(JSON.stringify([accountId, folderPath, report.validity || null]), Date.now());
  return result || flagsChanged;
}

function missingFolderRows(accountId, folderPath, report, after = "", limit = -1) {
  return perf.sync("db.sync.reconcile", () => all(`SELECT id FROM messages WHERE account_id = ? AND folder_path = ?
    AND draft_pending = 0 AND uid > 0 AND id > ? ${report.retainOlderThan ? "AND list_sort_ts >= ?" : ""}
    AND uid NOT IN (SELECT value FROM json_each(?)) ORDER BY id LIMIT ?`,
  [accountId, folderPath, after, ...(report.retainOlderThan ? [report.retainOlderThan] : []), JSON.stringify(report.uids), limit]));
}

// Budgets apply to normalized provider text/HTML, not encoded MIME source.
// One message and the final durable commit can exceed either target.
const SYNC_SLICE_MS = 32;
const SYNC_BODY_BYTES = 256 * 1024;

function visitedFolderRows(accountId, folderPath, cursor) {
  return perf.sync("db.sync.reconcile", () => all(`SELECT id, uid, uid_validity, draft_pending, list_sort_ts, rowid AS position
    FROM messages INDEXED BY messages_uid WHERE account_id = ? AND folder_path = ?
    ${cursor ? "AND (uid_validity, uid, rowid) > (?, ?, ?)" : ""}
    ORDER BY uid_validity, uid, rowid LIMIT 64`,
  [accountId, folderPath, ...(cursor ? [cursor.uid_validity, cursor.uid, cursor.position] : [])]));
}

async function applyFolderSyncAsync(accountId, folderPath, report, validate = () => {}) {
  const generation = storeGeneration;
  const owner = accountById(accountId);
  let folderValidity;
  const assertCurrent = () => {
    assertAdmitted();
    const current = accountById(accountId);
    if (generation !== storeGeneration || !current || current.created_at !== owner?.created_at
        || current.auth_kind !== owner?.auth_kind || current.mail_transport !== owner?.mail_transport) throw openingError("mail_open_cancelled");
    if (folderValidity !== undefined && folderByPath(accountId, folderPath)?.uid_validity !== folderValidity) throw openingError("mail_open_cancelled");
    validate();
  };
  const yieldTurn = async () => { await new Promise(resolve => setImmediate(resolve)); assertCurrent(); };
  assertCurrent();
  applyFolderSync(accountId, folderPath, { messages: [], validity: report.validity, keepOthers: true });
  folderValidity = folderByPath(accountId, folderPath)?.uid_validity;
  let changed = false;
  if (Array.isArray(report.uids) && !report.keepOthers) {
    const live = new Set();
    for (const uid of report.uids) live.add(Number(uid));
    let cursor = null;
    while (true) {
      const rows = visitedFolderRows(accountId, folderPath, cursor);
      if (!rows.length) break;
      const missing = rows.filter(row => row.uid > 0 && !row.draft_pending && !live.has(row.uid)
        && (!report.retainOlderThan || row.list_sort_ts >= report.retainOlderThan));
      if (missing.length) transaction(() => {
        for (const row of missing) {
          if (messageHeld(row.id)) continue;
          forgetIndex(row.id);
          run("DELETE FROM messages WHERE id = ?", [row.id]);
          changed = true;
        }
      });
      cursor = rows[rows.length - 1];
      await yieldTurn();
    }
  }
  for (let offset = 0; offset < report.messages.length;) {
    const budget = { processed: 0, bytes: 0 };
    perf.sync("db.sync.ingest", () => applyFolderSync(accountId, folderPath,
      { messages: report.messages.slice(offset, offset + 24), validity: report.validity, keepOthers: true }, budget));
    offset += budget.processed;
    changed = true;
    await yieldTurn();
  }
  for (let offset = 0; offset < (report.flags || []).length; offset += 128) {
    changed = applyFolderSync(accountId, folderPath, { messages: [], flags: report.flags.slice(offset, offset + 128), validity: report.validity, keepOthers: true }) || changed;
    await yieldTurn();
  }
  assertCurrent();
  return applyFolderSync(accountId, folderPath, { ...report, messages: [], flags: [], pruned: true }) || changed;
}

function missingUidsFor(accountId, folderPath, uids, validity) {
  return all(`SELECT value AS uid FROM json_each(?) live WHERE NOT EXISTS (
    SELECT 1 FROM messages m WHERE m.account_id = ? AND m.folder_path = ? AND m.uid = live.value AND m.uid_validity = ?)
    ORDER BY value DESC`, [JSON.stringify(uids), accountId, folderPath, validity]).map(row => row.uid);
}

function uidsFor(accountId, folderPath) {
  return all(
    "SELECT uid FROM messages WHERE account_id = ? AND folder_path = ? AND uid > 0",
    [accountId, folderPath]
  ).map((row) => Number(row.uid));
}

// Index-backed rotating flag pages, newest first. No bodies or full UID list.
function flagUidsFor(accountId, folderPath, validity, beforeUid = 0) {
  return all(`SELECT DISTINCT uid FROM messages
    WHERE account_id = ? AND folder_path = ? AND uid_validity = ? AND uid > 0
    ${beforeUid > 0 ? "AND uid < ?" : ""} ORDER BY uid DESC LIMIT 200`,
  [accountId, folderPath, validity, ...(beforeUid > 0 ? [beforeUid] : [])]).map((row) => Number(row.uid));
}

function messageByUid(accountId, folderPath, uid, validity, { headersOnly = false } = {}) {
  return get(
    `SELECT ${headersOnly ? metadataColumns("messages") : "*"} FROM messages WHERE account_id = ? AND folder_path = ? AND uid = ? AND uid_validity = ?`,
    [accountId, folderPath, uid, validity]
  );
}

function messageByRfc(accountId, rfcMessageId, { headersOnly = false } = {}) {
  if (!rfcMessageId) return null;
  return get(
    `SELECT ${headersOnly ? metadataColumns("messages") : "*"} FROM messages WHERE account_id = ? AND rfc_message_id = ? ORDER BY uid DESC LIMIT 1`,
    [accountId, rfcMessageId]
  );
}

function cachedParentCandidates(accountId, bareMessageId, limit) {
  return all(`SELECT id, account_id, thread_id, gmail_id, draft_pending FROM messages
    WHERE account_id = ? AND rfc_message_id IN (?, ?) AND is_draft = 0 AND draft_pending = 0
    ORDER BY body_complete DESC, list_sort_ts ASC, id ASC LIMIT ?`,
  [accountId, `<${bareMessageId}>`, bareMessageId, limit]);
}

function uniqueSentByRfc(accountId, folderPath, rfcMessageId) {
  const rows = all(`SELECT id FROM messages WHERE account_id = ? AND folder_path = ? AND rfc_message_id = ? LIMIT 2`,
    [accountId, folderPath, rfcMessageId]);
  return rows.length === 1 ? messageById(rows[0].id) : null;
}

function sentFollowupSources(accountId, rfcId, bareId) {
  return all(`SELECT m.id, m.account_id, m.folder_path, m.uid, m.uid_validity, m.gmail_id,
    m.date_iso, m.date_source, m.subject, m.from_addr, m.from_address, m.to_json, m.cc_json,
    m.bcc_json, m.recipient_headers_json, m.body_complete FROM messages m
    JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path
    WHERE m.account_id = ? AND m.rfc_message_id IN (?, ?) AND f.well_known = 'sentitems'
      AND m.is_draft = 0 AND m.draft_pending = 0 LIMIT 2`, [accountId, rfcId, bareId]);
}

function sentFollowupReplies(accountId, rfcId, bareId) {
  return all(`SELECT id, account_id, folder_path, uid, uid_validity, gmail_id, is_draft, draft_pending,
    from_addr, from_address, rfc_message_id, in_reply_to, recipient_headers_json, dsn_redraft_json
    FROM messages WHERE account_id = ? AND in_reply_to IN (?, ?) AND is_draft = 0 LIMIT 201`, [accountId, rfcId, bareId]);
}

const readerChecklistOwner = "account_id = ? AND message_id = ? AND source_identity = ?";
function readerChecklistItems(owner, limit) {
  return all(`SELECT item_id, excerpt, done FROM reader_private_checklist WHERE ${readerChecklistOwner}
    ORDER BY rowid LIMIT ?`, [...owner, limit]);
}

function addReaderChecklistItem(owner, id, text) {
  transaction(() => run(`INSERT INTO reader_private_checklist
    (account_id, message_id, source_identity, item_id, excerpt) VALUES (?, ?, ?, ?, ?)`, [...owner, id, text]));
}

function setReaderChecklistItem(owner, id, done) {
  transaction(() => run(`UPDATE reader_private_checklist SET done = ? WHERE ${readerChecklistOwner} AND item_id = ?`,
    [Number(done), ...owner, id]));
}

function removeReaderChecklistItem(owner, id) {
  transaction(() => run(`DELETE FROM reader_private_checklist WHERE ${readerChecklistOwner} AND item_id = ?`, [...owner, id]));
}

function allSentFollowups() {
  return all("SELECT * FROM sent_followups ORDER BY due_at, account_id, rfc_id");
}

function hasDueSentFollowup(accountId, time) {
  return !!get("SELECT 1 FROM sent_followups WHERE account_id = ? AND due_at <= ? LIMIT 1", [accountId, time]);
}

function sentFollowupById(accountId, rfcId) {
  return get("SELECT * FROM sent_followups WHERE account_id = ? AND rfc_id = ?", [accountId, rfcId]);
}

function saveSentFollowup(accountId, rfcId, dueAt, source) {
  transaction(() => run(`INSERT INTO sent_followups (account_id, rfc_id, due_at, source_json) VALUES (?, ?, ?, ?)
    ON CONFLICT (account_id, rfc_id) DO UPDATE SET due_at = excluded.due_at`, [accountId, rfcId, dueAt, source]));
}

function deleteSentFollowup(accountId, rfcId) {
  transaction(() => run("DELETE FROM sent_followups WHERE account_id = ? AND rfc_id = ?", [accountId, rfcId]));
}

function allPersonalFollowups() {
  return all("SELECT * FROM personal_followups ORDER BY due_at, account_id, message_id");
}

function personalFollowupById(accountId, id) {
  return get("SELECT * FROM personal_followups WHERE account_id = ? AND message_id = ?", [accountId, id]);
}

function savePersonalFollowup(accountId, id, dueAt, label, source) {
  transaction(() => run(`INSERT INTO personal_followups (account_id, message_id, due_at, label, source_json) VALUES (?, ?, ?, ?, ?)
    ON CONFLICT (account_id, message_id) DO UPDATE SET due_at = excluded.due_at, label = excluded.label`, [accountId, id, dueAt, label, source]));
}

function deletePersonalFollowup(accountId, id) {
  transaction(() => run("DELETE FROM personal_followups WHERE account_id = ? AND message_id = ?", [accountId, id]));
}

function clearFollowupWithReply(saved, { clearedAt, subject, reply }, since, limit) {
  transaction(() => {
    run("DELETE FROM sent_followups WHERE account_id = ? AND rfc_id = ?", [saved.account_id, saved.rfc_id]);
    run(`INSERT INTO sent_followup_history (account_id, rfc_id, cleared_at, subject, reply_json) VALUES (?, ?, ?, ?, ?)
      ON CONFLICT (account_id, rfc_id) DO UPDATE SET cleared_at = excluded.cleared_at, subject = excluded.subject, reply_json = excluded.reply_json`,
      [saved.account_id, saved.rfc_id, clearedAt, subject, reply]);
    run(`DELETE FROM sent_followup_history WHERE cleared_at < ? OR rowid IN
      (SELECT rowid FROM sent_followup_history ORDER BY cleared_at DESC, rowid DESC LIMIT -1 OFFSET ?)`, [since, limit]);
  });
}

function followupHistory(since) {
  if (get("SELECT 1 FROM sent_followup_history WHERE cleared_at < ? LIMIT 1", [since])) {
    transaction(() => run("DELETE FROM sent_followup_history WHERE cleared_at < ?", [since]));
  }
  return all("SELECT * FROM sent_followup_history ORDER BY cleared_at DESC, rowid DESC");
}

function followupReceiptById(accountId, id) {
  return get("SELECT * FROM sent_followup_history WHERE account_id = ? AND rfc_id = ?", [accountId, id]);
}

function dsnForRetainedBody(prior, incoming) {
  // A bounded refresh of the same delivery can retain its previously verified
  // body. Preserve the associated evidence only when headers still agree and
  // the new read did not supply complete report evidence of its own.
  if (prior.dsn_redraft_json && (!incoming.dsnRedraft || incoming.dsnRedraft.partial)
    && incoming.rfcMessageId && prior.rfc_message_id === incoming.rfcMessageId
    && prior.subject === incoming.subject && prior.from_addr === incoming.from && prior.date_iso === incoming.date
    && prior.to_json === JSON.stringify(incoming.to || []) && prior.cc_json === JSON.stringify(incoming.cc || [])
    && prior.bcc_json === JSON.stringify(incoming.bcc || [])) {
    return dsn.parse(prior.dsn_redraft_json);
  }
  return incoming.dsnRedraft;
}

function pruneMissing(accountId, folderPath, liveUids, retainOlderThan) {
  const keep = new Set((liveUids || []).map((uid) => Number(uid)));
  transaction(() => {
    const stored = all(
      "SELECT id, uid, list_sort_ts, draft_pending FROM messages WHERE account_id = ? AND folder_path = ?",
      [accountId, folderPath]
    );
    for (const row of stored) {
      if (row.draft_pending || Number(row.uid) <= 0 || keep.has(Number(row.uid))) continue;
      if (retainOlderThan && Number(row.list_sort_ts) < retainOlderThan) continue;
      if (messageHeld(row.id)) continue;
      forgetIndex(row.id);
      run("DELETE FROM messages WHERE id = ?", [row.id]);
    }
  });
}

function countInFolder(accountId, folderPath) {
  const row = get(
    "SELECT COUNT(*) AS n FROM messages WHERE account_id = ? AND folder_path = ?",
    [accountId, folderPath]
  );
  return row ? row.n : 0;
}

function insertMessage(row) {
  transaction(() => insertMessageRecord(row));
}

function insertMessageRecord(row) {
    assertAccountPresent(row.accountId);
    run(
      `INSERT INTO messages (
        id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to,
        subject, snippet, from_addr, to_json, cc_json, bcc_json, date_iso, list_sort_ts,
        unread, starred, is_draft, has_attachments, html_body, text_body, attachments_json, body_complete, recipient_headers_json, draft_pending, from_display_name, from_address
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      [
        row.id, row.accountId, row.folderPath, row.uid || 0, row.uidValidity || 0,
        row.threadId || row.id, row.rfcMessageId || null, row.inReplyTo || null,
        row.subject || "", row.snippet || "", row.from || "",
        JSON.stringify(row.to || []), JSON.stringify(row.cc || []), JSON.stringify(row.bcc || []),
        row.date, row.listSortTs, row.unread ? 1 : 0, row.starred ? 1 : 0, row.isDraft ? 1 : 0,
        row.hasAttachments ? 1 : 0, row.htmlBody || null, row.textBody || null,
        JSON.stringify(row.attachments || []), row.bodyComplete ? 1 : 0,
        JSON.stringify(row.recipientHeaders || {}), row.draftPending ? 1 : 0,
        typeof row.fromDisplayName === "string" ? row.fromDisplayName : null,
        senderHeader.bareAddress(row.fromAddress) || senderHeader.bareAddress(row.from) || null,
      ]
    );
    if (row.disposition) run("UPDATE messages SET disposition_json = ? WHERE id = ?", [JSON.stringify(row.disposition), row.id]);
    if (row.bodyWarning) run("UPDATE messages SET body_warning = ? WHERE id = ?", [row.bodyWarning, row.id]);
    if (row.decoding) run("UPDATE messages SET decoding_json = ? WHERE id = ?", [require("./mime-decoding").serialize(row.decoding), row.id]);
    if (row.dsnRedraft) {
      const redraft = dsn.forFolder(row.dsnRedraft, folderByPath(row.accountId, row.folderPath)?.well_known);
      if (redraft) run("UPDATE messages SET dsn_redraft_json = ? WHERE id = ?", [redraft, row.id]);
    }
    if (row.dateSource) run("UPDATE messages SET date_source = ? WHERE id = ?", [row.dateSource, row.id]);
    if (row.listUnsubscribe) run("UPDATE messages SET list_unsubscribe_json = ? WHERE id = ?", [JSON.stringify(row.listUnsubscribe), row.id]);
    updateChanged("messages", require("./reply-forward-state").patch(row), "id = ?", [row.id]);
    imapDispositions.refresh(row.id, row);
    indexText(row.id);
}

function messageById(id, { headersOnly = false } = {}) {
  if (!id) return null;
  return get(`SELECT ${headersOnly ? metadataColumns("messages") : "*"} FROM messages WHERE id = ?`, [id]);
}

// Revision proof for compose/scheduled cleanup. UID/flags may change without
// changing submitted content; every local save gets a fresh RFC Message-ID.
function draftRevision(row) {
  if (!row || !row.is_draft) return "";
  const content = [
    row.id, row.account_id, row.folder_path, row.rfc_message_id, row.thread_id,
    row.in_reply_to, row.subject, row.from_addr, row.to_json, row.cc_json, row.bcc_json,
    row.html_body, row.text_body, row.attachments_json, row.date_iso,
  ];
  // Enriching legacy sender metadata is not an edit. Its original From header
  // already participates in the old proof. Include only a different, nonempty
  // name; null -> empty and equivalent provider-formatted display text retain
  // the queued proof, including names that are not valid unquoted MIME headers.
  if (row.disposition_json) content.push(row.disposition_json);
  if (row.from_display_name && !senderHeader.cachedNameMatches(row)) content.push(row.from_display_name);
  return crypto.createHash("sha256").update(JSON.stringify(content)).digest("hex");
}

function saveSendAs(accountId, value) {
  transaction(() => run("UPDATE accounts SET send_as_json = ? WHERE id = ?", [JSON.stringify(value), accountId]));
}

function saveAccountLabel(accountId, label) {
  transaction(() => run("UPDATE accounts SET label = ? WHERE id = ?", [label, accountId]));
}

function selectBotHeaders(accountId, folderPaths, limit) {
  if (!db || !accountId || !Array.isArray(folderPaths) || !folderPaths.length) return [];
  const n = Math.min(Math.max(Number(limit) || 1, 1), 51);
  const marks = folderPaths.map(() => "?").join(", ");
  return all(
    `SELECT ${metadataColumns("m")}, CASE WHEN EXISTS (
       SELECT 1 FROM snooze s
       WHERE s.account_id = m.account_id AND s.thread_id = m.thread_id AND s.until_iso > ?
     ) THEN 1 ELSE 0 END AS snoozed
     FROM messages m
     WHERE m.account_id = ? AND m.folder_path IN (${marks})
     ORDER BY m.list_sort_ts DESC, m.id DESC
     LIMIT ?`,
    [new Date().toISOString(), accountId, ...folderPaths, n]
  );
}

function messageStats(accountId) {
  if (!db) return { messages: 0, bodiesComplete: 0 };
  const row = accountId
    ? get(
      "SELECT COUNT(*) AS n, COALESCE(SUM(CASE WHEN body_complete = 1 THEN 1 ELSE 0 END), 0) AS bodies FROM messages WHERE account_id = ?",
      [accountId],
    )
    : get("SELECT COUNT(*) AS n, COALESCE(SUM(CASE WHEN body_complete = 1 THEN 1 ELSE 0 END), 0) AS bodies FROM messages");
  return { messages: row ? row.n : 0, bodiesComplete: row ? row.bodies : 0 };
}

function messagesByThread(accountId, threadId, { headersOnly = false, finishRustThread } = {}) {
  const sql = `SELECT ${headersOnly ? metadataColumns("messages") : "*"} FROM messages WHERE account_id = ? AND thread_id = ? ORDER BY list_sort_ts ASC`;
  const bindings = [accountId, threadId];
  const legacy = () => perf.sync(headersOnly ? "db.thread.headers" : "db.thread.full", () => all(sql, bindings));
  const rustExecutable = finishRustThread && process.env.MORROW_CACHED_MAIL_THREAD_RUST;
  if (!rustExecutable || !admitted || writes || internalDepth ||
      typeof accountId !== "string" || typeof threadId !== "string") return legacy();

  const connection = db;
  const stamp = changeStamp();
  // Existing databases can have the same columns in different orders.
  const columns = connection.raw.prepare(sql).columns().map(column => column.name);
  const read = require("./cached-page-rust").readCachedPage(connection.file, sql, bindings, columns, 2048, rustExecutable);
  if (read) {
    return read.then(rows => finishRustThread(rows && admitted && db === connection && changeStamp() === stamp ? rows : legacy()));
  }
  return legacy();
}

function threadMembership(accountId, threadId) {
  return perf.sync("db.thread.headers", () => all(`SELECT id, account_id, folder_path, thread_id, uid, uid_validity, gmail_id FROM messages
    WHERE account_id = ? AND thread_id = ? ORDER BY list_sort_ts ASC`, [accountId, threadId]));
}

function updateMessage(id, patch, options) {
  if (!Object.keys(patch).length) return;
  const reindex = Object.keys(patch).some((key) => INDEXED_PATCH.has(key));
  transaction(() => {
    if (updateChanged("messages", patch, "id = ?", [id]) && reindex) indexText(id);
    if (["uid", "uid_validity", "folder_path", "account_id"].some(key => key in patch)) imapDispositions.refresh(id);
    // Body flags and saved evidence must publish in the same durable commit.
    if (options?.disposition) module.exports.refreshDisposition(id, options.disposition);
  });
}

function deleteMessage(id) {
  transaction(() => {
    forgetIndex(id);
    run("DELETE FROM messages WHERE id = ?", [id]);
  });
}

function jsonList(value) {
  try {
    const parsed = JSON.parse(value || "[]");
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

const WELL_TO_KEY = {
  inbox: "inbox",
  drafts: "drafts",
  sentitems: "sent",
  deleteditems: "trash",
  archive: "archive",
  junkemail: "spam",
};

function toMeClause() {
  // Resolve the owning account in the host. Another connected account's email
  // and renderer-supplied addresses must not broaden this message's match.
  return `EXISTS (SELECT 1 FROM accounts to_me_account WHERE to_me_account.id = m.account_id
    AND morrow_to_me(m.to_json, to_me_account.email) = 1)`;
}

function whereFor(query, now = Date.now()) {
  const clauses = [];
  const params = [];
  if (query.accountId) {
    clauses.push("m.account_id = ?");
    params.push(query.accountId);
  }
  if (query.mailboxes && query.mailboxes.length) {
    // Shared path strings are different folders once two mailboxes are open.
    clauses.push(`(${query.mailboxes.map(() => "(m.account_id = ? AND m.folder_path = ?)").join(" OR ")})`);
    for (const box of query.mailboxes) params.push(box.accountId, box.path);
  } else if (query.folderPaths && query.folderPaths.length) {
    clauses.push(`m.folder_path IN (${query.folderPaths.map(() => "?").join(", ")})`);
    params.push(...query.folderPaths);
  } else if (query.folderPath) {
    clauses.push("m.folder_path = ?");
    params.push(query.folderPath);
  }
  if (Array.isArray(query.excludeFolderPaths) && query.excludeFolderPaths.length) {
    clauses.push(`m.folder_path NOT IN (${query.excludeFolderPaths.map(() => "?").join(", ")})`);
    params.push(...query.excludeFolderPaths);
  }
  if (Array.isArray(query.excludeMailboxes) && query.excludeMailboxes.length) {
    clauses.push(`NOT (${query.excludeMailboxes.map(() => "(m.account_id = ? AND m.folder_path = ?)").join(" OR ")})`);
    for (const box of query.excludeMailboxes) params.push(box.accountId, box.path);
  }
  if (query.category && query.category !== "all" && query.category !== "primary") {
    clauses.push("0 = 1");
  }
  if (typeof query.retainOnly === "string" && query.retainOnly) {
    clauses.push("m.id = ?");
    params.push(query.retainOnly);
  } else if (query.filterUnread) {
    const retainId = Array.isArray(query.retainIds) ? query.retainIds[0] : "";
    if (typeof retainId === "string" && retainId) {
      clauses.push("(m.unread = 1 OR m.id = ?)");
      params.push(retainId);
    } else {
      clauses.push("m.unread = 1");
    }
  }
  if (query.filterFlagged) {
    clauses.push("m.starred = 1");
  }
  if (query.filterToMe === true) clauses.push(toMeClause());
  if (query.exactRecipient) {
    const { address, field } = query.exactRecipient;
    const match = [];
    if (field !== "cc") match.push("morrow_to_me(m.to_json, ?) = 1");
    if (field !== "to") match.push("morrow_to_me(m.cc_json, ?) = 1");
    clauses.push(`(${match.join(" OR ")})`);
    params.push(...match.map(() => address));
  }
  if (query.filterAttachments === true) clauses.push("m.has_attachments = 1 AND morrow_has_file(m.attachments_json) = 1");
  if (query.filterAttachments === false) clauses.push("m.has_attachments = 0");
  if (query.needsBody) {
    clauses.push("m.uid > 0");
    clauses.push("m.body_complete != 1");
    clauses.push("m.is_draft = 0");
    clauses.push("m.body_retry_blocked = 0 AND m.body_retry_after <= ?");
    params.push(now);
    clauses.push(`NOT EXISTS (
      SELECT 1 FROM folders f
      WHERE f.account_id = m.account_id AND f.path = m.folder_path
        AND f.well_known IN ('deleteditems', 'junkemail')
    )`);
  }
  if (query.beforeMessage) {
    clauses.push("(m.list_sort_ts, m.id) < (?, ?)");
    params.push(query.beforeMessage.ts, query.beforeMessage.id);
  }
  if (query.beforeTs) {
    clauses.push("m.list_sort_ts < ?");
    params.push(query.beforeTs);
  }
  if (query.sinceTs) {
    clauses.push("m.list_sort_ts >= ?");
    params.push(query.sinceTs);
  }
  if (query.excludeSnoozed) {
    clauses.push(`NOT EXISTS (
      SELECT 1 FROM snooze s
      WHERE s.account_id = m.account_id AND s.thread_id = m.thread_id AND s.until_iso > ?
    )`);
    params.push(new Date(now).toISOString());
  }
  if (query.onlySnoozed) {
    clauses.push(`EXISTS (
      SELECT 1 FROM snooze s
      WHERE s.account_id = m.account_id AND s.thread_id = m.thread_id AND s.until_iso > ?
    )`);
    params.push(new Date(now).toISOString());
  }
  const literal = listFilter.normalize(query.listFilter);
  if (literal) {
    const textMatch = "instr(morrow_list_text(m.subject, m.from_addr, m.snippet, m.from_display_name, m.from_address, m.uid, m.draft_pending), ?) > 0";
    clauses.push(query.includeDraftTo ? `(${textMatch} OR morrow_list_draft_to(m.to_json, ?) = 1)` : textMatch);
    params.push(literal);
    if (query.includeDraftTo) params.push(literal);
  }
  for (const token of query.tokens || []) {
    clauses.push(`(
      lower(m.subject) LIKE ? OR lower(m.from_addr) LIKE ? OR lower(m.snippet) LIKE ?
      OR lower(m.text_body) LIKE ? OR lower(m.to_json) LIKE ?
    )`);
    const like = `%${token}%`;
    params.push(like, like, like, like, like);
  }
  if (query.participant) {
    const like = `%${query.participant}%`;
    clauses.push("(lower(m.from_addr) LIKE ? OR lower(m.to_json) LIKE ? OR lower(m.cc_json) LIKE ?)");
    params.push(like, like, like);
  }
  if (query.fromMe) {
    clauses.push("lower(m.from_addr) LIKE '%' || lower(a.email) || '%'");
  }
  return { clauses, params };
}

function resolveScope(query) {
  const next = { ...query };
  const explicit = mailboxPairs(query.mailboxes);
  if (query.folderKey === "primary") {
    const boxes = explicit.length
      ? explicit
      : primaryMailboxes().map((row) => ({ accountId: row.accountId, path: row.path }));
    return applyPrimaryScope(next, boxes);
  }
  if (!query.folderKey && !query.folderId && explicit.length) return applyPrimaryScope(next, explicit);
  if (query.folderKey) {
    const paths = pathsForKey(query.accountId, query.folderKey);
    next.excludeSnoozed = query.folderKey === "inbox";
    if (query.accountId) {
      next.folderPaths = paths.filter((row) => row.account_id === query.accountId).map((row) => row.path);
      if (!next.folderPaths.length) next.category = "none";
    } else if (!paths.length) {
      next.category = "none";
    } else {
      next.mailboxes = paths.map((row) => ({ accountId: row.account_id, path: row.path }));
    }
  } else if (query.folderId && query.accountId) {
    const folder = folderByPath(query.accountId, query.folderId);
    next.folderPath = query.folderId;
    next.excludeSnoozed = folder && folder.well_known === "inbox";
  }
  return next;
}

// Match String.trim() for hasBody without copying message bodies into JS. An
// explicit projection keeps future body/blob columns out of metadata queries.
const BODY_SPACE = "char(9,10,11,12,13,32,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288,65279)";
const METADATA_COLUMNS = ["id", "account_id", "folder_path", "uid", "uid_validity", "thread_id", "rfc_message_id", "in_reply_to", "subject", "snippet",
  "from_addr", "from_display_name", "from_address", "to_json", "cc_json", "bcc_json", "date_iso", "date_source", "list_sort_ts", "unread", "starred", "is_draft",
  "has_attachments", "attachments_json", "body_complete", "body_warning", "decoding_json", "dsn_redraft_json", "body_retry_blocked", "body_retry_after", "recipient_headers_json", "list_unsubscribe_json", "draft_pending", "gmail_id", "replied", "forwarded", "disposition_json", "disposition_provider_replied", "disposition_provider_forwarded", "reply_inference_eligible"];
function metadataColumns(table) {
  return `${METADATA_COLUMNS.map(name => `${table}.${name}`).join(", ")}, ${table}.has_body`;
}

// SQL identifiers and directions come only from this allowlist, never IPC text.
function messageSort(query, table = "m") {
  const prefix = table ? table + "." : "";
  const dir = query.sortDirection === "asc" ? "ASC" : "DESC";
  const recipient = query.includeDraftTo
    ? `morrow_first_draft_to(${prefix}to_json)`
    : `json_extract(${prefix}to_json, '$[0]')`;
  const fields = {
    date: `${prefix}list_sort_ts`,
    sender: `COALESCE(NULLIF(${prefix}from_display_name, ''), ${prefix}from_addr, '')`,
    recipient: `COALESCE(${recipient}, '')`,
    subject: `COALESCE(${prefix}subject, '')`,
  };
  const field = Object.hasOwn(fields, query.sortBy) ? query.sortBy : "date";
  return { expression: fields[field], collation: field === "date" ? "" : " COLLATE NOCASE", dir };
}

function messageOrder(query, table = "m") {
  const { expression, collation, dir } = messageSort(query, table);
  return `${expression}${collation} ${dir}, ${table ? table + "." : ""}id ${dir}`;
}

function pageKeyOrder({ collation, dir }, table = "") {
  const prefix = table ? table + "." : "";
  return `${prefix}sort_key${collation} ${dir}, ${prefix}message_key ${dir}`;
}

function selectMessages(query, { headersOnly = false, now = Date.now(), finishRustPage } = {}) {
  const scope = resolveScope(query);
  // SQLite otherwise prefers is_draft/account indexes without statistics and
  // scans complete history. whereFor(needsBody) implies this partial predicate.
  const source = scope.needsBody ? "messages m INDEXED BY messages_pending_body_page" : "messages m";
  const { clauses, params } = whereFor(scope, now);
  const where = clauses.length ? `WHERE ${clauses.join(" AND ")}` : "";
  const limit = Math.min(Math.max(Math.floor(Number(query.limit)) || 2000, 1), 2000);
  const offset = Number.isFinite(Number(query.offset)) ? Math.max(Math.floor(Number(query.offset)), 0) : 0;
  const join = query.fromMe ? "JOIN accounts a ON a.id = m.account_id" : "";
  const held = Array.isArray(scope.retainIds) ? scope.retainIds[0] : null;
  const retainId = scope.filterUnread && !scope.retainOnly && typeof held === "string" && held ? held : null;
  const merged = scope.mailboxes?.length > 1 && !query.fromMe;
  if (merged || retainId) {
    const bindings = [];
    const projection = headersOnly ? metadataColumns("m") : "m.*";
    // Deep offset branches visit many rows. Carry only their ordering keys
    // until the final page is known. First pages and cursor seeks stay direct.
    const lateHydration = merged && offset > 0 && !scope.beforeMessage;
    const sort = lateHydration ? messageSort(query) : null;
    const branchProjection = lateHydration ? `m.id AS message_key, ${sort.expression} AS sort_key` : projection;
    const branchOrder = messageOrder(query);
    const branches = merged ? scope.mailboxes.filter(box => !scope.accountId || box.accountId === scope.accountId)
      .map(box => ({ ...scope, mailboxes: null, folderPaths: null, accountId: box.accountId, folderPath: box.path })) : [scope];
    if (!branches.length) return [];
    const parts = branches.flatMap(branch => retainId ? [
      { ...branch, retainIds: null },
      { ...branch, filterUnread: false, retainIds: null, retainOnly: retainId },
    ] : [branch]).map(branch => {
      const filtered = whereFor(branch, now);
      if (retainId && branch.retainOnly) filtered.clauses.push("m.unread != 1");
      bindings.push(...filtered.params, limit + offset);
      return `SELECT * FROM (SELECT ${branchProjection} FROM ${source} ${join}
        WHERE ${filtered.clauses.join(" AND ")} ORDER BY ${branchOrder} LIMIT ?)`;
    });
    const page = `SELECT * FROM (${parts.join(" UNION ALL ")})
      ORDER BY ${lateHydration ? pageKeyOrder(sort) : messageOrder(query, "")} LIMIT ? OFFSET ?`;
    const sql = lateHydration
      ? `WITH merged_page AS MATERIALIZED (${page})
         SELECT ${projection} FROM merged_page page CROSS JOIN messages m ON m.id = page.message_key
         ORDER BY ${pageKeyOrder(sort, "page")}`
      : page;
    return perf.sync(scope.needsBody ? "db.body.pending" : "db.list.merged", () => all(sql, [...bindings, limit, offset]));
  }
  const sql = `SELECT ${headersOnly ? metadataColumns("m") : "m.*"} FROM ${source} ${join} ${where} ORDER BY ${messageOrder(query)} LIMIT ? OFFSET ?`;
  const bindings = [...params, limit, offset];
  if (finishRustPage && admitted && !writes && !internalDepth) {
    const connection = db;
    const stamp = changeStamp();
    const page = require("./cached-page-rust").readCachedPage(connection.file, sql, bindings,
      [...METADATA_COLUMNS, "has_body"], limit);
    if (page) {
      // Recompute the summary and page together if a write or reopen crossed the read.
      return page.then(rows => finishRustPage(rows && admitted && db === connection && changeStamp() === stamp ? rows : null));
    }
  }
  return perf.sync(scope.needsBody ? "db.body.pending" : headersOnly ? "db.list.headers" : "db.list.full", () => all(sql, bindings));
}

function countMessages(query) {
  return messageSummary(query, { includeOldest: false }).total;
}

function mailInvalidations(since) {
  return { revision: get("SELECT value FROM mail_list_revision WHERE id = 1").value,
    scopes: all("SELECT account_id, folder_path FROM mail_changes WHERE revision > ?", [since]) };
}

function summaryScope(query) {
  const scope = resolveScope(query);
  for (const field of ["folderPaths", "excludeFolderPaths"]) {
    if (scope[field]?.length) scope[field] = [...new Set(scope[field])].sort();
  }
  if (scope.excludeMailboxes?.length) scope.excludeMailboxes = mailboxPairs(scope.excludeMailboxes).sort((left, right) =>
    left.accountId.localeCompare(right.accountId) || left.path.localeCompare(right.path));
  if (scope.mailboxes?.length) scope.mailboxes = mailboxPairs(scope.mailboxes).sort((left, right) =>
    left.accountId.localeCompare(right.accountId) || left.path.localeCompare(right.path));
  return scope;
}

function summaryAccounts(scope) {
  const clauses = [], params = [];
  if (scope.accountId) { clauses.push("account_id = ?"); params.push(scope.accountId); }
  if (scope.mailboxes?.length) {
    const accounts = [...new Set(scope.mailboxes.map(box => box.accountId))].sort();
    clauses.push(`account_id IN (${accounts.map(() => "?").join(", ")})`);
    params.push(...accounts);
  }
  return { clauses, params };
}

function summaryVersion(scope, includeOldest) {
  const dependencies = ["membership"];
  if (scope.filterUnread) dependencies.push("unread");
  if (scope.filterFlagged) dependencies.push("flagged");
  if (typeof scope.filterAttachments === "boolean") dependencies.push("attachments");
  if (includeOldest || scope.beforeMessage || scope.beforeTs || scope.sinceTs) dependencies.push("ordering");
  const snoozed = scope.excludeSnoozed || scope.onlySnoozed;
  if (snoozed) dependencies.push("snoozed");
  const { clauses, params } = summaryAccounts(scope);
  if (scope.mailboxes?.length) {
    clauses.push(`(${scope.mailboxes.map(() => "(account_id = ? AND folder_path = ?)").join(" OR ")})`);
    for (const box of scope.mailboxes) params.push(box.accountId, box.path);
  } else if (scope.folderPaths?.length) {
    clauses.push(`folder_path IN (${scope.folderPaths.map(() => "?").join(", ")})`);
    params.push(...scope.folderPaths);
  } else {
    clauses.push("folder_path = ?"); params.push(scope.folderPath || "");
  }
  const versions = all(`SELECT account_id, folder_path, ${dependencies.join(", ")} FROM mail_summary_revision
    WHERE ${clauses.join(" AND ")} ORDER BY account_id, folder_path`, params);
  if (snoozed) {
    const accounts = summaryAccounts(scope);
    versions.push(...all(`SELECT account_id, snoozed FROM mail_summary_revision
      WHERE folder_path = '' ${accounts.clauses.length ? `AND ${accounts.clauses.join(" AND ")}` : ""} ORDER BY account_id`, accounts.params));
  }
  if (listFilter.normalize(scope.listFilter) || scope.exactRecipient) {
    // Content edits can change literal matches without changing membership.
    versions.push({ listFilterRevision: get("SELECT value FROM mail_list_revision WHERE id = 1").value });
  }
  if (scope.filterToMe === true) {
    // The existing list revision includes To edits, including local drafts.
    // Account identity edits also retire counts and keyset cursors.
    versions.push({ toMeRevision: get("SELECT value FROM mail_list_revision WHERE id = 1").value,
      toMeAccounts: all("SELECT id, email FROM accounts ORDER BY id") });
  }
  return versions;
}

function cacheSummary(key, result, cache = listSummaries) {
  cache.set(key, result);
  if (cache.size > 128) cache.delete(cache.keys().next().value);
}

function messageSummary(query, { includeOldest = true, now = Date.now() } = {}) {
  const scope = summaryScope(query);
  const held = scope.filterUnread && !scope.retainOnly && Array.isArray(scope.retainIds) && scope.retainIds[0];
  if (typeof held === "string" && held) {
    const base = messageSummary({ ...scope, retainIds: null }, { includeOldest, now });
    const { clauses, params } = whereFor({ ...scope, retainOnly: held }, now);
    const join = scope.fromMe ? "JOIN accounts a ON a.id = m.account_id" : "";
    const extra = get(`SELECT m.list_sort_ts FROM messages m ${join} WHERE ${clauses.join(" AND ")} AND m.unread != 1`, params);
    return { ...base, total: base.total + (extra ? 1 : 0),
      version: crypto.createHash("sha256").update(JSON.stringify([base.version, held, extra?.list_sort_ts])).digest("hex"),
      ...(includeOldest ? { oldest: extra ? Math.min(base.oldest ?? Infinity, extra.list_sort_ts) : base.oldest } : {}) };
  }
  const key = JSON.stringify([includeOldest, whereFor(scope, 0), !!scope.fromMe, summaryVersion(scope, includeOldest)]);
  const cacheable = !query.filterAttachments && !query.tokens?.length && !query.needsBody && !query.participant && !query.fromMe;
  const cached = cacheable && (pendingSummaries?.get(key) || listSummaries.get(key));
  if (cached && cached.expiresAt > now) return cached;
  const { clauses, params } = whereFor(scope, now);
  const where = clauses.length ? `WHERE ${clauses.join(" AND ")}` : "";
  const join = query.fromMe ? "JOIN accounts a ON a.id = m.account_id" : "";
  const row = perf.sync("db.list.summary", () => get(`SELECT COUNT(*) AS total${includeOldest ? ", MIN(m.list_sort_ts) AS oldest" : ""} FROM messages m ${join} ${where}`, params));
  const accounts = summaryAccounts(scope);
  const expiry = scope.excludeSnoozed || scope.onlySnoozed ? get(`SELECT MIN(until_iso) AS next FROM snooze WHERE until_iso > ?
    ${accounts.clauses.length ? `AND ${accounts.clauses.join(" AND ")}` : ""}`, [new Date(now).toISOString(), ...accounts.params])?.next : null;
  const expiresAt = expiry ? Date.parse(expiry) : Infinity;
  const result = { ...row, expiresAt, version: crypto.createHash("sha256").update(`${key}:${expiresAt}`).digest("hex") };
  if (!cacheable) return result;
  cacheSummary(key, result, pendingSummaries || listSummaries);
  return result;
}

function oldestTs(query) {
  return messageSummary(query).oldest ?? null;
}

function inboxUnread(accountId) {
  const folder = folderByWellKnown(accountId, "inbox");
  if (folder && typeof folder.unread === "number") return folder.unread;
  return 0;
}

function draftCount(accountId) {
  const params = [];
  let sql = `SELECT COUNT(*) AS n FROM messages m
    JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path
    WHERE f.well_known = 'drafts'`;
  if (accountId) {
    sql += " AND m.account_id = ?";
    params.push(accountId);
  }
  return get(sql, params).n;
}

function setSnooze(accountId, threadId, untilIso) {
  transaction(() => {
    run(
      `INSERT INTO snooze (account_id, thread_id, until_iso) VALUES (?, ?, ?)
       ON CONFLICT(account_id, thread_id) DO UPDATE SET until_iso = excluded.until_iso`,
      [accountId, threadId, untilIso]
    );
  });
}

function clearSnooze(accountId, threadId) {
  transaction(() => run("DELETE FROM snooze WHERE account_id = ? AND thread_id = ?", [accountId, threadId]));
}

function snoozeRows(accountId, mode) {
  const now = new Date().toISOString();
  if (mode === "active") {
    return all(
      "SELECT * FROM snooze WHERE account_id = ? AND until_iso > ? ORDER BY until_iso ASC",
      [accountId, now]
    );
  }
  return all(
    "SELECT * FROM snooze WHERE account_id = ? AND until_iso <= ? ORDER BY until_iso ASC",
    [accountId, now]
  );
}

function saveBlob(id, filename, mime, data) {
  transaction(() => {
    run("INSERT OR REPLACE INTO blobs (id, filename, mime, data) VALUES (?, ?, ?, ?)", [id, filename, mime, data]);
  });
}

function blobVersion(id) {
  const row = get(`SELECT rowid AS rowId, length(data) AS size,
    (SELECT data_version FROM pragma_data_version) AS externalVersion FROM blobs WHERE id = ?`, [id]);
  return row && { ...row, storeGeneration };
}

function readBlob(id, version) {
  if (version) {
    if (version.storeGeneration !== storeGeneration) return null;
    return get(`SELECT id, filename, mime, data FROM blobs WHERE id = ? AND rowid = ? AND length(data) = ?
      AND (SELECT data_version FROM pragma_data_version) = ?`, [id, version.rowId, version.size, version.externalVersion]);
  }
  return get("SELECT id, filename, mime, data FROM blobs WHERE id = ?", [id]);
}

function saveOp(id, payload) {
  transaction(() => run("INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?, ?)", [id, JSON.stringify(payload)]));
}

function insertMailAction(row) {
  transaction(() => run(
    `INSERT INTO mail_actions (
      id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json,
      source_json, phase, receipt, error, undo_op_id, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
    [
      row.id, row.batchId, row.messageId, row.accountId, row.generation, row.intentJson, row.priorJson,
      row.priorRowJson || null, row.sourceJson, row.phase, row.receipt || null, row.error || null,
      row.undoOpId || null, row.createdAt,
    ]
  ));
}

function updateMailAction(id, patch) {
  transaction(() => updateChanged("mail_actions", patch, "id = ?", [id]));
}

function mailActionById(id) {
  return get("SELECT * FROM mail_actions WHERE id = ?", [id]);
}

function mailActionsForMessage(messageId) {
  return all("SELECT * FROM mail_actions WHERE message_id = ? ORDER BY generation DESC", [messageId]);
}

function mailActionIdentityStates(messageId) {
  return all("SELECT intent_json, phase, receipt FROM mail_actions WHERE message_id = ? ORDER BY generation DESC", [messageId]);
}

function openMailAction(messageId) {
  return get(
    "SELECT * FROM mail_actions WHERE message_id = ? AND phase IN ('accepted', 'publishing') ORDER BY generation DESC LIMIT 1",
    [messageId]
  );
}

function acceptedMailActions(accountId) {
  return all(
    "SELECT * FROM mail_actions WHERE account_id = ? AND phase = 'accepted' ORDER BY created_at ASC, id ASC",
    [accountId]
  );
}

function publishingMailActions() {
  return all("SELECT * FROM mail_actions WHERE phase = 'publishing' ORDER BY created_at ASC");
}

function acceptedAccountIds() {
  return all("SELECT DISTINCT account_id FROM mail_actions WHERE phase = 'accepted'").map((row) => row.account_id);
}

function maxActionGeneration(messageId) {
  const row = get("SELECT MAX(generation) AS n FROM mail_actions WHERE message_id = ?", [messageId]);
  return row && row.n ? Number(row.n) : 0;
}

function maxActionGenerations(messageIds) {
  const ids = [...new Set(messageIds)], result = new Map(ids.map(id => [id, 0]));
  // Bounded parameter lists also work with SQLite builds using the 999 limit.
  for (let offset = 0; offset < ids.length; offset += 400) {
    const page = ids.slice(offset, offset + 400);
    for (const row of all(`SELECT a.message_id, MAX(a.generation) AS generation
      FROM mail_actions a JOIN messages m ON m.id = a.message_id AND m.account_id = a.account_id
      WHERE a.message_id IN (${page.map(() => "?").join(",")}) GROUP BY a.message_id`, page)) {
      result.set(row.message_id, Number(row.generation) || 0);
    }
  }
  return result;
}

function messageHeld(id) {
  const rows = all("SELECT phase, receipt, intent_json FROM mail_actions WHERE message_id = ?", [id]);
  return rows.some((row) => {
    let intent = {};
    try { intent = JSON.parse(row.intent_json); } catch { intent = {}; }
    if (!intent || intent.kind !== "remove") return false;
    if (row.phase === "accepted" || row.phase === "publishing") return true;
    return row.phase === "closed" && row.receipt === "unknown";
  });
}

function flagHeld(id, kind) {
  const rows = all("SELECT phase, receipt, intent_json FROM mail_actions WHERE message_id = ? ORDER BY generation DESC", [id]);
  for (const row of rows) {
    let intent;
    try { intent = JSON.parse(row.intent_json); } catch { continue; }
    if (!intent || intent.kind !== kind || row.receipt === "superseded") continue;
    return row.phase === "accepted" || row.phase === "publishing" || row.receipt === "unknown";
  }
  return false;
}

function readOp(id) {
  const row = get("SELECT payload_json FROM ops WHERE id = ?", [id]);
  if (!row) return null;
  try { return JSON.parse(row.payload_json); } catch { return null; }
}

function recentForAi(limit) {
  return all(
    `SELECT m.from_addr, m.subject, m.snippet FROM messages m
     JOIN accounts connected ON connected.id = m.account_id
     ORDER BY m.list_sort_ts DESC LIMIT ?`,
    [limit]
  ).map((row) => ({
    from: row.from_addr,
    subject: row.subject,
    snippet: row.snippet,
    category: "primary",
  }));
}

function inboxRow(row) {
  return {
    id: row.id,
    accountId: row.account_id,
    from: row.from_addr || "",
    subject: row.subject || "",
    snippet: String(row.snippet || "").slice(0, 280),
    date: row.date_iso || "",
    unread: row.unread === 1,
    starred: row.starred === 1,
    hasAttachments: row.has_attachments === 1,
    threadId: row.thread_id || "",
    folderPath: row.folder_path || "",
  };
}

function recentInWellKnown(wellKnown, limit) {
  if (!db) return [];
  const key = String(wellKnown || "").trim();
  if (!key) return [];
  const n = Math.min(Math.max(Number(limit) || 20, 1), 40);
  const columns = `m.id, m.account_id, m.subject, m.snippet, m.from_addr, m.date_iso,
            m.unread, m.starred, m.has_attachments, m.thread_id, m.folder_path`;
  return all(
    `SELECT ${columns}
     FROM messages m
     JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path
     WHERE f.well_known = ?
     ORDER BY m.list_sort_ts DESC
     LIMIT ?`,
    [key, n]
  ).map(inboxRow);
}

function listSignatures(accountId) {
  if (!db) return [];
  if (accountId) {
    return all(
      "SELECT * FROM signatures WHERE account_id = ? ORDER BY created_at ASC, id ASC",
      [accountId]
    );
  }
  return all("SELECT * FROM signatures ORDER BY created_at ASC, id ASC");
}

function signatureById(id) {
  if (!db || !id) return null;
  return get("SELECT * FROM signatures WHERE id = ?", [id]);
}

function signatureDefaults() {
  if (!db) return [];
  return all("SELECT id, account_id FROM signatures WHERE is_default = 1 ORDER BY account_id ASC");
}

function listSignatureDomains() {
  if (!db) return [];
  return all("SELECT account_id, domain, signature_id FROM signature_domains ORDER BY account_id ASC, domain ASC");
}

function replaceSignatureDomains(accountId, signatureId, domains) {
  run("DELETE FROM signature_domains WHERE signature_id = ?", [signatureId]);
  for (const domain of domains) {
    const existing = get("SELECT signature_id FROM signature_domains WHERE account_id = ? AND domain = ?", [accountId, domain]);
    if (existing && existing.signature_id !== signatureId) {
      const other = get("SELECT name FROM signatures WHERE id = ?", [existing.signature_id]);
      const name = other && other.name ? other.name : "another signature";
      throw new Error(domain + " is already bound to " + name + ".");
    }
    run("INSERT INTO signature_domains (account_id, domain, signature_id) VALUES (?, ?, ?)", [accountId, domain, signatureId]);
  }
}

function saveSignature(row) {
  const now = Date.now();
  transaction(() => {
    const existing = get("SELECT id FROM signatures WHERE id = ?", [row.id]);
    if (existing) {
      run(
        "UPDATE signatures SET name = ?, body_text = ?, body_html = ?, updated_at = ? WHERE id = ?",
        [row.name, row.bodyText, row.bodyHtml, now, row.id]
      );
    } else {
      run(
        `INSERT INTO signatures (
          id, account_id, name, body_text, body_html, is_default, created_at, updated_at
        ) VALUES (?, ?, ?, ?, ?, 0, ?, ?)`,
        [row.id, row.accountId, row.name, row.bodyText, row.bodyHtml, now, now]
      );
    }
    if (row.isDefault === true) {
      run("UPDATE signatures SET is_default = 0 WHERE account_id = ?", [row.accountId]);
      run("UPDATE signatures SET is_default = 1 WHERE id = ?", [row.id]);
    } else if (row.isDefault === false) {
      run("UPDATE signatures SET is_default = 0 WHERE id = ? AND account_id = ?", [row.id, row.accountId]);
    }
    if (Array.isArray(row.domains)) replaceSignatureDomains(row.accountId, row.id, row.domains);
  });
  return signatureById(row.id);
}

function deleteSignature(id) {
  if (!signatureById(id)) return false;
  transaction(() => {
    run("DELETE FROM signature_domains WHERE signature_id = ?", [id]);
    run("DELETE FROM signatures WHERE id = ?", [id]);
  });
  return true;
}

function insertScheduled(row) {
  const status = ["failed", "unknown", "sent", "partial"].includes(row.status) ? row.status : "pending";
  const error = status !== "pending" ? String(row.error || "Check this delivery before retrying.") : null;
  transaction(() => {
    assertAccountPresent(row.accountId);
    run(
      `INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      [row.id, row.accountId, row.payloadJson, row.sendAt, status, error, row.messageId || null, row.receiptJson || null, row.createdAt]
    );
    run("UPDATE scheduled_sends SET summary_json = ? WHERE id = ?", [scheduledHeader(row.payloadJson), row.id]);
  });
  return get("SELECT * FROM scheduled_sends WHERE id = ?", [row.id]);
}

function hasListFileAttachments(bit, attachments) {
  if (bit !== 1) return false;
  // Legacy outgoing copies counted local inline MIME parts. Provider bits
  // remain authoritative, including messages whose bodies are unavailable.
  return !attachments.length || !attachments.every(file => typeof file?.storageUrl === "string"
    && file.storageUrl.startsWith("local:")) || hasOutgoingFileAttachments(attachments);
}

function hasOutgoingFileAttachments(attachments) {
  // Outgoing MIME uses contentId to mark an inline part.
  return Array.isArray(attachments) && attachments.some(item =>
    item && typeof item === "object" && !item.contentId);
}

function scheduledHeader(raw) {
  let payload = {};
  try { payload = JSON.parse(raw) || {}; } catch {}
  const { body, attachments, ...metadata } = payload;
  if (metadata.outbox === true) metadata.hasFileAttachments = hasOutgoingFileAttachments(attachments);
  return JSON.stringify(metadata);
}

async function ensureScheduledSummaries(operation) {
  while (true) {
    assertOpening(operation);
    const rows = internal(() => all("SELECT id, payload_json FROM scheduled_sends WHERE summary_json IS NULL LIMIT 8"));
    if (!rows.length) return;
    internal(() => transaction(() => {
      for (const row of rows) run("UPDATE scheduled_sends SET summary_json = ? WHERE id = ?", [scheduledHeader(row.payload_json), row.id]);
    }));
    await new Promise(resolve => setImmediate(resolve));
  }
}

function scheduledOverview(accountId, { includeRows = false, outbox = false, offset = 0, limit = 200, selectedId = "" } = {}) {
  const where = accountId ? "WHERE account_id = ?" : "";
  const params = accountId ? [accountId] : [];
  const active = "(json_extract(summary_json, '$.outbox') = 1 AND status IN ('pending', 'sending'))";
  const counts = get(`SELECT COUNT(*) AS total, COALESCE(SUM(CASE WHEN ${active} THEN 1 ELSE 0 END), 0) AS outboxTotal,
    COALESCE(SUM(CASE WHEN status IN ('unknown', 'sent', 'partial') THEN 1 ELSE 0 END), 0) AS reviewCount FROM scheduled_sends ${where}`, params);
  const total = outbox ? counts.outboxTotal : counts.total - counts.outboxTotal;
  const size = Math.min(200, Math.max(1, Math.floor(Number(limit)) || 200));
  const start = Math.max(0, Math.floor(Number(offset)) || 0);
  // A legacy hasAttachments flag counted inline parts. Rebuild that header from
  // the queued payload only when the file-only flag is missing.
  const summary = `CASE WHEN json_extract(summary_json, '$.outbox') = 1
    AND json_type(summary_json, '$.hasFileAttachments') IS NULL AND json_valid(payload_json)
    THEN morrow_scheduled_header(payload_json)
    ELSE summary_json END`;
  const rows = includeRows ? all(`SELECT id, account_id, ${summary} AS payload_json, send_at, status, error, message_id, receipt_json, created_at
    FROM scheduled_sends ${where} ${where ? "AND" : "WHERE"} ${outbox ? active : `NOT COALESCE(${active}, 0)`}
    ORDER BY send_at, created_at, id LIMIT ? OFFSET ?`, [...params, size, start]) : [];
  const selected = includeRows && outbox && selectedId ? get(`SELECT id, account_id, ${summary} AS payload_json, send_at, status, error, message_id, receipt_json, created_at
    FROM scheduled_sends WHERE id = ? AND ${active} ${accountId ? "AND account_id = ?" : ""}`, [String(selectedId), ...params]) : null;
  return { ...counts, total, rows, selected: selected || null, offset: start, hasMore: includeRows && start + rows.length < total };
}

function listScheduled(accountId) {
  if (!db) return [];
  if (accountId) {
    return all(
      `SELECT * FROM scheduled_sends
       WHERE account_id = ? AND status IN ('pending', 'sending', 'failed', 'unknown', 'sent', 'partial')
       ORDER BY send_at ASC, created_at ASC`,
      [accountId]
    );
  }
  return all(
    `SELECT * FROM scheduled_sends
     WHERE status IN ('pending', 'sending', 'failed', 'unknown', 'sent', 'partial')
     ORDER BY send_at ASC, created_at ASC`
  );
}

function dueScheduled(now) {
  if (!db) return [];
  return all(
    `SELECT * FROM scheduled_sends
     WHERE status = 'pending' AND send_at <= ?
     ORDER BY send_at ASC, created_at ASC`,
    [now]
  );
}

function scheduledById(id) {
  return get("SELECT * FROM scheduled_sends WHERE id = ?", [id]);
}

function claimScheduled(id, messageId) {
  return transaction(() => {
    run("UPDATE scheduled_sends SET status = 'sending', message_id = COALESCE(message_id, ?), error = NULL WHERE id = ? AND status = 'pending'", [messageId, id]);
    return db.getRowsModified() ? scheduledById(id) : null;
  });
}

function acceptScheduled(id, messageId, receipt, disposition) {
  const partial = !!receipt?.rejected?.length;
  return transaction(() => {
    run("UPDATE scheduled_sends SET status = ?, message_id = ?, receipt_json = ?, error = ? WHERE id = ? AND status = 'sending'",
      [partial ? "partial" : "sent", messageId, receipt ? JSON.stringify(receipt) : null,
        partial ? require("./delivery-receipt").summary(receipt) : "SMTP accepted this message. If filing was interrupted, check Sent before recovering a copy. It will not send again automatically.", id]);
    const saved = db.getRowsModified() > 0 || ["sent", "partial"].includes(scheduledById(id)?.status);
    if (saved && !partial && disposition) confirmDisposition(scheduledById(id).account_id, disposition);
    return saved;
  });
}

function failScheduled(id, message, uncertain, receipt) {
  const partial = !!receipt?.rejected?.length;
  transaction(() => run("UPDATE scheduled_sends SET status = ?, receipt_json = ?, error = ? WHERE id = ? AND status = 'sending'",
    [partial ? "partial" : uncertain ? "unknown" : "failed", receipt ? JSON.stringify(receipt) : null, partial ? require("./delivery-receipt").summary(receipt) : uncertain
      ? `Delivery could not be confirmed. Check Sent before recovering a copy; it will not resend automatically. ${message || ""}`
      : `Not sent. ${message || "The send was refused."}`, id]));
}

function recoverScheduled() {
  transaction(() => run("UPDATE scheduled_sends SET status = 'unknown', error = ? WHERE status = 'sending'",
    ["Delivery was interrupted and may have reached the recipient. Check Sent before recovering a copy; it will not resend automatically."]));
}

function scheduledToDraft(id, record) {
  return transaction(() => {
    const queued = scheduledById(id);
    if (!queued || queued.account_id !== record.accountId) throw new Error("That scheduled send is gone.");
    if (queued.status === "sending") throw new Error("Delivery has started. Check Sent before retrying.");
    insertMessageRecord(record);
    run("DELETE FROM scheduled_sends WHERE id = ?", [id]);
    return record.id;
  });
}

function deleteScheduled(id) {
  if (!db || !id || !get("SELECT id FROM scheduled_sends WHERE id = ?", [id])) return false;
  return transaction(() => {
    run("DELETE FROM scheduled_sends WHERE id = ? AND status <> 'sending'", [id]);
    return db.getRowsModified() > 0;
  });
}

function markScheduledFailed(id, message) {
  transaction(() => {
    run("UPDATE scheduled_sends SET status = 'failed', error = ? WHERE id = ? AND status IN ('pending', 'failed')", [String(message || "Send failed."), id]);
  });
}

function setScheduledSendAt(id, sendAt) {
  transaction(() => run("UPDATE scheduled_sends SET send_at = ?, status = 'pending', error = NULL WHERE id = ? AND status IN ('pending', 'failed')", [sendAt, id]));
}

function noteScheduledWarning(id, message) {
  transaction(() => run("UPDATE scheduled_sends SET error = ? WHERE id = ? AND status IN ('sent', 'partial')", [String(message), id]));
}

function planImapPathMove(folders, sourcePath, destinationParent, delimiter) {
  const sep = delimiter || "/";
  const rows = (Array.isArray(folders) ? folders : []).filter((row) => row && row.path);
  const source = String(sourcePath || "");
  const row = rows.find((item) => item.path === source);
  if (!row) return { ok: false, code: "not-found", message: "That folder is not in this mailbox." };
  const well = row.wellKnown || row.well_known || "";
  if (well || source.toUpperCase() === "INBOX") {
    return { ok: false, code: "invalid", message: "This folder cannot be moved." };
  }
  const parent = destinationParent ? String(destinationParent) : "";
  if (parent === source || (parent && (parent.startsWith(`${source}${sep}`)))) {
    return { ok: false, code: "invalid", message: "A folder cannot move into itself or one of its own sub-folders." };
  }
  const known = new Set(rows.map((item) => item.path));
  let current = "";
  let cursor = source;
  let cut = cursor.lastIndexOf(sep);
  while (cut > 0) {
    const maybe = cursor.slice(0, cut);
    if (known.has(maybe)) {
      current = maybe;
      break;
    }
    cursor = maybe;
    cut = cursor.lastIndexOf(sep);
  }
  if (parent === current) return { ok: false, code: "invalid", message: "This folder is already there." };
  const leafCut = source.lastIndexOf(sep);
  const leaf = leafCut >= 0 ? source.slice(leafCut + 1) : source;
  if (!leaf) return { ok: false, code: "invalid", message: "That folder name cannot be moved." };
  const next = parent ? `${parent}${sep}${leaf}` : leaf;
  const moving = rows.filter((item) => item.path === source || item.path.startsWith(`${source}${sep}`));
  const movingPaths = new Set(moving.map((item) => item.path));
  const renames = moving.map((item) => {
    const suffix = item.path.slice(source.length);
    const to = next + suffix;
    const nameCut = to.lastIndexOf(sep);
    return { from: item.path, to, name: nameCut >= 0 ? to.slice(nameCut + 1) : to };
  });
  const used = new Set();
  for (const step of renames) {
    const clash = rows.find((item) => item.path === step.to && !movingPaths.has(item.path));
    if (clash || used.has(step.to)) {
      return {
        ok: false,
        code: "collision",
        message: `“${step.to}” already exists, so this move was not started.`,
      };
    }
    used.add(step.to);
  }
  return { ok: true, source, next, renames, delimiter: sep };
}

function confirmedImapRenames(plan, serverFolders) {
  const server = new Set((serverFolders || []).map((folder) => folder && folder.path).filter(Boolean));
  return ((plan && plan.renames) || []).filter((step) => step && step.from !== step.to && server.has(step.to) && !server.has(step.from));
}

function rewriteFolderPaths(accountId, moves) {
  const ordered = (Array.isArray(moves) ? moves : [])
    .filter((move) => move && move.from && move.to && move.from !== move.to)
    .sort((a, b) => b.from.length - a.from.length || String(b.from).localeCompare(String(a.from)));
  return transaction(() => {
    const moved = [];
    const skipped = [];
    for (const move of ordered) {
      const source = get("SELECT * FROM folders WHERE account_id = ? AND path = ?", [accountId, move.from]);
      if (!source) {
        skipped.push({ from: move.from, to: move.to, reason: "missing" });
        continue;
      }
      const dest = get("SELECT path FROM folders WHERE account_id = ? AND path = ?", [accountId, move.to]);
      if (dest) {
        skipped.push({ from: move.from, to: move.to, reason: "collision" });
        continue;
      }
      run(
        "UPDATE folders SET path = ?, name = ? WHERE account_id = ? AND path = ?",
        [move.to, move.name || source.name, accountId, move.from]
      );
      run(
        "UPDATE messages SET folder_path = ? WHERE account_id = ? AND folder_path = ?",
        [move.to, accountId, move.from]
      );
      run("UPDATE gmail_aliases SET folder_path = ? WHERE account_id = ? AND folder_path = ?", [move.to, accountId, move.from]);
      run("UPDATE gmail_sync SET folder_path = ? WHERE account_id = ? AND folder_path = ?", [move.to, accountId, move.from]);
      moved.push({ from: move.from, to: move.to });
    }
    return { moved, skipped };
  });
}

function recentInbox(limit) {
  if (!db) return [];
  const n = Math.min(Math.max(Number(limit) || 20, 1), 40);
  const columns = `m.id, m.account_id, m.subject, m.snippet, m.from_addr, m.date_iso,
            m.unread, m.starred, m.has_attachments, m.thread_id, m.folder_path`;
  const inbox = all(
    `SELECT ${columns}
     FROM messages m
     JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path
     WHERE f.well_known = 'inbox'
     ORDER BY m.list_sort_ts DESC
     LIMIT ?`,
    [n]
  );
  if (inbox.length) return inbox.map(inboxRow);
  return all(
    `SELECT id, account_id, subject, snippet, from_addr, date_iso,
            unread, starred, has_attachments, thread_id, folder_path
     FROM messages
     WHERE lower(folder_path) IN ('inbox', 'inbox/')
     ORDER BY list_sort_ts DESC
     LIMIT ?`,
    [n]
  ).map(inboxRow);
}

function gmailMigrationBlockers(accountId) {
  return all("SELECT * FROM mail_actions WHERE account_id = ? AND (phase IN ('accepted', 'publishing') OR receipt IN ('unknown', 'superseded'))", [accountId]).filter(row => {
    if (["accepted", "publishing"].includes(row.phase)) return true;
    let kind; try { kind = JSON.parse(row.intent_json).kind; } catch { return true; }
    if (["read", "star"].includes(kind)) return row.receipt !== "superseded" && flagHeld(row.message_id, kind);
    return true;
  }).length
    + all("SELECT id FROM scheduled_sends WHERE account_id = ? AND status = 'sending'", [accountId]).length;
}

function folderWriteBlockers(accountId) {
  return gmailMigrationBlockers(accountId)
    + get("SELECT COUNT(*) n FROM messages WHERE account_id = ? AND draft_pending = 1", [accountId]).n;
}

function enableGmail(accountId) {
  return transaction(() => {
    assertAccountPresent(accountId);
    if (gmailMigrationBlockers(accountId)) throw Object.assign(new Error("Finish or resolve pending mail actions before migrating Gmail."), { code: "conflict" });
    const account = accountById(accountId);
    if (account.mail_transport === "gmail_api") return 0;
    let generation;
    do { generation = crypto.randomInt(1, 2147483647); }
    while (get("SELECT 1 FROM messages WHERE account_id = ? AND uid_validity = ? LIMIT 1", [accountId, generation]));
    run("UPDATE accounts SET mail_transport = 'gmail_api', gmail_generation = ? WHERE id = ?", [generation, accountId]);
    run("DELETE FROM imap_dispositions WHERE account_id = ?", [accountId]);
    run(`UPDATE messages SET replied = NULL, forwarded = NULL,
      disposition_provider_replied = NULL, disposition_provider_forwarded = NULL WHERE account_id = ?`, [accountId]);
    // Unuploaded edits have a newer RFC id than their old server copy. Keep their
    // content/revision, but never guess which old server draft may be replaced.
    const pending = get("SELECT COUNT(*) AS n FROM messages WHERE account_id = ? AND draft_pending = 1 AND uid > 0", [accountId]).n;
    run("UPDATE messages SET uid = 0, uid_validity = 0, gmail_id = NULL WHERE account_id = ? AND draft_pending = 1", [accountId]);
    return pending;
  });
}

function setMailTransport(accountId, value) {
  if (!["imap", "gmail_api"].includes(value)) throw new Error("Unsupported mail transport.");
  transaction(() => run("UPDATE accounts SET mail_transport = ? WHERE id = ?", [value, accountId]));
}

function gmailMap(accountId, providerId) {
  return get("SELECT * FROM gmail_messages WHERE account_id = ? AND provider_id = ?", [accountId, providerId]);
}

function gmailLabelMemberships(rows) {
  const accounts = new Map(), result = new Map();
  for (const row of rows) {
    if (!row.gmail_id) continue;
    if (!accounts.has(row.account_id)) accounts.set(row.account_id, new Set());
    accounts.get(row.account_id).add(row.gmail_id);
  }
  for (const [accountId, providerIds] of accounts) {
    const ids = [...providerIds];
    for (let offset = 0; offset < ids.length; offset += 400) {
      const page = ids.slice(offset, offset + 400);
      for (const row of all(`SELECT provider_id, labels_json FROM gmail_messages
        WHERE account_id = ? AND provider_id IN (${page.map(() => "?").join(",")})`, [accountId, ...page])) {
        result.set(JSON.stringify([accountId, row.provider_id]), row);
      }
    }
  }
  return result;
}

function rememberGmail(accountId, message) {
  return transaction(() => {
    assertAccountPresent(accountId);
    let row = gmailMap(accountId, message.providerId);
    if (!row) {
      const uid = get("SELECT COALESCE(MAX(local_uid), 0) + 1 AS uid FROM gmail_messages WHERE account_id = ?", [accountId]).uid;
      if (!Number.isSafeInteger(uid) || uid <= 0) throw new Error("Gmail local identity space is exhausted.");
      run("INSERT INTO gmail_messages (account_id, provider_id, local_uid) VALUES (?, ?, ?)", [accountId, message.providerId, uid]);
      row = gmailMap(accountId, message.providerId);
    }
    const patch = {};
    if (message.providerThreadId) patch.thread_id = message.providerThreadId;
    if (message.providerDraftId) patch.draft_id = message.providerDraftId;
    if (Array.isArray(message.labelIds)) patch.labels_json = JSON.stringify(message.labelIds);
    if (Object.hasOwn(message, "priorTrashLabels")) patch.trash_labels_json = message.priorTrashLabels == null ? null : JSON.stringify(message.priorTrashLabels);
    updateChanged("gmail_messages", patch, "account_id = ? AND provider_id = ?", [accountId, message.providerId]);
    return gmailMap(accountId, message.providerId);
  });
}

function gmailAlias(accountId, folderPath, uid, validity) {
  const generation = accountById(accountId)?.gmail_generation;
  if (Number(validity) === generation) {
    return get("SELECT * FROM gmail_messages WHERE account_id = ? AND local_uid = ?", [accountId, uid]);
  }
  return get(`SELECT g.* FROM gmail_aliases a JOIN gmail_messages g
    ON g.account_id = a.account_id AND g.provider_id = a.provider_id
    WHERE a.account_id = ? AND a.folder_path = ? AND a.uid = ? AND a.uid_validity = ?`, [accountId, folderPath, uid, validity]);
}

function bindGmailAlias(row, providerId) {
  return transaction(() => {
    assertAccountPresent(row.account_id);
    if (row.uid > 0) {
      const prior = get("SELECT provider_id FROM gmail_aliases WHERE account_id = ? AND folder_path = ? AND uid = ? AND uid_validity = ?", [row.account_id, row.folder_path, row.uid, row.uid_validity]);
      if (prior && prior.provider_id !== providerId) throw Object.assign(new Error("Cached Gmail identity is ambiguous. No mail was changed."), { code: "gmail_identity_ambiguous", operationIssued: false });
      if (!prior) run("INSERT INTO gmail_aliases (account_id, folder_path, uid, uid_validity, provider_id) VALUES (?, ?, ?, ?, ?)", [row.account_id, row.folder_path, row.uid, row.uid_validity, providerId]);
    }
    updateChanged("messages", { gmail_id: providerId }, "id = ? AND draft_pending = 0", [row.id]);
  });
}

function gmailLegacy(accountId, rfcMessageId, folderPath) {
  if (!rfcMessageId) return [];
  return all(`SELECT * FROM messages WHERE account_id = ? AND rfc_message_id = ? AND gmail_id IS NULL
    ${folderPath ? "AND folder_path = ?" : ""}`, [accountId, rfcMessageId, ...(folderPath ? [folderPath] : [])]);
}

function applyGmailMessage(accountId, folderPaths, message) {
  return transaction(() => {
    const mapping = rememberGmail(accountId, message), account = accountById(accountId);
    if (message.legacyVerified) {
      // The provider's unique RFC match covers all label copies, including
      // folders no longer present in the live membership (for example Trash).
      const legacy = gmailLegacy(accountId, message.rfcMessageId).filter(row => !row.draft_pending);
      const seen = new Set();
      for (const row of legacy) {
        if (seen.has(row.folder_path)) throw Object.assign(new Error("Multiple cached Gmail messages match this identity. Cached work was retained."), { code: "gmail_identity_ambiguous" });
        seen.add(row.folder_path);
      }
      for (const row of legacy) bindGmailAlias(row, message.providerId);
    }
    for (const folderPath of folderPaths) {
      let found = get("SELECT * FROM messages WHERE account_id = ? AND folder_path = ? AND gmail_id = ?", [accountId, folderPath, message.providerId]);
      if (!found && message.legacyVerified) {
        const candidates = gmailLegacy(accountId, message.rfcMessageId, folderPath);
        if (candidates.length > 1) throw Object.assign(new Error("Multiple cached Gmail messages match this identity. Cached work was retained."), { code: "gmail_identity_ambiguous" });
        found = candidates[0];
      }
      if (found?.draft_pending || (found && messageHeld(found.id))) continue;
      if (found) bindGmailAlias(found, message.providerId);
      const complete = found?.body_complete && !message.bodyComplete;
      const attachments = found?.is_draft && localOutgoingAttachments(found.attachments_json);
      const input = { ...message, id: found?.id || newMessageId(), accountId, folderPath, uid: mapping.local_uid,
        uidValidity: account.gmail_generation, threadId: found?.thread_id || message.threadId,
        ...(complete ? { htmlBody: found.html_body, textBody: found.text_body, bodyComplete: true, bodyWarning: message.bodyWarning || found.body_warning,
          decoding: require("./mime-decoding").parse(found.decoding_json),
          ...retainedFollowupHeaders(found, message),
          ...(found.uid === mapping.local_uid && found.uid_validity === account.gmail_generation
            ? { dsnRedraft: dsnForRetainedBody(found, message) } : {}) } : {}),
        ...(attachments ? { attachments, hasAttachments: hasOutgoingFileAttachments(attachments) } : {}) };
      if (!found) insertMessageRecord(input);
      else {
        const patch = { uid: input.uid, uid_validity: input.uidValidity, subject: input.subject || "", snippet: input.snippet || found.snippet,
          from_addr: input.from || "", from_display_name: typeof input.fromDisplayName === "string" ? input.fromDisplayName : null,
          from_address: senderHeader.bareAddress(input.fromAddress) || senderHeader.bareAddress(input.from) || null,
          to_json: JSON.stringify(input.to || []), cc_json: JSON.stringify(input.cc || []), bcc_json: JSON.stringify(input.bcc || []),
          rfc_message_id: input.rfcMessageId || null, in_reply_to: input.inReplyTo || null,
          date_iso: input.date, date_source: input.dateSource || null, list_sort_ts: input.listSortTs, unread: input.unread ? 1 : 0, starred: input.starred ? 1 : 0,
          is_draft: input.isDraft ? 1 : 0, html_body: input.htmlBody || null, text_body: input.textBody || null,
          has_attachments: input.hasAttachments ? 1 : 0, attachments_json: JSON.stringify(input.attachments || []),
          body_complete: input.bodyComplete ? 1 : 0, body_warning: input.bodyWarning || null, recipient_headers_json: JSON.stringify(input.recipientHeaders || {}),
          ...(input.listUnsubscribe != null ? { list_unsubscribe_json: JSON.stringify(input.listUnsubscribe) } : {}),
          decoding_json: require("./mime-decoding").serialize(input.decoding),
          ...(input.dsnRedraft || found.dsn_redraft_json ? { dsn_redraft_json: dsn.forFolder(input.dsnRedraft,
            input.dsnRedraft && folderByPath(accountId, folderPath)?.well_known) } : {}),
          ...require("./reply-forward-state").patch(input) };
        if (flagHeld(found.id, "read")) delete patch.unread;
        if (flagHeld(found.id, "star")) delete patch.starred;
        const indexed = Object.entries(patch).some(([key, value]) => INDEXED_PATCH.has(key) && found[key] !== value);
        updateChanged("messages", patch, "id = ?", [found.id]); if (indexed) indexText(found.id);
      }
      updateChanged("messages", { gmail_id: message.providerId,
        reply_inference_eligible: typeof message.replyInferenceEligible === "boolean" ? Number(message.replyInferenceEligible) : null,
        disposition_provider_replied: typeof message.replied === "boolean" ? Number(message.replied) : null,
        disposition_provider_forwarded: typeof message.forwarded === "boolean" ? Number(message.forwarded) : null }, "id = ?", [input.id]);
    }
    // Confirmed local proof is keyed by provider identity, independent of RFC headers.
    refreshGmailDisposition(accountId, message.rfcMessageId, message.providerId);
    refreshGmailDisposition(accountId, message.rfcMessageId);
    refreshGmailDisposition(accountId, message.inReplyTo);

  });
}

// Strict single RFC Message-ID only: no subject, thread or References guesses.
function singleMessageId(value) {
  return typeof value === "string" && /^<[^<>\s@]+@[^<>\s@]+>$/.test(value) ? value : null;
}

function captureDisposition(accountId, input) {
  if (accountById(accountId)?.mail_transport !== "gmail_api") return imapDispositions.capture(accountId, input);
  const kind = input?.kind === "forward" ? "forwarded" : ["reply", "all"].includes(input?.kind) ? "replied" : null;
  const row = kind && messageById(input.sourceMessageId);
  const account = accountById(accountId);
  if (!row || row.account_id !== accountId || row.is_draft || account?.mail_transport !== "gmail_api") return null;
  // The explicit source, not thread membership or an RFC guess, proves which
  // provider message was answered. Reject stale/unbound cache identities.
  if (!row.gmail_id || row.uid_validity !== account.gmail_generation || gmailMap(accountId, row.gmail_id)?.local_uid !== row.uid) return null;
  const parent = input.inReplyTo == null || input.inReplyTo === "" ? null : input.inReplyTo;
  if (kind === "replied" && parent !== (row.rfc_message_id || null)) return null;
  return { accountId, generation: account.gmail_generation, providerId: row.gmail_id, kind };
}

function confirmDisposition(accountId, proof) {
  if (proof?.transport === "imap") return imapDispositions.confirm(accountId, proof);
  if (!proof || proof.accountId !== accountId || !["replied", "forwarded"].includes(proof.kind)
      || accountById(accountId)?.mail_transport !== "gmail_api"
      || proof.generation !== accountById(accountId).gmail_generation) return;
  transaction(() => {
    run(`INSERT INTO gmail_dispositions(account_id, provider_id, ${proof.kind}) VALUES (?, ?, 1)
      ON CONFLICT(account_id, provider_id) DO UPDATE SET ${proof.kind} = 1 WHERE ${proof.kind} != 1`, [accountId, proof.providerId]);
    for (const row of gmailCopies(accountId, proof.providerId, { headersOnly: true })) refreshGmailDisposition(accountId, row.rfc_message_id, proof.providerId);
  });
}

function refreshGmailDisposition(accountId, rfc, providerId) {
  const valid = singleMessageId(rfc);
  const columns = "id, rfc_message_id, gmail_id, disposition_provider_replied, disposition_provider_forwarded";
  const targets = providerId ? all(`SELECT ${columns} FROM messages WHERE account_id = ? AND gmail_id = ? AND is_draft = 0`, [accountId, providerId])
    : valid ? all(`SELECT ${columns} FROM messages WHERE account_id = ? AND rfc_message_id = ? AND gmail_id IS NOT NULL AND is_draft = 0`, [accountId, valid]) : [];
  if (!targets.length) return;
  const unique = valid && get("SELECT COUNT(DISTINCT CASE WHEN gmail_id IS NOT NULL THEN 'gmail:' || gmail_id ELSE 'local:' || id END) AS n FROM messages WHERE account_id = ? AND rfc_message_id = ? AND is_draft = 0", [accountId, valid]).n === 1;
  const sent = unique && get(`SELECT 1 FROM messages m JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path
    WHERE m.account_id = ? AND m.in_reply_to = ? AND m.gmail_id IS NOT NULL AND m.gmail_id != ?
      AND m.is_draft = 0 AND m.reply_inference_eligible = 1 AND f.well_known = 'sentitems' LIMIT 1`, [accountId, valid, targets[0].gmail_id]);
  if (sent) run(`INSERT INTO gmail_dispositions(account_id, provider_id, inferred) VALUES (?, ?, 1)
    ON CONFLICT(account_id, provider_id) DO UPDATE SET inferred = 1 WHERE inferred != 1`, [accountId, targets[0].gmail_id]);
  for (const row of targets) {
    const evidence = get("SELECT * FROM gmail_dispositions WHERE account_id = ? AND provider_id = ?", [accountId, row.gmail_id]);
    // Existing explicit provider booleans win. Gmail's usual null can be enriched.
    const patch = {
      replied: row.disposition_provider_replied ?? (evidence?.replied || unique && evidence?.inferred ? 1 : null),
      forwarded: row.disposition_provider_forwarded ?? (evidence?.forwarded ? 1 : null),
    };
    updateChanged("messages", patch, "id = ?", [row.id]);
  }
}

function gmailIdentityCopies(accountId, { gmail_id: providerId, rfc_message_id: rfcMessageId }) {
  if (providerId) return all("SELECT id FROM messages WHERE account_id = ? AND gmail_id = ?", [accountId, providerId]);
  if (!rfcMessageId) return [];
  return all("SELECT id FROM messages WHERE account_id = ? AND rfc_message_id = ? AND gmail_id IS NULL", [accountId, rfcMessageId]);
}

function gmailCopies(accountId, providerId, { headersOnly = false } = {}) {
  return all(`SELECT ${headersOnly ? metadataColumns("messages") : "*"} FROM messages WHERE account_id = ? AND gmail_id = ?`, [accountId, providerId]);
}

function pruneGmailCopies(accountId, providerId, livePaths) {
  transaction(() => {
    for (const row of gmailCopies(accountId, providerId)) {
      if (livePaths.includes(row.folder_path) || row.draft_pending || messageHeld(row.id)) continue;
      forgetIndex(row.id); run("DELETE FROM messages WHERE id = ?", [row.id]);
    }
  });
}

function gmailSyncState(accountId, folderPath, next) {
  if (next === undefined) {
    try { return JSON.parse(get("SELECT state_json FROM gmail_sync WHERE account_id = ? AND folder_path = ?", [accountId, folderPath])?.state_json || "{}"); } catch { return {}; }
  }
  transaction(() => {
    assertAccountPresent(accountId);
    const json = JSON.stringify(next);
    const previous = get("SELECT state_json FROM gmail_sync WHERE account_id = ? AND folder_path = ?", [accountId, folderPath]);
    if (previous) updateChanged("gmail_sync", { state_json: json }, "account_id = ? AND folder_path = ?", [accountId, folderPath]);
    else run("INSERT INTO gmail_sync (account_id, folder_path, state_json) VALUES (?, ?, ?)", [accountId, folderPath, json]);
    let counts = get("SELECT total, unread FROM mail_folder_counts WHERE account_id = ? AND folder_path = ?", [accountId, folderPath]);
    if (!counts) {
      counts = { total: countMessages({ accountId, folderPath }), unread: countMessages({ accountId, folderPath, filterUnread: true }) };
      run("INSERT INTO mail_folder_counts (account_id, folder_path, total, unread) VALUES (?, ?, ?, ?)",
        [accountId, folderPath, counts.total, counts.unread]);
    }
    const folder = folderByPath(accountId, folderPath);
    const patch = { uid_validity: accountById(accountId).gmail_generation, window_done: next.complete ? 1 : 0,
      sync_horizon_days: next.horizonDays ?? null, total: counts.total, unread: counts.unread };
    if (previous?.state_json !== json || Object.entries(patch).some(([key, value]) => folder?.[key] !== value)) patch.synced_at = Date.now();
    updateChanged("folders", patch,
    "account_id = ? AND path = ?", [accountId, folderPath]);
  });
  observedSync.set(JSON.stringify([accountId, folderPath, accountById(accountId).gmail_generation]), Date.now());
}

function notificationState(accountId, next) {
  if (next === undefined) {
    return JSON.parse(get("SELECT state_json FROM mail_notification_state WHERE account_id = ?", [accountId])?.state_json || "{}");
  }
  transaction(() => {
    assertAccountPresent(accountId);
    run("INSERT INTO mail_notification_state (account_id, state_json) VALUES (?, ?) ON CONFLICT(account_id) DO UPDATE SET state_json = excluded.state_json",
      [accountId, JSON.stringify(next)]);
  });
}

function recipientHeaderRows(after = "", limit = 128) {
  return all(`SELECT account_id, id, gmail_id, from_addr, from_address, from_display_name, to_json, cc_json, bcc_json, list_sort_ts, is_draft
    FROM messages WHERE is_draft = 0 AND id > ? ORDER BY id LIMIT ?`, [after, limit]);
}

const BODY_METADATA_BATCH_IDS = 64;
const BODY_METADATA_SLICE_MS = 8;

async function ensureBodyMetadata(operation) {
  const total = internal(() => get("SELECT COUNT(*) AS n FROM messages WHERE has_body IS NULL").n);
  let completed = 0;
  reportStartup({ phase: "body-backfill", completed, total });
  while (true) {
    assertOpening(operation);
    const rows = internal(() => all("SELECT id FROM messages WHERE has_body IS NULL ORDER BY id LIMIT ?", [BODY_METADATA_BATCH_IDS]));
    if (!rows.length) return;
    let processed = 0;
    internal(() => transaction(() => {
      const began = performance.now();
      for (const row of rows) {
        run(`UPDATE messages SET has_body = (COALESCE(trim(html_body, ${BODY_SPACE}), '') != ''
          OR COALESCE(trim(text_body, ${BODY_SPACE}), '') != '') WHERE id = ? AND has_body IS NULL`, [row.id]);
        processed++;
        if (performance.now() - began >= BODY_METADATA_SLICE_MS) break;
      }
    }));
    completed += processed;
    reportStartup({ phase: "body-backfill", completed, total });
    await new Promise(resolve => setImmediate(resolve));
  }
}

function recipientHeaderStamp() {
  return `${storeGeneration}:${get("SELECT value FROM recipient_revision WHERE id = 1").value}`;
}

function recipientHeaderChanges(after, through, limit = 128) {
  return all(`SELECT c.id, c.revision, m.account_id, m.gmail_id, m.from_addr, m.from_address,
    m.from_display_name, m.to_json, m.cc_json, m.bcc_json, m.list_sort_ts, m.is_draft,
    CASE WHEN m.id IS NULL THEN 1 ELSE 0 END AS removed
    FROM (SELECT id, revision FROM recipient_changes WHERE revision > ? AND revision <= ? ORDER BY revision LIMIT ?) c
    LEFT JOIN messages m ON m.id = c.id ORDER BY c.revision`, [after, through, limit]);
}

function gmailVerifyPage(accountId, folderPath, beforeUid = 0) {
  return all(`SELECT DISTINCT gmail_id, uid FROM messages WHERE account_id = ? AND folder_path = ?
    AND gmail_id IS NOT NULL AND uid > 0 ${beforeUid > 0 ? "AND uid < ?" : ""} ORDER BY uid DESC LIMIT 20`,
  [accountId, folderPath, ...(beforeUid > 0 ? [beforeUid] : [])]);
}

function gmailReplyBackfillPage(accountId, folderPath) {
  // The committed MIME inspection marker is the durable queue position. A
  // failure leaves the candidate eligible for retry; inspected reactions and
  // malformed MIME leave the queue without ever implying a reply.
  return all(`SELECT m.id, m.gmail_id FROM messages m
    JOIN accounts a ON a.id = m.account_id AND a.mail_transport = 'gmail_api' AND a.gmail_generation = m.uid_validity
    JOIN folders f ON f.account_id = m.account_id AND f.path = m.folder_path AND f.provider_id = 'SENT'
    JOIN gmail_messages g ON g.account_id = m.account_id AND g.provider_id = m.gmail_id AND g.local_uid = m.uid
    WHERE m.account_id = ? AND m.folder_path = ? AND m.reply_inference_eligible IS NULL
      AND m.is_draft = 0 AND m.in_reply_to IS NOT NULL AND m.draft_pending = 0 AND m.uid > 0
      AND NOT EXISTS (SELECT 1 FROM mail_actions h WHERE h.message_id = m.id
        AND (h.phase IN ('accepted', 'publishing') OR (h.phase = 'closed' AND h.receipt = 'unknown'))
        AND CASE WHEN json_valid(h.intent_json) THEN json_extract(h.intent_json, '$.kind') END = 'remove')
    ORDER BY m.uid DESC LIMIT 20`, [accountId, folderPath]);
}

module.exports = {
  imapDispositions,
  captureDisposition, confirmDisposition, refreshDisposition(messageId, provider) {
    transaction(() => {
      const row = messageById(messageId);
      if (!row) return;
      if (accountById(row.account_id)?.mail_transport !== "gmail_api") return imapDispositions.refresh(messageId, provider);
      if (provider) updateChanged("messages", { disposition_provider_replied: typeof provider.replied === "boolean" ? Number(provider.replied) : null,
        disposition_provider_forwarded: typeof provider.forwarded === "boolean" ? Number(provider.forwarded) : null }, "id = ?", [messageId]);
      refreshGmailDisposition(row.account_id, row.rfc_message_id, row.gmail_id);
    });
  },
  timeline: require("../timeline/storage").createStore({ run, get, all, transaction }),
  timelineSearch: query => searchMessages(query, { headersOnly: true, timelineLimit: true }),
  timelineMessage: id => get(`SELECT ${metadataColumns("messages")} FROM messages WHERE id = ?`, [id]),
  timelineThread: (accountId, threadId) => all(`SELECT ${metadataColumns("messages")} FROM messages WHERE account_id = ? AND thread_id = ? ORDER BY list_sort_ts ASC, id ASC LIMIT 1001`, [accountId, threadId]),
  mailTemplates(accountId) {
    return all("SELECT id, name, subject, html_body AS htmlBody FROM mail_templates WHERE account_id = ? ORDER BY name COLLATE NOCASE, id", [accountId]);
  },
  saveMailTemplate(accountId, { id, name, subject, htmlBody }) {
    return transaction(() => {
      assertAccountPresent(accountId);
      if (id) {
        if (!get("SELECT 1 FROM mail_templates WHERE account_id = ? AND id = ?", [accountId, id])) {
          throw new Error("This template is no longer available in this mailbox.");
        }
        run("UPDATE mail_templates SET name = ?, subject = ?, html_body = ? WHERE account_id = ? AND id = ?",
          [name, subject, htmlBody, accountId, id]);
      } else {
        if (get("SELECT COUNT(*) AS n FROM mail_templates WHERE account_id = ?", [accountId]).n >= 50) {
          throw new Error("This mailbox has reached its limit of 50 templates.");
        }
        id = crypto.randomUUID();
        run("INSERT INTO mail_templates (account_id, id, name, subject, html_body) VALUES (?, ?, ?, ?, ?)",
          [accountId, id, name, subject, htmlBody]);
      }
      return { id, name, subject, htmlBody };
    });
  },
  deleteMailTemplate(accountId, id) {
    transaction(() => run("DELETE FROM mail_templates WHERE account_id = ? AND id = ?", [accountId, id]));
  },
  notificationState,
  enableGmail, setMailTransport, gmailMigrationBlockers, folderWriteBlockers, gmailMap, gmailLabelMemberships, rememberGmail, gmailAlias, bindGmailAlias,
  messageIdentityMetadata: id => get(`SELECT id, account_id, folder_path, uid, uid_validity, is_draft, draft_pending,
    gmail_id, rfc_message_id, body_complete, body_warning FROM messages WHERE id = ?`, [id]),
  gmailIdentityCopies, gmailLegacy, applyGmailMessage, gmailCopies, pruneGmailCopies, gmailSyncState, gmailVerifyPage, gmailReplyBackfillPage,
  open,
  close,
  indexProgress: () => ({ ...indexState }),
  startupProgress: () => ({ ...startupState }),
  subscribeStartupProgress(listener) {
    if (typeof listener !== "function") throw new TypeError("Startup progress requires a callback.");
    startupListeners.add(listener);
    return () => startupListeners.delete(listener);
  },
  subscribeIndexProgress(listener) {
    if (typeof listener !== "function") throw new TypeError("Index progress requires a callback.");
    indexListeners.add(listener);
    return () => indexListeners.delete(listener);
  },
  checkpoint: () => storage && !storage.initialized ? Promise.reject(openingError())
    : storage ? storage.checkpoint() : Promise.resolve(),
  hasAccounts,
  isReady,
  listAccountRows,
  captureSyntheticInbox,
  accountById,
  accountByEmail,
  insertAccount,
  updateAccountLogin,
  saveSendAs,
  saveAccountLabel,
  setAuthError,
  clearAuthError,
  removeAccount,
  replaceFolders,
  planImapPathMove,
  confirmedImapRenames,
  rewriteFolderPaths,
  foldersFor,
  folderByPath,
  folderByWellKnown,
  pathsForKey,
  primaryMailboxes,
  applyFolderSync,
  applyFolderSyncAsync,
  missingUidsFor,
  uidsFor,
  flagUidsFor,
  messageByUid,
  messageByRfc,
  cachedParentCandidates,
  uniqueSentByRfc,
  readerChecklistItems,
  addReaderChecklistItem,
  setReaderChecklistItem,
  removeReaderChecklistItem,
  sentFollowupSources,
  sentFollowupReplies,
  allSentFollowups,
  sentFollowupById,
  hasDueSentFollowup,
  saveSentFollowup,
  deleteSentFollowup,
  allPersonalFollowups,
  personalFollowupById,
  savePersonalFollowup,
  deletePersonalFollowup,
  clearFollowupWithReply,
  followupHistory,
  followupReceiptById,
  pruneMissing,
  insertMessage,
  searchMessages,
  inspectSearchTokens,
  selectBotHeaders,
  messageStats,
  messageById,
  recipientHeaderRows,
  recipientHeaderStamp,
  recipientHeaderChanges,
  draftRevision,
  messagesByThread,
  threadMembership,
  updateMessage,
  deleteMessage,
  selectMessages,
  countMessages,
  messageSummary,
  mailInvalidations,
  countInFolder,
  oldestTs,
  inboxUnread,
  draftCount,
  setSnooze,
  clearSnooze,
  snoozeRows,
  saveBlob,
  readBlob, blobVersion,
  saveOp,
  readOp,
  transaction,
  insertMailAction,
  updateMailAction,
  mailActionById,
  mailActionsForMessage, mailActionIdentityStates,
  openMailAction,
  acceptedMailActions,
  publishingMailActions,
  acceptedAccountIds,
  maxActionGeneration,
  maxActionGenerations,
  messageHeld,
  recentForAi,
  recentInWellKnown,
  recentInbox,
  listSignatures,
  signatureById,
  signatureDefaults,
  listSignatureDomains,
  saveSignature,
  deleteSignature,
  scheduledById,
  claimScheduled,
  acceptScheduled,
  failScheduled,
  recoverScheduled,
  scheduledToDraft,
  insertScheduled,
  listScheduled,
  scheduledOverview,
  hasOutgoingFileAttachments,
  hasListFileAttachments,
  dueScheduled,
  deleteScheduled,
  markScheduledFailed,
  setScheduledSendAt,
  noteScheduledWarning,
  jsonList,
  newMessageId,
  newInboxRuleId,
  listInboxRules,
  inboxRuleById,
  countInboxRules,
  saveInboxRule,
  deleteInboxRule,
  resetInboxRuleWatermarks,
  WELL_TO_KEY,
  file: () => filePath,
};

const mainEntry = "morrow://local/renderer/index.html";
const rendererEntries = [mainEntry, ...["reader", "compose", "translate"].map(role => mainEntry + "?role=" + role)];
const aiSetupEntry = "morrow://local/renderer/ai-setup.html";
const receiptEntry = "morrow://local/renderer/receipt-pdf-preview.html";
const bridge = window.webkit.messageHandlers.morrow;

const EVENT_CHANNELS = [
  "timeline:progress",
  "host:updatePrepareForInstall",
  "host:updateResume",
  "host:updateState",
  "mail:accountsUpdated",
  "mail:localFoldersUpdated",
  "mail:folderManagementChanged",
  "mail:emailsUpdated",
  "mail:notificationClicked",
  "mail:bodyUpdated",
  "mail:attachmentProgress",
  "mail:actionsSettled",
  "mail:syncStatus",
  "mail:bodySyncStatus",
  "mail:translate:event",
  "translate:update",
  "aiDraftWrite:event",
  "emailBrain:updated",
  "emailBrain:refreshState",
  "emailBrain:rebuildState",
  "emailBrain:scheduleFired",
  "nativeAgent:homeUpdated",
  "host:menuAction",
  "app:confirmQuitScheduled",
  "app:dismissQuitScheduled",
  "compose:requestClose",
  "reader:openFailed",
];
const EVENT_SET = new Set(EVENT_CHANNELS);
const DEFAULT_MAX_PAYLOAD_BYTES = 4096;
const MEDIUM_MAX_PAYLOAD_BYTES = 262_144;
const MEDIUM_PAYLOAD_CHANNELS = new Set([
  "calendar:list",
  "emailBrain:fixCategory",
  "emailBrain:fixItem",
  "mail:listFromCache",
]);
const LARGE_MAX_PAYLOAD_BYTES = 38_000_000;
const LARGE_PAYLOAD_CHANNELS = new Set([
  "compose:open",
  "compose:setTitle",
  "compose:translateSelection",
  "translate:open",
  "translate:report",
  "mail:translateStart",
  "mail:prepareSummary",
  "mail:summarizeEmail",
  "mail:prepareDraft",
  "mail:prepareForward",
  "mail:dsnRedraft",
  "mail:upsertDraft",
  "mail:saveTemplate",
  "mail:upsertSignature",
  "mail:scheduleSend",
  "mail:editScheduled",
  "mail:send",
  "mail:uploadAttachment",
  "mail:previewAttachedMessage",
  "mail:downloadAttachment",
  "mail:downloadAttachmentsZip",
  "mail:attachmentSaveList",
  "mail:fetchAttachmentBytes",
  "mail:previewAttachmentData",
  "mail:openAttachmentExternally",
  "mail:transferToLocal",
  "mail:moveLocalMessage",
  "mail:exportLocalMessage",
  "mail:exportLocalMbox",
  "mail:reviewForwardOriginals",
  "mail:stageForwardOriginals",
  "mail:saveInboxRule",
  "mail:vacationPut",
  "mail-list:copyAsTable",
  "mail:markReadBatch",
  "mail:toggleStarBatch",
  "mail:archiveBatch",
  "mail:deleteBatch",
  "mail:moveToFolder",
  "mail:undoRemoval",
  "mail:restoreScheduled",
  "mail:importGoogleOauth",
  "host:getDebugLog",
  "aiDraftWrite:start",
  "aiDraftWrite:replySuggestions",
  "host:aiSaveConfig",
  "host:aiTest",
  "emailBrain:saveComposeSettings",
  "emailBrain:saveCustomSkill",
  "emailBrain:addWritingRule",
  "emailBrain:setWritingRule",
  "emailBrain:saveCategories",
  "emailBrain:addCategoryViaPrompt",
  "emailBrain:runSkill",
  "morrow:configSetSidebarCollapsedFolders",
  "nativeAgent:chat",
  "nativeAgent:memorySet",
  "nativeAgent:triage",
  "timeline:prepare",
  "timeline:generate",
  "timeline:export",
  "calendar:createEvent",
  "calendar:updateEvent",
  "bot:draftComposeSeed",
  "bot:setupText",
  "reader:privateChecklist",
]);

const GENERIC_INVOKE_SET = new Set([
  "timeline:check",
  "timeline:search",
  "timeline:source",
  "timeline:prepare",
  "timeline:download",
  "timeline:generate",
  "timeline:cancel",
  "timeline:list",
  "timeline:get",
  "timeline:delete",
  "timeline:export",
  "app:getVersion",
  "host:updateGetState",
  "host:updateCheck",
  "host:updateInstall",
  "host:updateManual",
  "config:getTheme",
  "config:setTheme",
  "morrow:configGetAccent",
  "morrow:configSetAccent",
  "morrow:configGetTimeFormat",
  "morrow:configSetTimeFormat",
  "morrow:configGetDateFormat",
  "morrow:configSetDateFormat",
  "morrow:configGetTranslateTargetLanguage",
  "morrow:configSetTranslateTargetLanguage",
  "morrow:configGetConversationViewEnabled",
  "morrow:configSetConversationViewEnabled",
  "morrow:configGetAutoLoadRemoteImages",
  "morrow:configSetAutoLoadRemoteImages",
  "morrow:configGetUndoSendDelaySeconds",
  "morrow:configSetUndoSendDelaySeconds",
  "morrow:configGetSnoozeEffective",
  "morrow:configSetSnoozeEffective",
  "morrow:configGetAiWriteAutoOpenOnReply",
  "morrow:configSetAiWriteAutoOpenOnReply",
  "morrow:configGetShowFolderChips",
  "morrow:configSetShowFolderChips",
  "morrow:configGetSidebarGmailFoldersExpanded",
  "morrow:configSetSidebarGmailFoldersExpanded",
  "morrow:configGetSidebarOutlookFoldersExpanded",
  "morrow:configSetSidebarOutlookFoldersExpanded",
  "morrow:configGetMarkReadCompletesAgentTodos",
  "morrow:configSetMarkReadCompletesAgentTodos",
  "morrow:configGetSidebarCollapsedFolders",
  "morrow:configSetSidebarCollapsedFolders",
  "morrow:configGetSidebarAccountFoldersExpanded",
  "morrow:configSetSidebarAccountFoldersExpanded",
  "morrow:configGetComposeQuoteWidth",
  "morrow:configSetComposeQuoteWidth",
  "morrow:configGetBrainRefreshCadence",
  "morrow:configSetBrainRefreshCadence",
  "morrow:configGetSyncHorizonDays",
  "morrow:configSetSyncHorizonDays",
  "morrow:configGetCompactMessageList",
  "morrow:configSetCompactMessageList",
  "morrow:configGetMailNotificationsEnabled",
  "morrow:configSetMailNotificationsEnabled",
  "morrow:configGetMailNotificationPreview",
  "morrow:configSetMailNotificationPreview",
  "mail:getNotificationSettings",
  "mail:takeNotificationTarget",
  "morrow:configGetDefaultScheduleDelayMinutes",
  "morrow:configSetDefaultScheduleDelayMinutes",
  "morrow:configGetLayoutPanes",
  "morrow:configSetLayoutPanes",
  "morrow:configGetMailView",
  "morrow:configSetMailView",
  "morrow:configGetMailColumnOrder",
  "morrow:configSetMailColumnOrder",
  "morrow:configGetMailColumnWidths",
  "morrow:configSetMailColumnWidths",
  "morrow:configGetMailHiddenColumns",
  "morrow:configSetMailHiddenColumns",
  "morrow:configGetOnboarding",
  "morrow:configSetOnboarding",
  "morrow:configGetChangelogSeen",
  "morrow:configSetChangelogSeen",
  "host:aiGetConfig",
  "host:chatgptStatus",
  "host:chatgptStart",
  "host:chatgptCallback",
  "host:chatgptCancel",
  "host:chatgptSignOut",
  "host:chatgptSelect",
  "host:chatgptPreferences",
  "host:chatgptResumeUsage",
  "host:aiSaveConfig",
  "host:aiTest",
  "host:aiListModels",
  "host:aiConsentStatus",
  "host:aiConsentGrant",
  "host:aiConsentRevoke",
  "compose:translateSelection",
  "mail:listAccounts",
  "mail:localFolders",
  "mail:mboxPick",
  "mail:emlPick",
  "mail:mboxJobs",
  "mail:mboxStatus",
  "mail:mboxStart",
  "mail:mboxCancel",
  "mail:mboxDiscard",
  "mail:manageLocalFolder",
  "mail:transferToLocal",
  "mail:crossMailboxCopy",
  "mail:crossMailboxMove",
  "mail:moveLocalMessage",
  "mail:exportLocalMessage",
  "mail:exportLocalMbox",
  "mail:reviewForwardOriginals",
  "mail:stageForwardOriginals",
  "mail:getComposeContext",
  "emailBrain:getComposeSettings",
  "emailBrain:saveComposeSettings",
  "mail:listImapSmtpPresets",
  "mail:discoverMail",
  "mail:connectImapSmtp",
  "mail:addAccount",
  "mail:migrateGmail",
  "mail:cancelOAuth",
  "mail:oauthStatus",
  "mail:googleOauthStatus",
  "mail:importGoogleOauth",
  "mail:clearGoogleOauth",
  "mail:grantOrganize",
  "mail:grantVacation",
  "mail:vacationGet",
  "mail:vacationPut",
  "mail:listProviderFolders",
  "mail:folderManagement",
  "mail:createProviderFolder",
  "mail:renameProviderFolder",
  "mail:deleteProviderFolder",
  "mail:moveProviderFolder",
  "mail:moveFolder",
  "mail:modifyMessageLabels",
  "mail:moveProviderMessage",
  "mail:listInboxRules",
  "mail:saveInboxRule",
  "mail:deleteInboxRule",
  "mail:grantRules",
  "mail:removeAccount",
  "mail:setAccountLabel",
  "mail:setOnline",
  "calendar:status",
  "calendar:connect",
  "calendar:list",
  "calendar:createEvent",
  "calendar:updateEvent",
  "calendar:deleteEvent",
  "mail:listFromCache",
  "mail:getSyncStatus",
  "mail:getBodySyncStatus",
  "mail:getIncompleteBodyTarget",
  "mail:listFromNetwork",
  "host:getDebugLog",
  "mail:openEmail",
  "mail:unsubscribe",
  "mail:readCachedBody",
  "mail:sentFollowups",
  "mail:prepareDraft",
  "mail:prepareForward",
  "mail:dsnRedraft",
  "mail:markRead",
  "mail:markReadBatch",
  "mail:toggleStar",
  "mail:toggleStarBatch",
  "mail:search",
  "mail:searchLocal",
  "mail:searchSender",
  "mail:suggestRecipients",
  "mail:listThreadMessages",
  "mail:downloadAttachment",
  "mail:revealSavedAttachment",
  "mail:downloadAttachmentsZip",
  "mail:attachmentSaveList",
  "mail:fetchAttachmentBytes",
  "mail:previewAttachedMessage",
  "mail:previewAttachmentData",
  "mail:cancelAttachmentRequest",
  "mail:uploadAttachment",
  "mail:openAttachmentExternally",
  "mail:archive",
  "mail:archiveBatch",
  "mail:threadArchive",
  "mail:delete",
  "mail:deleteBatch",
  "mail:threadTrash",
  "mail:moveToFolder",
  "mail:undoRemoval",
  "mail:snoozeThread",
  "mail:unsnoozeThread",
  "mail:listSnoozed",
  "mail:upsertDraft",
  "mail:readDraftWording",
  "mail:send",
  "mail:scheduleSend",
  "mail:listScheduled",
  "mail:cancelScheduled",
  "mail:restoreScheduled",
  "mail:editScheduled",
  "mail:listTemplates",
  "mail:saveTemplate",
  "mail:deleteTemplate",
  "mail:listSignatures",
  "mail:upsertSignature",
  "mail:deleteSignature",
  "mail:translateStart",
  "mail:translateCancel",
  "mail:prepareSummary",
  "mail:summarizeEmail",
  "mail:cancelSummary",
  "aiDraftWrite:start",
  "aiDraftWrite:cancel",
  "aiDraftWrite:replySuggestions",
  "emailBrain:getCached",
  "emailBrain:getRefreshStatus",
  "emailBrain:refresh",
  "emailBrain:rebuild",
  "emailBrain:addWritingRule",
  "emailBrain:setWritingRule",
  "emailBrain:deleteWritingRule",
  "emailBrain:getCategories",
  "emailBrain:saveCategories",
  "emailBrain:addCategoryViaPrompt",
  "emailBrain:fixCategory",
  "emailBrain:fixItem",
  "emailBrain:forgetItem",
  "emailBrain:getSkills",
  "emailBrain:getLibrarySkills",
  "emailBrain:installSkill",
  "emailBrain:removeSkill",
  "emailBrain:saveCustomSkill",
  "emailBrain:deleteCustomSkill",
  "emailBrain:runSkill",
  "emailBrain:setSkillSchedule",
  "emailBrain:deleteSkillSchedule",
  "emailBrain:confirmProposal",
  "emailBrain:dismissProposal",
  "nativeAgent:home",
  "nativeAgent:home:skills",
  "nativeAgent:home:librarySkills",
  "nativeAgent:home:todosCached",
  "nativeAgent:home:refreshTaxonomy",
  "nativeAgent:home:todoUpdate",
  "nativeAgent:home:replyTarget",
  "nativeAgent:learning:list",
  "nativeAgent:learning:forget",
  "nativeAgent:learning:observe",
  "nativeAgent:learning:moveCategory",
  "nativeAgent:getTriage",
  "nativeAgent:triage",
  "nativeAgent:history",
  "nativeAgent:chat",
  "nativeAgent:chatHistory",
  "nativeAgent:chatShow",
  "nativeAgent:memoryGet",
  "nativeAgent:memorySet",
  "bot:getAccess",
  "bot:setupText",
  "bot:setEnabled",
  "bot:setServeHost",
  "bot:mintGrant",
  "bot:configureProactive",
  "bot:rotateGrant",
  "bot:revokeGrant",
  "bot:deleteGrant",
  "bot:probeServe",
  "bot:draftComposeSeed",
  "bot:dismissDraftProposal",
  "compose:open",
  "compose:pullSeed",
  "compose:setTitle",
  "reader:open",
  "reader:pullSeed",
  "reader:copyLocalMessageLink",
  "mail-list:copyAsTable",
  "reader:privateChecklist",
  "reader:clearLocalMessageLink",
  "translate:open",
  "translate:pullSeed",
  "translate:report",
  // Native host channel registered in rust/ipc-bridge/src/registry.rs
  "reader:openExternalLink",
  // macOS smoke-only harness channels (host rejects outside --smoke / --live-smoke)
  "reader:smokeStatus",
  "live:smokeWindowAction",
  "compose:smokeWindow",
  "translate:smokeWindow",
]);

const utf8Encoder = typeof TextEncoder === "function" ? new TextEncoder() : null;
const utf8Scratch = utf8Encoder && typeof utf8Encoder.encodeInto === "function"
  ? new Uint8Array(65536)
  : null;
const UTF8_CHUNK_CHARS = 21844;

function utf8ByteLengthExceeds(str, limit) {
  const len = str.length;
  if (len > limit) return true;
  if (len * 3 <= limit) return false;
  if (utf8Scratch) {
    let bytes = 0;
    let offset = 0;
    while (offset < len) {
      let end = offset + UTF8_CHUNK_CHARS;
      if (end >= len) {
        end = len;
      } else {
        const last = str.charCodeAt(end - 1);
        if (last >= 0xd800 && last <= 0xdbff) end -= 1;
      }
      const chunk = offset === 0 && end === len ? str : str.slice(offset, end);
      bytes += utf8Encoder.encodeInto(chunk, utf8Scratch).written;
      if (bytes > limit) return true;
      offset = end;
    }
    return false;
  }
  let bytes = 0;
  for (let i = 0; i < len; i += 1) {
    const code = str.charCodeAt(i);
    if (code < 0x80) {
      bytes += 1;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff) {
      if (i + 1 < len) {
        const next = str.charCodeAt(i + 1);
        if (next >= 0xdc00 && next <= 0xdfff) {
          bytes += 4;
          i += 1;
        } else {
          bytes += 3;
        }
      } else {
        bytes += 3;
      }
    } else {
      bytes += 3;
    }
    if (bytes > limit) return true;
  }
  return false;
}

const B64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_CHUNK_BYTES = 12288;
const B64_DECODE_CHUNK_CHARS = 65536;
const B64_DECODE_TABLE = (() => {
  const table = new Int8Array(128).fill(-1);
  for (let i = 0; i < B64_ALPHABET.length; i += 1) {
    table[B64_ALPHABET.charCodeAt(i)] = i;
  }
  return table;
})();

function base64ToBytes(raw) {
  if (typeof raw !== "string") throw new Error("Invalid base64 attachment payload");
  if (!raw.length) return new Uint8Array(0);
  let s = raw;
  if (s.length % 4 !== 0 || /[-_\s]/.test(s)) {
    s = s.replace(/\s+/g, "").replace(/-/g, "+").replace(/_/g, "/");
    if (!s.length) return new Uint8Array(0);
    if (s.length % 4 !== 0) {
      if (s.includes("=") || s.length % 4 === 1) {
        throw new Error("Invalid base64 attachment payload");
      }
      s += s.length % 4 === 2 ? "==" : "=";
    }
  }
  if (typeof Uint8Array.fromBase64 === "function") {
    try {
      return Uint8Array.fromBase64(s);
    } catch {
      throw new Error("Invalid base64 attachment payload");
    }
  }
  const len = s.length;
  let pad = 0;
  if (s.charCodeAt(len - 1) === 61) {
    pad = 1;
    if (len >= 2 && s.charCodeAt(len - 2) === 61) pad = 2;
  }
  const outLen = (len / 4) * 3 - pad;
  if (typeof atob === "function") {
    const out = new Uint8Array(outLen);
    let offset = 0;
    try {
      for (let i = 0; i < len; i += B64_DECODE_CHUNK_CHARS) {
        const end = Math.min(i + B64_DECODE_CHUNK_CHARS, len);
        const bin = atob(s.slice(i, end));
        const expected = end < len ? (B64_DECODE_CHUNK_CHARS / 4) * 3 : outLen - offset;
        if (bin.length !== expected) {
          throw new Error("Invalid base64 attachment payload");
        }
        for (let j = 0; j < bin.length; j += 1) {
          out[offset++] = bin.charCodeAt(j);
        }
      }
    } catch {
      throw new Error("Invalid base64 attachment payload");
    }
    if (offset !== outLen) throw new Error("Invalid base64 attachment payload");
    return out;
  }
  const out = new Uint8Array(outLen);
  let outPos = 0;
  for (let i = 0; i < len; i += 4) {
    const c0 = s.charCodeAt(i);
    const c1 = s.charCodeAt(i + 1);
    const c2 = s.charCodeAt(i + 2);
    const c3 = s.charCodeAt(i + 3);
    const a = c0 < 128 ? B64_DECODE_TABLE[c0] : -1;
    const b = c1 < 128 ? B64_DECODE_TABLE[c1] : -1;
    const isLast = i + 4 === len;
    const pad2 = isLast && pad === 2 && c2 === 61;
    const pad3 = isLast && pad >= 1 && c3 === 61;
    const c = pad2 ? 0 : (c2 < 128 ? B64_DECODE_TABLE[c2] : -1);
    const d = pad3 ? 0 : (c3 < 128 ? B64_DECODE_TABLE[c3] : -1);
    if ((a | b | c | d) < 0) {
      throw new Error("Invalid base64 attachment payload");
    }
    const n = (a << 18) | (b << 12) | (c << 6) | d;
    out[outPos++] = (n >> 16) & 255;
    if (!pad2) out[outPos++] = (n >> 8) & 255;
    if (!pad3) out[outPos++] = n & 255;
  }
  return out;
}

function isBase64BufferEnvelope(value) {
  return Boolean(
    value &&
    typeof value === "object" &&
    value.encoding === "base64" &&
    typeof value.data === "string",
  );
}

function decodeBridgeReply(channel, reply) {
  if (!reply || typeof reply !== "object" || reply.success !== true) {
    return reply;
  }
  if (channel === "mail:fetchAttachmentBytes") {
    if (isBase64BufferEnvelope(reply.data)) {
      return { ...reply, data: base64ToBytes(reply.data.data) };
    }
    return reply;
  }
  if (channel === "mail:prepareDraft") {
    const attachments = reply.data?.attachments;
    if (!Array.isArray(attachments)) return reply;
    let changed = false;
    const decoded = attachments.map(att => {
      if (att && typeof att === "object" && isBase64BufferEnvelope(att.bytes)) {
        changed = true;
        return { ...att, bytes: base64ToBytes(att.bytes.data) };
      }
      return att;
    });
    return changed ? { ...reply, data: { ...reply.data, attachments: decoded } } : reply;
  }
  return reply;
}

function bytesToBase64(bytes) {
  if (!bytes.length) return "";
  if (typeof btoa === "function") {
    const chunks = [];
    for (let i = 0; i < bytes.length; i += B64_CHUNK_BYTES) {
      chunks.push(btoa(String.fromCharCode.apply(null, bytes.subarray(i, i + B64_CHUNK_BYTES))));
    }
    return chunks.join("");
  }
  const chunks = [];
  for (let i = 0; i < bytes.length; i += B64_CHUNK_BYTES) {
    const end = Math.min(i + B64_CHUNK_BYTES, bytes.length);
    const out = [];
    for (let j = i; j < end; j += 3) {
      const a = bytes[j];
      const hasB = j + 1 < end;
      const hasC = j + 2 < end;
      const b = hasB ? bytes[j + 1] : 0;
      const c = hasC ? bytes[j + 2] : 0;
      const n = (a << 16) | (b << 8) | c;
      out.push(
        B64_ALPHABET[(n >> 18) & 63],
        B64_ALPHABET[(n >> 12) & 63],
        hasB ? B64_ALPHABET[(n >> 6) & 63] : "=",
        hasC ? B64_ALPHABET[n & 63] : "=",
      );
    }
    chunks.push(out.join(""));
  }
  return chunks.join("");
}

function toUint8Slice(value) {
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }
  const tag = Object.prototype.toString.call(value);
  if (tag === "[object ArrayBuffer]" || tag === "[object SharedArrayBuffer]") {
    return new Uint8Array(value);
  }
  return null;
}

function encodeBridgeValue(value, ancestors) {
  if (value === null || typeof value !== "object") return value;
  const binary = toUint8Slice(value);
  if (binary) return bytesToBase64(binary);
  if (ancestors && ancestors.has(value)) return value;
  if (Array.isArray(value)) {
    const nextAncestors = ancestors || new Set();
    nextAncestors.add(value);
    let changed = false;
    const copy = new Array(value.length);
    for (let i = 0; i < value.length; i += 1) {
      const item = value[i];
      const encoded = encodeBridgeValue(item, nextAncestors);
      if (encoded !== item) changed = true;
      copy[i] = encoded;
    }
    nextAncestors.delete(value);
    return changed ? copy : value;
  }
  if (Object.prototype.toString.call(value) !== "[object Object]") {
    return value;
  }
  const nextAncestors = ancestors || new Set();
  nextAncestors.add(value);
  let changed = false;
  const copy = {};
  for (const key of Object.keys(value)) {
    const prop = value[key];
    const encoded = encodeBridgeValue(prop, nextAncestors);
    if (encoded !== prop) changed = true;
    copy[key] = encoded;
  }
  nextAncestors.delete(value);
  return changed ? copy : value;
}

function request(operation, channel, args = []) {
  if (args.length > 1) return Promise.reject(new TypeError("Invalid payload"));
  const body = { operation, channel };
  if (args.length) body.payload = encodeBridgeValue(args[0] ?? null);
  const cap = LARGE_PAYLOAD_CHANNELS.has(channel)
    ? LARGE_MAX_PAYLOAD_BYTES
    : MEDIUM_PAYLOAD_CHANNELS.has(channel)
      ? MEDIUM_MAX_PAYLOAD_BYTES
      : DEFAULT_MAX_PAYLOAD_BYTES;
  let serialized;
  try {
    serialized = JSON.stringify(body);
  } catch {
    return Promise.reject(new Error("Invalid bridge request"));
  }
  if (typeof serialized !== "string" || utf8ByteLengthExceeds(serialized, cap)) {
    return Promise.reject(new Error("Invalid bridge request"));
  }
  const promise = bridge.postMessage(body).catch(error => { throw new Error(String(error.message ?? error)); });
  if (operation === "invoke" && (channel === "mail:fetchAttachmentBytes" || channel === "mail:prepareDraft")) {
    return promise.then(reply => decodeBridgeReply(channel, reply));
  }
  return promise;
}

if (typeof document !== "undefined") {
  // Prevent <input type="file"> cancel events from bubbling to ancestor <dialog> elements.
  document.addEventListener("cancel", event => {
    const target = event.target;
    if (target && target.tagName === "INPUT" && target.type === "file") {
      event.stopPropagation();
    }
  }, true);
}

if (location.href === receiptEntry) {
  Object.defineProperty(window, "receiptPdf", {
    value: Object.freeze({
      bytes: async () => {
        const data = await request("invoke", "receipt-pdf:bytes");
        if (data === null) return null;
        if (typeof data === "string") return base64ToBytes(data);
        if (Array.isArray(data)) return Uint8Array.from(data);
        throw new TypeError("Invalid receipt PDF payload");
      },
      ready: () => request("invoke", "receipt-pdf:ready"),
      save: () => request("invoke", "receipt-pdf:save"),
      cancel: () => request("invoke", "receipt-pdf:cancel"),
    }),
  });
} else if (location.href === aiSetupEntry) {
  const invoke = (channel, ...args) => request("invoke", channel, args);
  Object.defineProperty(window, "aiSetup", {
    value: Object.freeze({
      get: () => invoke("host:aiGetConfig"),
      save: input => invoke("host:aiSaveConfig", input),
      test: input => invoke("host:aiTest", input),
      listModels: input => invoke("host:aiListModels", input),
      consentStatus: () => invoke("host:aiConsentStatus"),
      consentGrant: input => invoke("host:aiConsentGrant", input),
      consentRevoke: () => invoke("host:aiConsentRevoke"),
      chatgptStatus: () => invoke("host:chatgptStatus"),
      chatgptStart: input => invoke("host:chatgptStart", input),
      chatgptCallback: url => invoke("host:chatgptCallback", url),
      chatgptCancel: () => invoke("host:chatgptCancel"),
      chatgptSignOut: id => invoke("host:chatgptSignOut", id),
      chatgptSelect: id => invoke("host:chatgptSelect", id),
      chatgptPreferences: input => invoke("host:chatgptPreferences", input),
      chatgptResumeUsage: () => invoke("host:chatgptResumeUsage"),
    }),
  });
} else if (rendererEntries.includes(location.href)) {
  const invoke = (channel, ...args) => request("invoke", channel, args);
  const genericInvoke = (channel, ...args) => {
    if (typeof channel !== "string" || !GENERIC_INVOKE_SET.has(channel)) {
      return Promise.reject(new Error("Unsupported channel"));
    }
    return request("invoke", channel, args);
  };
  const baseSubscribe = installFixtureEvents();
  const busListeners = new Map(EVENT_CHANNELS.map(ch => [ch, new Set()]));
  let documentActive = true;

  const emitBus = (channel, data) => {
    const handlers = busListeners.get(channel);
    if (!handlers) return;
    for (const listener of [...handlers]) {
      if (!handlers.has(listener) || !documentActive) continue;
      try {
        listener(data);
      } catch (error) {
        reportError(error);
      }
    }
  };

  Object.defineProperties(window, {
    __morrowDeliverEvents: {
      value(batch) {
        if (!Array.isArray(batch) || !documentActive) return;
        for (const item of batch) {
          if (item && typeof item.channel === "string") {
            emitBus(item.channel, item.payload);
          }
        }
      },
    },
    __morrowLiveTranslateEvent: { value: data => emitBus("mail:translate:event", data) },
    __morrowLiveDraftWriteEvent: { value: data => emitBus("aiDraftWrite:event", data) },
    __morrowLiveUpdateState: { value: data => emitBus("host:updateState", data) },
    __morrowLiveUpdatePrepareForInstall: { value: data => emitBus("host:updatePrepareForInstall", data) },
    __morrowLiveUpdateResume: { value: data => emitBus("host:updateResume", data) },
    __morrowLiveReaderOpenFailed: { value: data => emitBus("reader:openFailed", data) },
  });

  const channelSubs = new Map(EVENT_CHANNELS.map(ch => [ch, { subId: null, pending: false }]));
  const sendUnsubscribe = subId => {
    bridge.postMessage({ operation: "unsubscribe", subscriptionId: subId }).catch(() => {});
  };

  window.addEventListener("pagehide", () => {
    documentActive = false;
    for (const handlers of busListeners.values()) handlers.clear();
    for (const subState of channelSubs.values()) {
      subState.subId = null;
      subState.pending = false;
    }
    bridge.postMessage({ operation: "navigate" }).catch(() => {});
  }, { once: true });

  const subscribe = (channel, handler) => {
    if (!EVENT_SET.has(channel) || typeof handler !== "function" || !documentActive) return () => {};
    const handlers = busListeners.get(channel);
    const subState = channelSubs.get(channel);
    let active = true;
    const listener = data => {
      if (!active || !documentActive) return;
      handler(data);
    };
    const baseUnsub = baseSubscribe(channel, listener);
    handlers.add(listener);
    if (subState.subId === null && !subState.pending) {
      subState.pending = true;
      bridge.postMessage({ operation: "subscribe", channel }).then(
        res => {
          subState.pending = false;
          const subId = res && typeof res === "object" ? res.subscriptionId : res;
          if (typeof subId !== "number" || !documentActive) return;
          if (handlers.size === 0) {
            sendUnsubscribe(subId);
          } else {
            subState.subId = subId;
          }
        },
        () => {
          subState.pending = false;
        },
      );
    }
    return () => {
      if (!active) return;
      active = false;
      handlers.delete(listener);
      baseUnsub();
      if (handlers.size === 0 && subState.subId !== null) {
        const subId = subState.subId;
        subState.subId = null;
        sendUnsubscribe(subId);
      }
    };
  };

  Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke: genericInvoke,
      reportUpdateReady() {
        request("send", "host:updateStartupReady").catch(() => {});
      },
      replyUpdatePreparation(payload) {
        if (typeof payload?.nonce === "string" && payload.nonce && typeof payload.ok === "boolean") {
          request("send", "host:updatePrepared", [{ nonce: payload.nonce, ok: payload.ok }]).catch(() => {});
        }
      },
      replyQuitScheduledShown(payload) {
        if (typeof payload?.nonce === "string" && payload.nonce) {
          request("send", "app:quitScheduledShown", [{ nonce: payload.nonce }]).catch(() => {});
        }
      },
      replyQuitScheduled(payload) {
        const choice = payload?.choice;
        if (typeof payload?.nonce === "string" && payload.nonce &&
            (choice === "quit" || choice === "stay" || choice === "view")) {
          request("send", "app:quitScheduledChoice", [{ nonce: payload.nonce, choice }]).catch(() => {});
        }
      },
      openComposeWindow: seed => invoke("compose:open", seed),
      pullComposeSeed: () => invoke("compose:pullSeed"),
      setComposeTitle: title => invoke("compose:setTitle", typeof title === "string" ? title : ""),
      allowComposeClose() {
        request("send", "compose:allowClose").catch(() => {});
      },
      openTranslateWindow: seed => invoke("translate:open", seed),
      pullTranslateSeed: () => invoke("translate:pullSeed"),
      reportTranslate: payload => invoke("translate:report", payload),
      openReaderWindow: seed => invoke("reader:open", seed),
      openEmailForReader: payload => invoke(
        "mail:openEmail",
        payload && typeof payload === "object" && !Array.isArray(payload)
          ? { ...payload, bindReaderLocalLink: true }
          : { bindReaderLocalLink: true },
      ),
      pullReaderSeed: () => invoke("reader:pullSeed"),
      arrangeReaderPair: () => invoke("reader:arrangePair"),
      on: subscribe,
    }),
  });

  if (location.href === mainEntry + "?role=reader" || location.href === mainEntry + "?role=translate") {
    Object.defineProperty(window, "close", {
      configurable: true,
      writable: true,
      value: () => {
        request("invoke", "host:closeSecondaryWindow").catch(() => {});
      },
    });
  }
}

(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowMailListEngine = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const MAX_FILTER_SELECTION = 2000;
  const ENABLE_PUSH_DELTA = true;
  const PUSH_DELTA_MAX_UPSERTED = 64;
  const PUSH_DELTA_MAX_FLAGS = 256;
  const PUSH_DELTA_MAX_REMOVED = 256;
  const PUSH_DELTA_MIN_VISIBLE_ROWS = 150;

  class BoundedSelectionMap extends Map {
    constructor(limit = MAX_FILTER_SELECTION, entries = undefined) {
      super();
      this._limit = Number.isInteger(limit) && limit > 0 ? limit : MAX_FILTER_SELECTION;
      if (entries) {
        for (const [key, value] of entries) this.set(key, value);
      }
    }

    get limit() {
      return this._limit;
    }

    set(key, value) {
      const k = String(key);
      if (super.has(k)) super.delete(k);
      super.set(k, value);
      while (this.size > this._limit) {
        const oldest = this.keys().next().value;
        if (oldest === undefined && !super.has(undefined)) break;
        super.delete(oldest);
      }
      return this;
    }
  }

  function createFilterSelection(limit = MAX_FILTER_SELECTION) {
    return new BoundedSelectionMap(limit);
  }

  function rowKey(accountId, id) {
    if (!accountId || id === undefined || id === null || id === "") return "";
    return `${accountId}\0${id}`;
  }

  function rowRenderStamp(email, ctx) {
    if (!email) return "";
    const info = ctx || {};
    const toStamp = typeof info.toStamp === "string"
      ? info.toStamp
      : (Array.isArray(email.to)
        ? (email.to.every((entry) => typeof entry === "string") ? email.to.join("\x02") : String(info.recipientText ?? ""))
        : (typeof email.to === "string" ? email.to : String(info.recipientText ?? "")));
    return `${email.folderId ?? ""}\x01${email.from ?? ""}\x01${toStamp}\x01${email.subject ?? ""}\x01${email.snippet ?? ""}\x01${info.searchPreview ?? ""}\x01${info.matchedAttachment ?? ""}\x01${email.date ?? ""}\x01${email.unread ? 1 : 0}\x01${info.hasQuery ? 1 : 0}\x01${info.allInbox ? 1 : 0}\x01${info.outbox ? 1 : 0}\x01${info.columnKey ?? ""}\x01${info.location ?? ""}\x01${info.allInboxAccountLabel ?? ""}\x01${info.queryAccountEmail ?? ""}\x01${info.timeFormat ?? ""}\x01${info.dateFormat ?? ""}`;
  }

  function patchRowStampUnread(stamp, unread) {
    if (typeof stamp !== "string" || !stamp) return stamp;
    const parts = stamp.split("\x01");
    if (parts.length < 9) return stamp;
    parts[8] = unread ? "1" : "0";
    return parts.join("\x01");
  }

  function paintMessageRowSelection(cached, selected) {
    if (!cached || cached.selected === selected) return;
    cached.selected = selected;
    cached.row.classList.toggle("selected", selected);
    const check = cached.row.querySelector(".row-check");
    if (check) check.setAttribute("aria-checked", String(selected));
  }

  function patchMessageRow(opts) {
    if (!opts || typeof opts !== "object") return false;
    const {
      accountId,
      id,
      patch,
      messageRows,
      visibleMessageRows,
      unreadOnly,
      starredOnly,
      doc,
      rowIcon,
      paintRowStar,
      mailReplyForwardCell,
    } = opts;
    if (!id || !patch || typeof patch !== "object") return false;
    const hasUnread = "unread" in patch || "isRead" in patch;
    const hasStarred = "isStarred" in patch;
    const hasReplyForward = "replied" in patch || "forwarded" in patch;
    if (hasUnread && unreadOnly) return false;
    if (hasStarred && starredOnly) return false;
    const key = rowKey(accountId, id);
    const visibleCached = visibleMessageRows?.get?.(id) || null;
    const cached = key
      ? (messageRows?.get?.(key) || (visibleCached?.row?.mailMessage?.accountId === accountId ? visibleCached : null))
      : visibleCached;
    if (!cached || !cached.row) return false;
    const row = cached.row;
    const button = row.querySelector("button.message");
    const domDoc = doc || (typeof document !== "undefined" ? document : null);
    if (hasUnread) {
      const unread = "unread" in patch ? !!patch.unread : !patch.isRead;
      if (row.mailMessage) {
        row.mailMessage.unread = unread;
        row.mailMessage.isRead = !unread;
      }
      if (button) {
        button.classList.toggle("unread", unread);
        const srFlag = button.querySelector(":scope > span.sr");
        if (unread && !srFlag && domDoc) {
          const flag = domDoc.createElement("span");
          flag.className = "sr";
          flag.textContent = "Unread";
          if (typeof button.prepend === "function") button.prepend(flag);
          else button.appendChild(flag);
        } else if (!unread && srFlag) {
          srFlag.remove();
        }
        let gutter = button.querySelector(".gutter");
        if (unread && !gutter && domDoc) {
          gutter = domDoc.createElement("span");
          gutter.className = "gutter";
          gutter.setAttribute("aria-hidden", "true");
          if (typeof button.prepend === "function") button.prepend(gutter);
          else button.appendChild(gutter);
        }
        if (gutter) {
          const dot = gutter.querySelector(".unread-dot");
          if (unread && !dot && domDoc) {
            const nextDot = domDoc.createElement("span");
            nextDot.className = "unread-dot";
            gutter.appendChild(nextDot);
          } else if (!unread && dot) {
            dot.remove();
            if (!gutter.children?.length && typeof gutter.remove === "function") gutter.remove();
          }
        }
      }
      const readAction = row.querySelector('button[data-action="read"]');
      if (readAction) {
        const nextLabel = unread ? "Mark read" : "Mark unread";
        readAction.setAttribute("aria-label", nextLabel);
        readAction.title = nextLabel;
        if (readAction.firstElementChild && typeof rowIcon === "function") {
          readAction.replaceChildren(rowIcon(nextLabel));
        }
      }
      cached.stamp = patchRowStampUnread(cached.stamp, unread);
    }
    if (hasStarred) {
      const starred = !!patch.isStarred;
      if (row.mailMessage) row.mailMessage.isStarred = starred;
      if (cached.starred !== starred) {
        cached.starred = starred;
        if (typeof paintRowStar === "function") paintRowStar(row, starred);
      }
    }
    if (hasReplyForward) {
      const nextReplied = "replied" in patch ? patch.replied : cached.replied;
      const nextForwarded = "forwarded" in patch ? patch.forwarded : cached.forwarded;
      if (row.mailMessage) {
        if ("replied" in patch) row.mailMessage.replied = nextReplied;
        if ("forwarded" in patch) row.mailMessage.forwarded = nextForwarded;
      }
      if (cached.replied !== nextReplied || cached.forwarded !== nextForwarded) {
        const subjectCol = row.querySelector('[data-mail-column="subject"]');
        const previous = subjectCol
          ? subjectCol.querySelector(".mail-reply-forward")
          : row.querySelector('[data-mail-column="subject"] .mail-reply-forward');
        if (nextReplied === true || nextForwarded === true) {
          if (typeof mailReplyForwardCell === "function") {
            const nextCell = mailReplyForwardCell({ replied: nextReplied, forwarded: nextForwarded });
            if (previous) previous.replaceWith(nextCell);
            else if (subjectCol) {
              if (typeof subjectCol.prepend === "function") subjectCol.prepend(nextCell);
              else subjectCol.appendChild(nextCell);
            }
          }
        } else if (previous) {
          previous.remove();
        }
        cached.replied = nextReplied;
        cached.forwarded = nextForwarded;
      }
    }
    if ("ariaLabel" in patch && button) {
      if (patch.ariaLabel) button.setAttribute("aria-label", String(patch.ariaLabel));
      else button.removeAttribute("aria-label");
    }
    return true;
  }

  function reconcileMessageRow(opts) {
    const {
      email,
      stamp,
      key,
      messageRows,
      fragment,
      delegation,
      activeElement,
      selected,
      current,
      opening,
      buildRow,
      syncRowActionIcons,
      mailReplyForwardCell,
      mailAttachmentPrefix,
      paintRowStar,
      syncRowOpeningState,
    } = opts;
    let cached = messageRows.get(key);
    let rebuilt = false;
    if (!cached || cached.stamp !== stamp) {
      rebuilt = true;
      const row = buildRow();
      if (cached) {
        const previousRow = cached.row;
        if (!fragment) previousRow.replaceWith(row);
        if (delegation) {
          let active = false;
          if (delegation.hoveredRow === previousRow) { delegation.hoveredRow = row; active = true; }
          if (delegation.focusedRow === previousRow) { delegation.focusedRow = row; active = true; }
          if ((active || row.contains(activeElement)) && typeof syncRowActionIcons === "function") {
            syncRowActionIcons(row, true);
          }
        }
      }
      cached = {
        row,
        stamp,
        starred: !!email.isStarred,
        replied: email.replied,
        forwarded: email.forwarded,
        hasAttachments: email.hasAttachments === true,
        selected,
        current,
        opening,
      };
      messageRows.set(key, cached);
    }
    const row = cached.row;
    if (cached.replied !== email.replied || cached.forwarded !== email.forwarded) {
      const subjectCol = row.querySelector('[data-mail-column="subject"]');
      const previous = subjectCol
        ? subjectCol.querySelector(".mail-reply-forward")
        : row.querySelector('[data-mail-column="subject"] .mail-reply-forward');
      if (email.replied === true || email.forwarded === true) {
        if (typeof mailReplyForwardCell === "function") {
          const nextCell = mailReplyForwardCell(email);
          if (previous) previous.replaceWith(nextCell);
          else if (subjectCol) {
            if (typeof subjectCol.prepend === "function") subjectCol.prepend(nextCell);
            else subjectCol.appendChild(nextCell);
          }
        }
      } else if (previous) {
        previous.remove();
      }
      cached.replied = email.replied;
      cached.forwarded = email.forwarded;
    }
    const hasAttachments = email.hasAttachments === true;
    if (cached.hasAttachments !== hasAttachments) {
      if (hasAttachments && typeof mailAttachmentPrefix === "function") {
        row.querySelector(".subject")?.before(mailAttachmentPrefix());
      } else {
        row.querySelector(".mail-attachment-prefix")?.remove();
      }
      cached.hasAttachments = hasAttachments;
    }
    row.mailMessage = email;
    if (cached.starred !== !!email.isStarred) {
      cached.starred = !!email.isStarred;
      if (typeof paintRowStar === "function") paintRowStar(row, cached.starred);
    }
    paintMessageRowSelection(cached, selected);
    if (cached.current !== current) {
      cached.current = current;
      const button = row.querySelector("button.message");
      if (button) {
        if (current) button.setAttribute("aria-current", "true");
        else button.removeAttribute("aria-current");
      }
      if (typeof syncRowActionIcons === "function") {
        if (current) {
          syncRowActionIcons(row, true);
        } else if (!delegation || (row !== delegation.hoveredRow && row !== delegation.focusedRow && !row.contains(activeElement))) {
          syncRowActionIcons(row, false);
        }
      }
      if (!current && email.replied !== true && email.forwarded !== true) {
        row.querySelector('[data-mail-column="subject"] .mail-reply-forward')?.remove();
      }
    }
    if (cached.opening !== opening && typeof syncRowOpeningState === "function") {
      cached.opening = syncRowOpeningState(row, email.id);
    }
    return { cached, rebuilt };
  }

  function createMailListEngine() {
    const emailsById = new Map();
    const emailsByScopedKey = new Map();
    const emailsByThread = new Map();
    let indexedSource = null;
    let indexedLength = -1;
    let dirty = true;
    let hasDuplicateIds = false;
    let hasDuplicateScopedKeys = false;

    function syncEmails(emails) {
      emailsById.clear();
      emailsByScopedKey.clear();
      emailsByThread.clear();
      hasDuplicateIds = false;
      hasDuplicateScopedKeys = false;
      const list = Array.isArray(emails) ? emails : [];
      for (let i = 0; i < list.length; i += 1) {
        const email = list[i];
        if (!email || email.id === undefined || email.id === null || email.id === "") continue;
        const idKey = typeof email.id === "string" ? email.id : String(email.id);
        if (!emailsById.has(idKey)) emailsById.set(idKey, email);
        else hasDuplicateIds = true;
        if (email.accountId) {
          const scopedKey = `${email.accountId}\0${idKey}`;
          if (emailsByScopedKey.has(scopedKey)) hasDuplicateScopedKeys = true;
          emailsByScopedKey.set(scopedKey, email);
          if (email.threadId) {
            const threadKey = `${email.accountId}\0${String(email.threadId)}`;
            let bucket = emailsByThread.get(threadKey);
            if (!bucket) {
              bucket = [];
              emailsByThread.set(threadKey, bucket);
            }
            bucket.push(email);
          }
        }
      }
      indexedSource = Array.isArray(emails) ? emails : null;
      indexedLength = list.length;
      dirty = false;
      return emailsById.size;
    }

    function ensureSynced(emails) {
      if (!Array.isArray(emails)) {
        if (dirty || indexedLength !== 0) syncEmails([]);
        return;
      }
      if (dirty || emails !== indexedSource || emails.length !== indexedLength) {
        syncEmails(emails);
      }
    }

    function invalidate() {
      dirty = true;
    }

    function evictEmails(removedRefs, emails) {
      if (!Array.isArray(emails)) return 0;
      if (!removedRefs || removedRefs.size === 0) return 0;
      const canIncremental = !dirty && indexedSource === emails && !hasDuplicateScopedKeys;
      let writeIdx = 0;
      let removedTotal = 0;
      let evictedIdKeys = null;
      let dirtyThreads = null;

      for (let i = 0; i < emails.length; i += 1) {
        const item = emails[i];
        if (removedRefs.has(item)) {
          removedTotal += 1;
          if (canIncremental && item && item.id !== undefined && item.id !== null && item.id !== "") {
            const idKey = typeof item.id === "string" ? item.id : String(item.id);
            if (emailsById.get(idKey) === item) {
              emailsById.delete(idKey);
              if (hasDuplicateIds) {
                if (!evictedIdKeys) evictedIdKeys = new Set();
                evictedIdKeys.add(idKey);
              }
            }
            if (item.accountId) {
              const scopedKey = `${item.accountId}\0${idKey}`;
              if (emailsByScopedKey.get(scopedKey) === item) {
                emailsByScopedKey.delete(scopedKey);
              }
              if (item.threadId) {
                if (!dirtyThreads) dirtyThreads = new Set();
                dirtyThreads.add(`${item.accountId}\0${String(item.threadId)}`);
              }
            }
          }
          continue;
        }
        if (writeIdx !== i) emails[writeIdx] = item;
        writeIdx += 1;
        if (canIncremental && evictedIdKeys && evictedIdKeys.size > 0 && item && item.id !== undefined && item.id !== null && item.id !== "") {
          const idKey = typeof item.id === "string" ? item.id : String(item.id);
          if (evictedIdKeys.has(idKey)) {
            emailsById.set(idKey, item);
            evictedIdKeys.delete(idKey);
          }
        }
      }
      emails.length = writeIdx;

      if (removedTotal === 0) return 0;

      if (canIncremental) {
        if (dirtyThreads) {
          for (const threadKey of dirtyThreads) {
            const bucket = emailsByThread.get(threadKey);
            if (!bucket) continue;
            let bw = 0;
            for (let j = 0; j < bucket.length; j += 1) {
              const member = bucket[j];
              if (!removedRefs.has(member)) {
                if (bw !== j) bucket[bw] = member;
                bw += 1;
              }
            }
            if (bw === 0) emailsByThread.delete(threadKey);
            else bucket.length = bw;
          }
        }
        indexedLength = emails.length;
        dirty = false;
      } else {
        engineApi.syncEmails(emails);
      }

      return removedTotal;
    }

    function upsertEmail(email) {
      if (!email || email.id === undefined || email.id === null || email.id === "") return;
      const idKey = String(email.id);
      emailsById.set(idKey, email);
      if (email.accountId) {
        emailsByScopedKey.set(`${email.accountId}\0${idKey}`, email);
      }
      dirty = true;
    }

    function byId(id, accountId = "", emails = undefined) {
      if (emails !== undefined) ensureSynced(emails);
      if (id === undefined || id === null || id === "") return null;
      const idKey = String(id);
      if (accountId) return emailsByScopedKey.get(`${accountId}\0${idKey}`) || null;
      return emailsById.get(idKey) || null;
    }

    function byThread(accountId, threadId, emails = undefined) {
      if (emails !== undefined) ensureSynced(emails);
      if (!accountId || !threadId) return [];
      return emailsByThread.get(`${accountId}\0${String(threadId)}`) || [];
    }

    const lastSeqByAccount = new Map();

    function resetPushDeltaSeq(accountId) {
      if (accountId === undefined || accountId === null || accountId === "") {
        lastSeqByAccount.clear();
        return;
      }
      lastSeqByAccount.delete(String(accountId));
    }

    function applyPushDeltaOnEngine(delta, ctx) {
      const mergedCtx = ctx && typeof ctx === "object"
        ? {
          ...ctx,
          lastSeqByAccount: ctx.lastSeqByAccount instanceof Map ? ctx.lastSeqByAccount : lastSeqByAccount,
          engine: ctx.engine || engineApi,
        }
        : { lastSeqByAccount, engine: engineApi };
      return applyPushDelta(delta, mergedCtx);
    }

    const engineApi = {
      MAX_FILTER_SELECTION,
      ENABLE_PUSH_DELTA,
      PUSH_DELTA_MAX_UPSERTED,
      PUSH_DELTA_MAX_FLAGS,
      PUSH_DELTA_MAX_REMOVED,
      PUSH_DELTA_MIN_VISIBLE_ROWS,
      emailsById,
      emailsByScopedKey,
      lastSeqByAccount,
      syncEmails,
      ensureSynced,
      invalidate,
      evictEmails,
      upsertEmail,
      byId,
      byThread,
      resetPushDeltaSeq,
      applyPushDelta: applyPushDeltaOnEngine,
      rowKey,
      rowRenderStamp,
      patchRowStampUnread,
      paintMessageRowSelection,
      patchMessageRow,
      reconcileMessageRow,
      createFilterSelection,
      createMailListEngine,
    };

    return engineApi;
  }

  function parseTimestampMs(value) {
    if (typeof value === "number" && Number.isFinite(value)) return value;
    if (typeof value === "string" && value) {
      const parsed = Date.parse(value);
      if (Number.isFinite(parsed)) return parsed;
    }
    return 0;
  }

  function isInboxMessage(email) {
    if (!email || typeof email !== "object") return false;
    if (email.isInbox === true) return true;
    if (typeof email.wellKnownName === "string" && email.wellKnownName.toLowerCase() === "inbox") return true;
    if (typeof email.folderId === "string" && email.folderId.toUpperCase() === "INBOX") return true;
    return false;
  }

  function resolveLocalActionGen(ctx, accountId, id) {
    if (!ctx || typeof ctx !== "object") return 0;
    if (typeof ctx.getLocalActionGen === "function") {
      const val = ctx.getLocalActionGen(accountId, id);
      return Number.isFinite(val) ? val : 0;
    }
    const pending = ctx.pendingOptimisticByMessage;
    if (pending instanceof Map) {
      const scoped = accountId ? pending.get(rowKey(accountId, id)) : undefined;
      const entry = scoped !== undefined ? scoped : pending.get(String(id));
      if (typeof entry === "number" && Number.isFinite(entry)) return entry;
      if (entry && typeof entry === "object") {
        if (Number.isFinite(entry.localActionGen)) return entry.localActionGen;
        if (Number.isFinite(entry.actionGen)) return entry.actionGen;
        if (Number.isFinite(entry.generation)) return entry.generation;
      }
    }
    return 0;
  }

  function removeCachedRowFromView(messageRows, visibleMessageRows, effectiveAccount, idKey, removedEmail, onRemoveRow) {
    const key = rowKey(effectiveAccount, idKey);
    const visibleCached = visibleMessageRows?.get?.(idKey) || null;
    const visibleMatches = Boolean(
      visibleCached && (!effectiveAccount || visibleCached?.row?.mailMessage?.accountId === effectiveAccount),
    );
    const cached = (key && messageRows?.get?.(key)) || (visibleMatches ? visibleCached : null);
    if (key && messageRows?.delete) messageRows.delete(key);
    if (visibleMatches && visibleMessageRows?.delete) {
      visibleMessageRows.delete(idKey);
    }
    if (cached && cached.row) {
      if (typeof onRemoveRow === "function") onRemoveRow(cached.row, removedEmail || cached.row.mailMessage || null, key);
      else if (typeof cached.row.remove === "function") cached.row.remove();
    }
    return Boolean(cached);
  }

  function removeEmailFromView(emails, state, engine, messageRows, visibleMessageRows, accountId, id, onRemoveRow) {
    const idKey = String(id);
    let idx = -1;
    for (let i = 0; i < emails.length; i += 1) {
      const item = emails[i];
      if (!item || String(item.id) !== idKey) continue;
      if (accountId && item.accountId && item.accountId !== accountId) continue;
      idx = i;
      break;
    }
    let removedEmail = null;
    if (idx >= 0) {
      removedEmail = emails.splice(idx, 1)[0];
      if (state && typeof state.listTotal === "number") {
        state.listTotal = Math.max(0, state.listTotal - 1);
      }
    }
    const effectiveAccount = accountId || removedEmail?.accountId || "";
    const removedCached = removeCachedRowFromView(
      messageRows,
      visibleMessageRows,
      effectiveAccount,
      idKey,
      removedEmail,
      onRemoveRow,
    );
    if (engine && typeof engine.invalidate === "function") engine.invalidate();
    return Boolean(removedEmail || removedCached);
  }

  function applyPushDelta(rawDelta, ctx) {
    const options = ctx && typeof ctx === "object" ? ctx : {};
    const enabled = options.enabled !== undefined ? Boolean(options.enabled) : ENABLE_PUSH_DELTA;
    if (!enabled) {
      return {
        applied: false,
        action: "invalidate",
        reason: "disabled",
        seq: null,
        accountId: "",
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts: null,
      };
    }

    let delta = rawDelta;
    let envelopeAccountId = "";
    if (delta && typeof delta === "object" && delta.delta && typeof delta.delta === "object" && !("kind" in delta)) {
      envelopeAccountId = typeof delta.accountId === "string" ? delta.accountId : "";
      delta = delta.delta;
    }
    if (!delta || typeof delta !== "object") {
      return {
        applied: false,
        action: "invalidate",
        reason: "invalid_delta",
        seq: null,
        accountId: envelopeAccountId || String(options.accountId || ""),
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts: null,
      };
    }

    const accountId = String(delta.accountId || envelopeAccountId || options.accountId || "");
    const folderCounts = delta.folderCounts && typeof delta.folderCounts === "object" ? delta.folderCounts : null;

    if (delta.v !== undefined && delta.v !== 1) {
      return {
        applied: false,
        action: "invalidate",
        reason: "unsupported_version",
        seq: Number.isSafeInteger(delta.seq) ? delta.seq : null,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts,
      };
    }

    const seq = delta.seq;
    if (!Number.isSafeInteger(seq) || seq < 1) {
      return {
        applied: false,
        action: "invalidate",
        reason: "invalid_seq",
        seq: null,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts,
      };
    }

    const seqKey = accountId || "__default__";
    const seqMap = options.lastSeqByAccount instanceof Map ? options.lastSeqByAccount : null;
    const prevSeq = seqMap && seqMap.has(seqKey)
      ? seqMap.get(seqKey)
      : (Number.isSafeInteger(options.lastSeq) && options.lastSeq >= 1 ? options.lastSeq : undefined);

    if (prevSeq !== undefined && seq !== prevSeq + 1) {
      if (seq > prevSeq) {
        if (seqMap) seqMap.set(seqKey, seq);
        if (folderCounts && typeof options.onFolderCounts === "function") {
          options.onFolderCounts(folderCounts, accountId);
        }
      }
      return {
        applied: false,
        action: "invalidate",
        reason: seq > prevSeq + 1 ? "seq_gap" : "seq_out_of_order",
        expectedSeq: prevSeq + 1,
        receivedSeq: seq,
        seq,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts: seq > prevSeq ? folderCounts : null,
      };
    }
    if (seqMap) seqMap.set(seqKey, seq);

    if (delta.kind === "invalidate") {
      if (folderCounts && typeof options.onFolderCounts === "function") {
        options.onFolderCounts(folderCounts, accountId);
      }
      return {
        applied: false,
        action: "invalidate",
        reason: "server_invalidate",
        seq,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts,
      };
    }

    if (delta.kind !== "patch") {
      return {
        applied: false,
        action: "invalidate",
        reason: "unknown_kind",
        seq,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts,
      };
    }

    const upserted = Array.isArray(delta.upserted) ? delta.upserted : [];
    const flags = Array.isArray(delta.flags) ? delta.flags : [];
    const removedIds = Array.isArray(delta.removedIds) ? delta.removedIds : [];

    const maxUpserted = Number.isInteger(options.maxUpserted) && options.maxUpserted > 0
      ? options.maxUpserted
      : PUSH_DELTA_MAX_UPSERTED;
    const maxFlags = Number.isInteger(options.maxFlags) && options.maxFlags > 0
      ? options.maxFlags
      : PUSH_DELTA_MAX_FLAGS;
    const maxRemoved = Number.isInteger(options.maxRemoved) && options.maxRemoved > 0
      ? options.maxRemoved
      : PUSH_DELTA_MAX_REMOVED;

    if (upserted.length > maxUpserted || flags.length > maxFlags || removedIds.length > maxRemoved) {
      if (folderCounts && typeof options.onFolderCounts === "function") {
        options.onFolderCounts(folderCounts, accountId);
      }
      return {
        applied: false,
        action: "invalidate",
        reason: "batch_overflow",
        seq,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts,
      };
    }

    const state = options.state && typeof options.state === "object" ? options.state : {};
    const emails = Array.isArray(options.emails)
      ? options.emails
      : (Array.isArray(state.emails) ? state.emails : []);
    const engine = options.engine || null;
    if (engine && typeof engine.ensureSynced === "function") engine.ensureSynced(emails);

    const messageRows = options.messageRows || null;
    const visibleMessageRows = options.visibleMessageRows || null;
    const listOffset = Number.isInteger(options.listOffset)
      ? options.listOffset
      : (Number.isInteger(state.listOffset) ? state.listOffset : 0);
    const sort = String(options.sort ?? state.sort ?? "date").toLowerCase();
    const sortDir = String(options.sortDir ?? state.sortDir ?? "desc").toLowerCase();
    const query = String(options.query ?? state.query ?? "").trim();
    const listFilter = String(options.listFilter ?? state.listFilter ?? "").trim().toLowerCase();
    const exactRecipient = String(options.exactRecipient ?? state.exactRecipient ?? "").trim();
    const unreadOnly = Boolean(options.unreadOnly ?? state.unreadOnly ?? (listFilter === "unread"));
    const starredOnly = Boolean(options.starredOnly ?? state.starredOnly ?? (listFilter === "starred"));
    const allInbox = Boolean(options.allInbox ?? state.allInbox);
    const currentFolderId = String(options.folderId ?? state.folderId ?? "");
    const currentAccountId = String(options.currentAccountId ?? state.accountId ?? "");
    const hasMoreInCache = Boolean(options.hasMoreInCache ?? state.hasMoreInCache);
    const pageSize = Number.isInteger(options.pageSize) && options.pageSize > 0
      ? options.pageSize
      : (Number.isInteger(state.pageSize) && state.pageSize > 0 ? state.pageSize : 0);
    const minVisibleRows = Number.isInteger(options.minVisibleRows) && options.minVisibleRows > 0
      ? options.minVisibleRows
      : PUSH_DELTA_MIN_VISIBLE_ROWS;
    const deltaActionGen = Number.isFinite(delta.actionGen) ? delta.actionGen : 0;

    // Pre-check upserted exact-match eligibility BEFORE mutating state so
    // any complex-view upsert cleanly degrades to invalidate without half-applying.
    const isExactMatchHomeView = listOffset === 0
      && (sort === "date" || sort === "")
      && (sortDir === "desc" || sortDir === "")
      && !query
      && !listFilter
      && !exactRecipient
      && !unreadOnly
      && !starredOnly;

    const matchesCurrentFolder = (email) => {
      if (!email || typeof email !== "object") return false;
      if (typeof options.isFolderMatch === "function") return Boolean(options.isFolderMatch(email, options));
      const itemAcct = String(email.accountId || accountId || "");
      if (!allInbox && currentAccountId && itemAcct && itemAcct !== currentAccountId) return false;
      if (allInbox) return isInboxMessage(email);
      if (!currentFolderId) return true;
      return String(email.folderId || "") === currentFolderId;
    };

    const relevantUpserts = [];
    for (let i = 0; i < upserted.length; i += 1) {
      const item = upserted[i];
      if (!item || item.id === undefined || item.id === null || item.id === "") continue;
      const itemAcct = String(item.accountId || accountId || "");
      const existing = engine
        ? (engine.byId(item.id, itemAcct) || (!itemAcct ? engine.byId(item.id) : null))
        : emails.find((e) => e && String(e.id) === String(item.id) && (!itemAcct || !e.accountId || e.accountId === itemAcct));
      if (matchesCurrentFolder(item) || existing) {
        relevantUpserts.push(item);
      }
    }

    if (relevantUpserts.length > 0 && !isExactMatchHomeView) {
      if (folderCounts && typeof options.onFolderCounts === "function") {
        options.onFolderCounts(folderCounts, accountId);
      }
      return {
        applied: false,
        action: "invalidate",
        reason: "complex_view_upsert",
        seq,
        accountId,
        patchedCount: 0,
        removedCount: 0,
        filterRemovedCount: 0,
        upsertedCount: 0,
        skippedOptimistic: 0,
        needsBackfill: false,
        folderCounts,
      };
    }

    // Pre-check unreadOnly / starredOnly flag promotions for messages not in the current list
    // BEFORE mutating state so newly-matching items degrade cleanly to invalidate.
    if (unreadOnly || starredOnly) {
      for (let i = 0; i < flags.length; i += 1) {
        const item = flags[i];
        if (!item || item.id === undefined || item.id === null || item.id === "") continue;
        const itemAcct = String(item.accountId || accountId || "");
        if (!allInbox && currentAccountId && itemAcct && itemAcct !== currentAccountId) continue;

        const hasFolderHint = (item.folderId !== undefined && item.folderId !== null && String(item.folderId) !== "")
          || item.isInbox !== undefined
          || (typeof item.wellKnownName === "string" && item.wellKnownName !== "");
        if (hasFolderHint) {
          if (typeof options.isFolderMatch === "function") {
            if (!options.isFolderMatch(item, options)) continue;
          } else if (allInbox) {
            if (!isInboxMessage(item)) continue;
          } else if (currentFolderId && item.folderId !== undefined && item.folderId !== null && String(item.folderId) !== "") {
            if (String(item.folderId) !== currentFolderId) continue;
          }
        }

        const itemActionGen = Number.isFinite(item.actionGen) ? item.actionGen : deltaActionGen;
        const localActionGen = resolveLocalActionGen(options, itemAcct, item.id);
        if (localActionGen > itemActionGen) continue;

        const existing = engine
          ? (engine.byId(item.id, itemAcct) || (!itemAcct ? engine.byId(item.id) : null))
          : emails.find((e) => e && String(e.id) === String(item.id) && (!itemAcct || !e.accountId || e.accountId === itemAcct));
        if (existing) continue;

        const hasUnread = "unread" in item || "isRead" in item;
        const nextUnread = "unread" in item ? !!item.unread : ("isRead" in item ? !item.isRead : false);
        const hasStarred = "isStarred" in item;
        const nextStarred = hasStarred ? !!item.isStarred : false;

        if ((unreadOnly && hasUnread && nextUnread) || (starredOnly && hasStarred && nextStarred)) {
          if (folderCounts && typeof options.onFolderCounts === "function") {
            options.onFolderCounts(folderCounts, accountId);
          }
          return {
            applied: false,
            action: "invalidate",
            reason: "filtered_view_flag_insert",
            seq,
            accountId,
            patchedCount: 0,
            removedCount: 0,
            filterRemovedCount: 0,
            upsertedCount: 0,
            skippedOptimistic: 0,
            needsBackfill: false,
            folderCounts,
          };
        }
      }
    }

    let patchedCount = 0;
    let removedCount = 0;
    let filterRemovedCount = 0;
    let upsertedCount = 0;
    let skippedOptimistic = 0;

    // Build a one-pass local index only when no engine index is supplied.
    let fallbackById = null;
    let fallbackByScoped = null;
    if (!engine && emails.length > 0 && (removedIds.length > 0 || flags.length > 0)) {
      fallbackById = new Map();
      fallbackByScoped = new Map();
      for (let i = 0; i < emails.length; i += 1) {
        const e = emails[i];
        if (!e || e.id === undefined || e.id === null || e.id === "") continue;
        const k = typeof e.id === "string" ? e.id : String(e.id);
        if (!fallbackById.has(k)) fallbackById.set(k, e);
        if (e.accountId) fallbackByScoped.set(`${e.accountId}\0${k}`, e);
      }
    }

    const removedEmailRefs = new Set();
    const lookupActiveEmail = (itemAcct, idKey) => {
      let candidate = null;
      if (engine) {
        if (itemAcct) {
          candidate = engine.byId(idKey, itemAcct);
          if (!candidate) {
            const unscoped = engine.byId(idKey);
            if (unscoped && !unscoped.accountId) candidate = unscoped;
          }
        } else {
          candidate = engine.byId(idKey);
        }
      } else if (fallbackById) {
        if (itemAcct) {
          candidate = fallbackByScoped.get(`${itemAcct}\0${idKey}`) || null;
          if (!candidate) {
            const unscoped = fallbackById.get(idKey) || null;
            if (unscoped && !unscoped.accountId) candidate = unscoped;
          }
        } else {
          candidate = fallbackById.get(idKey) || null;
        }
      }
      if (candidate && !removedEmailRefs.has(candidate)) return candidate;
      if (candidate && !itemAcct) {
        for (let j = 0; j < emails.length; j += 1) {
          const e = emails[j];
          if (!e || removedEmailRefs.has(e)) continue;
          if (String(e.id) === idKey) return e;
        }
      }
      return null;
    };

    const scheduleRemoval = (itemAcct, id) => {
      const idKey = String(id);
      const candidate = lookupActiveEmail(itemAcct, idKey);
      if (candidate) {
        removedEmailRefs.add(candidate);
        if (state && typeof state.listTotal === "number") {
          state.listTotal = Math.max(0, state.listTotal - 1);
        }
      }
      const effectiveAccount = itemAcct || candidate?.accountId || "";
      const removedCached = removeCachedRowFromView(
        messageRows,
        visibleMessageRows,
        effectiveAccount,
        idKey,
        candidate,
        options.onRemoveRow,
      );
      return Boolean(candidate || removedCached);
    };

    // 1. Collect removedIds removals in O(1) per key (deferred to single O(N) compaction)
    for (let i = 0; i < removedIds.length; i += 1) {
      const entry = removedIds[i];
      const id = entry && typeof entry === "object" ? entry.id : entry;
      if (id === undefined || id === null || id === "") continue;
      const itemAcct = (entry && typeof entry === "object" && entry.accountId)
        ? String(entry.accountId)
        : accountId;
      const itemActionGen = (entry && typeof entry === "object" && Number.isFinite(entry.actionGen))
        ? entry.actionGen
        : deltaActionGen;
      const localActionGen = resolveLocalActionGen(options, itemAcct, id);
      if (localActionGen > itemActionGen) {
        skippedOptimistic += 1;
        continue;
      }
      if (scheduleRemoval(itemAcct, id)) {
        removedCount += 1;
      }
    }

    // 2. Apply O(1) flags updates (with optimistic guard and Unread/Starred smooth removal)
    for (let i = 0; i < flags.length; i += 1) {
      const item = flags[i];
      if (!item || item.id === undefined || item.id === null || item.id === "") continue;
      const itemAcct = String(item.accountId || accountId || "");
      const itemActionGen = Number.isFinite(item.actionGen) ? item.actionGen : deltaActionGen;
      const localActionGen = resolveLocalActionGen(options, itemAcct, item.id);
      if (localActionGen > itemActionGen) {
        skippedOptimistic += 1;
        continue;
      }

      const idKey = String(item.id);
      const existing = lookupActiveEmail(itemAcct, idKey);
      const key = rowKey(itemAcct, idKey);
      const visibleCached = visibleMessageRows?.get?.(idKey) || null;
      const hasVisibleRow = Boolean(
        visibleCached && (!itemAcct || visibleCached?.row?.mailMessage?.accountId === itemAcct),
      );
      const hasCachedRow = Boolean((key && messageRows?.has?.(key)) || hasVisibleRow);
      if (!existing && !hasCachedRow) continue;

      const hasUnread = "unread" in item || "isRead" in item;
      const nextUnread = "unread" in item
        ? !!item.unread
        : ("isRead" in item ? !item.isRead : Boolean(existing?.unread));
      const hasStarred = "isStarred" in item;
      const nextStarred = hasStarred ? !!item.isStarred : Boolean(existing?.isStarred);

      if ((unreadOnly && hasUnread && !nextUnread) || (starredOnly && hasStarred && !nextStarred)) {
        if (scheduleRemoval(itemAcct, item.id)) {
          filterRemovedCount += 1;
        }
        continue;
      }

      if (existing) {
        if (hasUnread) {
          existing.unread = nextUnread;
          existing.isRead = !nextUnread;
        }
        if (hasStarred) existing.isStarred = nextStarred;
        if ("replied" in item) existing.replied = item.replied;
        if ("forwarded" in item) existing.forwarded = item.forwarded;
      }

      if (hasCachedRow) {
        patchMessageRow({
          accountId: itemAcct,
          id: item.id,
          patch: item,
          messageRows,
          visibleMessageRows,
          unreadOnly: false,
          starredOnly: false,
          doc: options.doc,
          rowIcon: options.rowIcon,
          paintRowStar: options.paintRowStar,
          mailReplyForwardCell: options.mailReplyForwardCell,
        });
      }
      patchedCount += 1;
    }

    // Compact emails in at most ONE in-place O(N) pass (preserving array identity)
    // and incrementally evict removed keys from engine Maps without full rebuilds.
    let needsEngineSync = false;
    if (removedEmailRefs.size > 0) {
      if (engine && typeof engine.evictEmails === "function") {
        engine.evictEmails(removedEmailRefs, emails);
      } else {
        let writeIdx = 0;
        for (let i = 0; i < emails.length; i += 1) {
          const item = emails[i];
          if (removedEmailRefs.has(item)) continue;
          if (writeIdx !== i) emails[writeIdx] = item;
          writeIdx += 1;
        }
        emails.length = writeIdx;
        if (engine && typeof engine.invalidate === "function") engine.invalidate();
        needsEngineSync = true;
      }
    }

    // 3. Apply upserted items on exact-match home date-desc view
    let upsertRemovedCount = 0;
    for (let i = 0; i < relevantUpserts.length; i += 1) {
      const rawItem = relevantUpserts[i];
      const itemAcct = String(rawItem.accountId || accountId || "");
      const itemActionGen = Number.isFinite(rawItem.actionGen) ? rawItem.actionGen : deltaActionGen;
      const localActionGen = resolveLocalActionGen(options, itemAcct, rawItem.id);
      if (localActionGen > itemActionGen) {
        skippedOptimistic += 1;
        continue;
      }

      const item = itemAcct && !rawItem.accountId ? { ...rawItem, accountId: itemAcct } : rawItem;
      const idKey = String(item.id);
      const existingIdx = emails.findIndex(
        (e) => e && String(e.id) === idKey && (!itemAcct || !e.accountId || e.accountId === itemAcct),
      );

      if (!matchesCurrentFolder(item)) {
        if (existingIdx >= 0) {
          if (removeEmailFromView(emails, state, engine, messageRows, visibleMessageRows, itemAcct, item.id, options.onRemoveRow)) {
            removedCount += 1;
            upsertRemovedCount += 1;
          }
        }
        continue;
      }

      if (existingIdx >= 0) {
        const merged = { ...emails[existingIdx], ...item };
        emails[existingIdx] = merged;
        if (typeof options.onUpsertRow === "function") {
          options.onUpsertRow(merged, existingIdx, false);
        }
      } else {
        const itemMs = parseTimestampMs(item.date);
        let insertIdx = 0;
        while (insertIdx < emails.length && parseTimestampMs(emails[insertIdx]?.date) > itemMs) {
          insertIdx += 1;
        }
        emails.splice(insertIdx, 0, item);
        if (state && typeof state.listTotal === "number") {
          state.listTotal += 1;
        }
        let evictedSelf = false;
        if (pageSize > 0 && emails.length > pageSize) {
          const evicted = emails.pop();
          if (state) state.hasMoreInCache = true;
          if (evicted === item) {
            evictedSelf = true;
          } else if (evicted) {
            const evAcct = String(evicted.accountId || itemAcct || "");
            const evIdKey = String(evicted.id);
            const evKey = rowKey(evAcct, evIdKey);
            const evVis = visibleMessageRows?.get?.(evIdKey) || null;
            const evVisMatches = Boolean(
              evVis && (!evAcct || evVis?.row?.mailMessage?.accountId === evAcct),
            );
            const evCached = (evKey && messageRows?.get?.(evKey)) || (evVisMatches ? evVis : null);
            if (evKey && messageRows?.delete) messageRows.delete(evKey);
            if (evVisMatches && visibleMessageRows?.delete) visibleMessageRows.delete(evIdKey);
            if (evCached?.row && typeof evCached.row.remove === "function") evCached.row.remove();
          }
        }
        if (evictedSelf) continue;
        if (typeof options.onUpsertRow === "function") {
          options.onUpsertRow(item, insertIdx, true);
        }
      }
      upsertedCount += 1;
    }

    if ((needsEngineSync || upsertedCount > 0 || upsertRemovedCount > 0) && engine && typeof engine.syncEmails === "function") {
      engine.syncEmails(emails);
    }

    if (folderCounts && typeof options.onFolderCounts === "function") {
      options.onFolderCounts(folderCounts, accountId);
    }

    const needsBackfill = Boolean(
      (hasMoreInCache || state.hasMoreInCache)
      && (removedCount > 0 || filterRemovedCount > 0)
      && emails.length < minVisibleRows,
    );

    return {
      applied: true,
      action: "patch",
      reason: null,
      seq,
      accountId,
      patchedCount,
      removedCount,
      filterRemovedCount,
      upsertedCount,
      skippedOptimistic,
      needsBackfill,
      folderCounts,
    };
  }

  return {
    MAX_FILTER_SELECTION,
    ENABLE_PUSH_DELTA,
    PUSH_DELTA_MAX_UPSERTED,
    PUSH_DELTA_MAX_FLAGS,
    PUSH_DELTA_MAX_REMOVED,
    PUSH_DELTA_MIN_VISIBLE_ROWS,
    BoundedSelectionMap,
    createFilterSelection,
    rowKey,
    rowRenderStamp,
    patchRowStampUnread,
    paintMessageRowSelection,
    patchMessageRow,
    reconcileMessageRow,
    applyPushDelta,
    createMailListEngine,
  };
});

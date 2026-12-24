(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowMailListEngine = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const MAX_FILTER_SELECTION = 2000;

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
        const gutter = button.querySelector(".gutter");
        if (gutter) {
          const dot = gutter.querySelector(".unread-dot");
          if (unread && !dot && domDoc) {
            const nextDot = domDoc.createElement("span");
            nextDot.className = "unread-dot";
            gutter.appendChild(nextDot);
          } else if (!unread && dot) {
            dot.remove();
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
        const previous = row.querySelector('[data-mail-column="subject"] .mail-reply-forward');
        if (previous && typeof mailReplyForwardCell === "function") {
          previous.replaceWith(mailReplyForwardCell({ replied: nextReplied, forwarded: nextForwarded }));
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
      const previous = row.querySelector('[data-mail-column="subject"] .mail-reply-forward');
      if (previous && typeof mailReplyForwardCell === "function") {
        previous.replaceWith(mailReplyForwardCell(email));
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

    function syncEmails(emails) {
      emailsById.clear();
      emailsByScopedKey.clear();
      emailsByThread.clear();
      const list = Array.isArray(emails) ? emails : [];
      for (let i = 0; i < list.length; i += 1) {
        const email = list[i];
        if (!email || email.id === undefined || email.id === null || email.id === "") continue;
        const idKey = String(email.id);
        if (!emailsById.has(idKey)) emailsById.set(idKey, email);
        if (email.accountId) {
          emailsByScopedKey.set(`${email.accountId}\0${idKey}`, email);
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

    return {
      MAX_FILTER_SELECTION,
      emailsById,
      emailsByScopedKey,
      syncEmails,
      ensureSynced,
      invalidate,
      upsertEmail,
      byId,
      byThread,
      rowKey,
      rowRenderStamp,
      patchRowStampUnread,
      paintMessageRowSelection,
      patchMessageRow,
      reconcileMessageRow,
      createFilterSelection,
      createMailListEngine,
    };
  }

  return {
    MAX_FILTER_SELECTION,
    BoundedSelectionMap,
    createFilterSelection,
    rowKey,
    rowRenderStamp,
    patchRowStampUnread,
    paintMessageRowSelection,
    patchMessageRow,
    reconcileMessageRow,
    createMailListEngine,
  };
});

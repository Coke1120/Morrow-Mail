(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowReaderController = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const MAX_REMOTE_ALLOWED = 512;
  const ENABLE_NEIGHBOR_PREFETCH = true;
  const PREFETCH_DWELL_MS = 180;
  const PREFETCH_MAX_ITEMS = 8;
  const PREFETCH_MAX_BYTES_PER_ITEM = 512 * 1024;
  const PREFETCH_BATCH_LIMIT = 4;

  function defaultSetBoundedMap(map, key, value, maxSize) {
    if (!map) return map;
    if (maxSize <= 0) {
      map.clear();
      return map;
    }
    if (map.has(key)) map.delete(key);
    map.set(key, value);
    while (map.size > maxSize) {
      const oldest = map.keys().next().value;
      if (oldest === undefined && !map.has(undefined)) break;
      map.delete(oldest);
    }
    return map;
  }

  function createRemoteAllowedStore(options = {}) {
    const maxSize = Number.isInteger(options.maxSize) && options.maxSize > 0
      ? options.maxSize
      : MAX_REMOTE_ALLOWED;
    const store = options.map instanceof Map ? options.map : new Map();
    const setBounded = typeof options.setBoundedMap === "function"
      ? options.setBoundedMap
      : defaultSetBoundedMap;

    function isAllowed(email, resolveIdentity) {
      if (!email || typeof resolveIdentity !== "function") return false;
      const identity = resolveIdentity(email);
      if (!identity || !identity.key) return false;
      return store.has(identity.key);
    }

    function allow(email, resolveIdentity) {
      if (!email || typeof resolveIdentity !== "function") return false;
      const identity = resolveIdentity(email);
      if (!identity || !identity.key) return false;
      setBounded(store, identity.key, {
        id: identity.id,
        accountId: identity.accountId,
        bodyEpoch: identity.bodyEpoch,
      }, maxSize);
      return true;
    }

    function purgeAccount(accountId) {
      if (!accountId) return 0;
      let removed = 0;
      for (const [key, entry] of store) {
        if (entry && entry.accountId === accountId) {
          store.delete(key);
          removed += 1;
        }
      }
      return removed;
    }

    function pruneAccounts(accounts) {
      const valid = new Map();
      for (const account of Array.isArray(accounts) ? accounts : []) {
        if (!account || !account.id) continue;
        valid.set(account.id, Number.isSafeInteger(account.bodyEpoch) ? account.bodyEpoch : 0);
      }
      let removed = 0;
      for (const [key, entry] of store) {
        if (!entry || !valid.has(entry.accountId) || valid.get(entry.accountId) !== entry.bodyEpoch) {
          store.delete(key);
          removed += 1;
        }
      }
      return removed;
    }

    function clear() {
      store.clear();
    }

    function size() {
      return store.size;
    }

    return {
      map: store,
      maxSize,
      isAllowed,
      allow,
      purgeAccount,
      pruneAccounts,
      clear,
      size,
    };
  }

  function measureStickyHeight(node) {
    if (!node || node.hidden || !node.isConnected) return 0;
    const height = node.getBoundingClientRect?.().height;
    if (Number.isFinite(height) && height > 0) return Math.ceil(height);
    return Number.isFinite(node.offsetHeight) && node.offsetHeight > 0 ? Math.ceil(node.offsetHeight) : 0;
  }

  function createReaderController(options = {}) {
    const remoteAllowed = createRemoteAllowedStore({
      maxSize: options.maxRemoteAllowed || MAX_REMOTE_ALLOWED,
      map: options.remoteAllowedMap,
      setBoundedMap: options.setBoundedMap,
    });
    const stickyObservers = options.stickyObservers instanceof WeakMap ? options.stickyObservers : new WeakMap();
    const activeStickyEntries = new Set();

    function getRaf() {
      if (typeof options.requestAnimationFrame === "function") return options.requestAnimationFrame;
      return typeof requestAnimationFrame === "function" ? requestAnimationFrame : null;
    }

    function getCancelRaf() {
      if (typeof options.cancelAnimationFrame === "function") return options.cancelAnimationFrame;
      return typeof cancelAnimationFrame === "function" ? cancelAnimationFrame : null;
    }

    function getResizeObserverCtor() {
      if (typeof options.ResizeObserver === "function") return options.ResizeObserver;
      return typeof ResizeObserver === "function" ? ResizeObserver : null;
    }

    function syncStickyMetrics(pane, immediate = false) {
      if (!pane || !pane.style) return;
      const bar = typeof pane.querySelector === "function"
        ? pane.querySelector(":scope > .reader-actions:not([hidden])")
        : null;
      const findBar = typeof pane.querySelector === "function"
        ? pane.querySelector("form.reader-find:not([hidden])")
        : null;
      const applyMetrics = (actionsHeight, findHeight) => {
        if (actionsHeight > 0) pane.style.setProperty("--reader-actions-height", `${actionsHeight}px`);
        else pane.style.removeProperty("--reader-actions-height");
        const stickyTotal = actionsHeight + findHeight;
        if (stickyTotal > 0) pane.style.setProperty("--reader-scroll-padding-top", `${stickyTotal + 8}px`);
        else pane.style.removeProperty("--reader-scroll-padding-top");
      };
      let stateEntry = stickyObservers.get(pane) || null;
      if (!stateEntry) {
        const RO = getResizeObserverCtor();
        stateEntry = {
          pane,
          bar: null,
          findBar: null,
          lastActionsHeight: 0,
          lastFindHeight: 0,
          rafId: 0,
          observing: false,
          observer: RO ? new RO(() => syncStickyMetrics(pane, true)) : null,
        };
        stickyObservers.set(pane, stateEntry);
      }
      const measureAndApply = () => {
        const liveBar = typeof pane.querySelector === "function"
          ? pane.querySelector(":scope > .reader-actions:not([hidden])")
          : null;
        const liveFindBar = typeof pane.querySelector === "function"
          ? pane.querySelector("form.reader-find:not([hidden])")
          : null;
        const actionsHeight = measureStickyHeight(liveBar);
        const findHeight = measureStickyHeight(liveFindBar);
        if (liveBar && actionsHeight > 0) stateEntry.lastActionsHeight = actionsHeight;
        if (liveFindBar && findHeight > 0) stateEntry.lastFindHeight = findHeight;
        applyMetrics(actionsHeight, findHeight);
      };
      const raf = getRaf();
      const cancelRaf = getCancelRaf();
      if (immediate || !raf) {
        if (stateEntry.rafId && cancelRaf) {
          cancelRaf(stateEntry.rafId);
          stateEntry.rafId = 0;
        }
        measureAndApply();
      } else {
        applyMetrics(bar ? stateEntry.lastActionsHeight : 0, findBar ? stateEntry.lastFindHeight : 0);
        if (!stateEntry.rafId && (bar || findBar)) {
          stateEntry.rafId = raf(() => {
            stateEntry.rafId = 0;
            measureAndApply();
            if (!stateEntry.observing) activeStickyEntries.delete(stateEntry);
          });
          activeStickyEntries.add(stateEntry);
        } else if (!bar && !findBar && stateEntry.rafId && cancelRaf) {
          cancelRaf(stateEntry.rafId);
          stateEntry.rafId = 0;
        }
      }
      if (!stateEntry.observer) {
        if (!stateEntry.rafId) activeStickyEntries.delete(stateEntry);
        return;
      }
      if (stateEntry.bar !== bar || stateEntry.findBar !== findBar) {
        stateEntry.observer.disconnect();
        stateEntry.bar = bar;
        stateEntry.findBar = findBar;
        stateEntry.observing = false;
        if (bar) {
          stateEntry.observer.observe(bar);
          stateEntry.observing = true;
        }
        if (findBar) {
          stateEntry.observer.observe(findBar);
          stateEntry.observing = true;
        }
      }
      if (stateEntry.observing || stateEntry.rafId) activeStickyEntries.add(stateEntry);
      else activeStickyEntries.delete(stateEntry);
    }

    function disconnectEntry(stateEntry) {
      if (!stateEntry) return false;
      let changed = false;
      const cancelRaf = getCancelRaf();
      if (stateEntry.rafId && cancelRaf) {
        cancelRaf(stateEntry.rafId);
        stateEntry.rafId = 0;
        changed = true;
      }
      if (stateEntry.observer && (stateEntry.observing || stateEntry.bar || stateEntry.findBar)) {
        stateEntry.observer.disconnect();
        stateEntry.bar = null;
        stateEntry.findBar = null;
        stateEntry.observing = false;
        changed = true;
      }
      activeStickyEntries.delete(stateEntry);
      return changed;
    }

    function disconnectStickyObserver(pane) {
      if (!pane) return false;
      const stateEntry = stickyObservers.get(pane);
      return disconnectEntry(stateEntry);
    }

    function disconnectAllStickyObservers() {
      let count = 0;
      for (const entry of Array.from(activeStickyEntries)) {
        if (disconnectEntry(entry)) count += 1;
      }
      activeStickyEntries.clear();
      return count;
    }

    function activeObserverCount() {
      return activeStickyEntries.size;
    }

    function teardown(opts = {}) {
      const globalRef = typeof globalThis !== "undefined" ? globalThis : {};
      const preserveComposePreview = opts.preserveComposePreview !== false;
      const composeActive = typeof opts.isComposePreviewActive === "function"
        ? Boolean(opts.isComposePreviewActive())
        : false;
      let previewClosed = false;
      if (!preserveComposePreview || !composeActive) {
        if (typeof opts.closePreview === "function") {
          opts.closePreview();
          previewClosed = true;
        }
        if (typeof opts.clearPreview === "function") {
          opts.clearPreview();
          previewClosed = true;
        }
        if (typeof opts.revokePreviewUrls === "function") {
          opts.revokePreviewUrls();
        }
      }

      const readerLinks = opts.readerLinks !== undefined ? opts.readerLinks : globalRef.morrowReaderLinks;
      const readerTableColumns = opts.readerTableColumns !== undefined
        ? opts.readerTableColumns
        : globalRef.morrowReaderTableColumns;
      const readerFind = opts.readerFind !== undefined ? opts.readerFind : globalRef.morrowReaderFind;

      readerFind?.clear?.();
      readerLinks?.clear?.();
      readerTableColumns?.clear?.();

      let observersDisconnected = 0;
      if (opts.disconnectAllObservers) {
        observersDisconnected = disconnectAllStickyObservers();
      } else if (opts.pane) {
        observersDisconnected = disconnectStickyObserver(opts.pane) ? 1 : 0;
      }

      if (opts.bumpCancel) {
        const cancelClient = opts.cancelClient !== undefined ? opts.cancelClient : globalRef.morrowCancelClient;
        cancelClient?.bump?.("message_body");
      }

      if (opts.neighborPrefetcher && typeof opts.neighborPrefetcher.cancel === "function") {
        opts.neighborPrefetcher.cancel("teardown");
      }

      return { previewClosed, observersDisconnected };
    }

    function beginSeed(nextOpenGen, getOpenGen, cancelClient) {
      const gen = typeof nextOpenGen === "function" ? nextOpenGen() : 0;
      const token = cancelClient?.begin?.("message_body") || null;
      return {
        gen,
        token,
        isCurrent() {
          const genOk = typeof getOpenGen === "function" ? gen === getOpenGen() : true;
          return genOk && (!token || token.isCurrent());
        },
      };
    }

    return {
      MAX_REMOTE_ALLOWED,
      ENABLE_NEIGHBOR_PREFETCH,
      PREFETCH_DWELL_MS,
      PREFETCH_MAX_ITEMS,
      PREFETCH_MAX_BYTES_PER_ITEM,
      PREFETCH_BATCH_LIMIT,
      remoteAllowed,
      stickyObservers,
      measureStickyHeight,
      syncStickyMetrics,
      disconnectStickyObserver,
      disconnectAllStickyObservers,
      activeObserverCount,
      teardown,
      beginSeed,
      createNeighborPrefetcher,
    };
  }

  function utf8ByteLength(str) {
    if (typeof str !== "string" || !str) return 0;
    if (typeof TextEncoder === "function") {
      return new TextEncoder().encode(str).byteLength;
    }
    if (typeof Buffer !== "undefined" && typeof Buffer.byteLength === "function") {
      return Buffer.byteLength(str, "utf8");
    }
    return str.length * 2;
  }

  function estimatePrefetchBodyBytes(body) {
    if (!body || typeof body !== "object") return 0;
    const explicit = Number.isFinite(body.byteLength)
      ? body.byteLength
      : (Number.isFinite(body.sizeBytes) ? body.sizeBytes : 0);
    const computed = utf8ByteLength(body.htmlBody) + utf8ByteLength(body.textBody);
    return Math.max(explicit, computed);
  }

  function isDraftEmail(email) {
    if (!email || typeof email !== "object") return false;
    if (email.isDraft === true || email.draft === true) return true;
    const folder = typeof email.folderId === "string" ? email.folderId.toLowerCase() : "";
    const wellKnown = typeof email.wellKnownName === "string" ? email.wellKnownName.toLowerCase() : "";
    return folder === "drafts" || wellKnown === "drafts";
  }

  function prefetchKey(accountId, id) {
    if (!accountId || id === undefined || id === null || id === "") return "";
    return `${String(accountId)}\0${String(id)}`;
  }

  function createFallbackCancelToken(surface, seq) {
    let cancelled = false;
    const controller = typeof AbortController === "function" ? new AbortController() : null;
    return {
      surface,
      epoch: seq,
      requestId: `prefetch-${seq}`,
      signal: controller ? controller.signal : null,
      isCurrent() {
        return !cancelled;
      },
      cancel() {
        if (cancelled) return;
        cancelled = true;
        if (controller) {
          try {
            controller.abort();
          } catch {
            // Ignore synthetic AbortController errors.
          }
        }
      },
      wire() {
        return { surface, epoch: seq, requestId: `prefetch-${seq}` };
      },
    };
  }

  function createNeighborPrefetcher(options = {}) {
    const dwellMs = Number.isFinite(options.dwellMs) && options.dwellMs >= 0
      ? options.dwellMs
      : PREFETCH_DWELL_MS;
    const maxItems = Number.isInteger(options.maxItems) && options.maxItems > 0
      ? options.maxItems
      : PREFETCH_MAX_ITEMS;
    const maxBytesPerItem = Number.isInteger(options.maxBytesPerItem) && options.maxBytesPerItem > 0
      ? options.maxBytesPerItem
      : PREFETCH_MAX_BYTES_PER_ITEM;
    const batchLimit = Number.isInteger(options.batchLimit) && options.batchLimit > 0
      ? Math.min(options.batchLimit, PREFETCH_BATCH_LIMIT)
      : PREFETCH_BATCH_LIMIT;
    const enabled = options.enabled !== undefined ? Boolean(options.enabled) : ENABLE_NEIGHBOR_PREFETCH;

    const setTimer = typeof options.setTimeout === "function" ? options.setTimeout : setTimeout;
    const clearTimer = typeof options.clearTimeout === "function" ? options.clearTimeout : clearTimeout;

    const lru = new Map();
    let timerId = null;
    let activeToken = null;
    let scheduleGen = 0;
    let lastContext = null;
    let lastDirection = "down";
    let closed = false;

    const metrics = {
      hits: 0,
      misses: 0,
      prefetchRuns: 0,
      cancelledRuns: 0,
      oversizeSkipped: 0,
    };

    function resolveWindowRole() {
      if (typeof options.getWindowRole === "function") {
        let raw;
        try {
          raw = options.getWindowRole();
        } catch {
          return "unknown";
        }
        if (typeof raw !== "string") return "unknown";
        const normalized = raw.trim().toLowerCase();
        return normalized || "unknown";
      }
      if (typeof options.windowRole === "string" && options.windowRole.trim()) {
        return options.windowRole.trim().toLowerCase();
      }
      if (typeof document !== "undefined" && document?.documentElement?.dataset?.window) {
        const docRole = String(document.documentElement.dataset.window).trim().toLowerCase();
        if (docRole) return docRole;
      }
      try {
        const search = typeof window !== "undefined" && window?.location ? window.location.search : "";
        if (typeof search === "string" && search) {
          const queryRole = new URLSearchParams(search).get("role");
          if (typeof queryRole === "string" && queryRole.trim()) {
            return queryRole.trim().toLowerCase();
          }
        }
      } catch {
        // Ignore synthetic/vm environments without valid window.location or URLSearchParams.
      }
      return "main";
    }

    function isMainWindow() {
      return resolveWindowRole() === "main";
    }

    function isOnline() {
      if (typeof options.isOnline === "function") return Boolean(options.isOnline());
      if (typeof navigator !== "undefined" && typeof navigator.onLine === "boolean") return navigator.onLine;
      return true;
    }

    function resolveCancelClient() {
      if (options.cancelClient !== undefined) return options.cancelClient;
      return typeof globalThis !== "undefined" ? globalThis.morrowCancelClient : null;
    }

    function cancel(reason = "cancel") {
      scheduleGen += 1;
      let didCancel = false;
      if (timerId !== null) {
        clearTimer(timerId);
        timerId = null;
        didCancel = true;
      }
      if (activeToken) {
        const tokenToAbort = activeToken;
        activeToken = null;
        if (typeof tokenToAbort.cancel === "function") tokenToAbort.cancel();
        metrics.cancelledRuns += 1;
        didCancel = true;
      }
      if (reason === "folder_switch" || reason === "window_close" || reason === "teardown") {
        lastContext = null;
      }
      if (reason === "window_close") {
        closed = true;
      }
      return didCancel;
    }

    function setCached(accountId, id, body) {
      if (!isMainWindow() || !body || typeof body !== "object") return false;
      const key = prefetchKey(accountId, id);
      if (!key) return false;
      if (body.oversizeSkipped === true) {
        metrics.oversizeSkipped += 1;
        return false;
      }
      const bytes = estimatePrefetchBodyBytes(body);
      if (bytes > maxBytesPerItem) {
        metrics.oversizeSkipped += 1;
        return false;
      }
      defaultSetBoundedMap(lru, key, {
        id: String(id),
        accountId: String(accountId),
        bytes,
        body,
      }, maxItems);
      return true;
    }

    function getCached(accountId, id) {
      if (!isMainWindow()) return null;
      const key = prefetchKey(accountId, id);
      if (!key || !lru.has(key)) {
        metrics.misses += 1;
        return null;
      }
      const entry = lru.get(key);
      lru.delete(key);
      lru.set(key, entry);
      metrics.hits += 1;
      return entry.body;
    }

    function hasCached(accountId, id) {
      if (!isMainWindow()) return false;
      const key = prefetchKey(accountId, id);
      return Boolean(key && lru.has(key));
    }

    function deleteCached(accountId, id) {
      const key = prefetchKey(accountId, id);
      return Boolean(key && lru.delete(key));
    }

    function purgeAccount(accountId) {
      if (!accountId) return 0;
      const target = String(accountId);
      let removed = 0;
      for (const [key, entry] of lru) {
        if (entry && entry.accountId === target) {
          lru.delete(key);
          removed += 1;
        }
      }
      return removed;
    }

    function clearCache() {
      lru.clear();
    }

    function selectNeighbors(emails, currentIndex, selectOpts = {}) {
      if (!Array.isArray(emails) || !Number.isInteger(currentIndex) || currentIndex < 0 || currentIndex >= emails.length) {
        return { direction: lastDirection, offsets: [1, 2, -1, -2], candidates: [], local: [], remote: [] };
      }
      const rawDir = selectOpts.direction;
      let direction = lastDirection;
      if (rawDir === "up" || rawDir === -1) direction = "up";
      else if (rawDir === "down" || rawDir === 1) direction = "down";
      const offsets = direction === "up" ? [-1, -2, 1, 2] : [1, 2, -1, -2];
      const defaultAccountId = String(selectOpts.accountId || emails[currentIndex]?.accountId || "");
      const isAlreadyCached = typeof selectOpts.isAlreadyCached === "function"
        ? selectOpts.isAlreadyCached
        : (typeof options.isAlreadyCached === "function" ? options.isAlreadyCached : null);
      const online = selectOpts.online !== undefined ? Boolean(selectOpts.online) : isOnline();

      const seen = new Set();
      const candidates = [];
      const local = [];
      const remote = [];

      for (let i = 0; i < offsets.length; i += 1) {
        if (candidates.length >= batchLimit) break;
        const idx = currentIndex + offsets[i];
        if (idx < 0 || idx >= emails.length) continue;
        const email = emails[idx];
        if (!email || email.id === undefined || email.id === null || email.id === "") continue;
        if (isDraftEmail(email)) continue;
        const acct = String(email.accountId || defaultAccountId);
        const key = prefetchKey(acct, email.id);
        if (!key || seen.has(key)) continue;
        if (lru.has(key)) continue;
        if (isAlreadyCached && isAlreadyCached(email)) continue;
        seen.add(key);

        if (email.bodyComplete === true) {
          candidates.push(email);
          local.push(email);
        } else if (email.bodyComplete === false && online) {
          candidates.push(email);
          remote.push(email);
        }
      }

      return { direction, offsets, candidates, local, remote };
    }

    function isBodyPayloadEntry(item) {
      if (!item || typeof item !== "object" || Array.isArray(item)) return false;
      if (item.ok === false || item.error) return false;
      return (
        typeof item.htmlBody === "string"
        || typeof item.textBody === "string"
        || item.oversizeSkipped === true
      );
    }

    function ingestFetchedBodies(result, fallbackAccountId) {
      if (!result || typeof result !== "object") return 0;
      if (result.ok === false || result.error) return 0;
      let stored = 0;
      const list = Array.isArray(result)
        ? result
        : (Array.isArray(result.bodies)
          ? result.bodies
          : (Array.isArray(result.items) ? result.items : null));
      if (list) {
        for (let i = 0; i < list.length; i += 1) {
          const item = list[i];
          if (!item || typeof item !== "object" || item.id === undefined || item.id === null || item.id === "") continue;
          if (item.ok === false || item.error) continue;
          const acct = String(item.accountId || fallbackAccountId || "");
          if (setCached(acct, item.id, item)) stored += 1;
        }
        return stored;
      }
      for (const [id, item] of Object.entries(result)) {
        if (!isBodyPayloadEntry(item)) continue;
        const acct = String(item.accountId || fallbackAccountId || "");
        if (setCached(acct, item.id || id, item)) stored += 1;
      }
      return stored;
    }

    function groupEmailsByAccount(list, fallbackAccountId) {
      const buckets = new Map();
      for (let i = 0; i < list.length; i += 1) {
        const email = list[i];
        const bucketAccountId = String(email?.accountId || fallbackAccountId || "");
        let bucket = buckets.get(bucketAccountId);
        if (!bucket) {
          bucket = [];
          buckets.set(bucketAccountId, bucket);
        }
        bucket.push(email);
      }
      return buckets;
    }

    function schedule(params = {}) {
      cancel("reschedule");
      if (!enabled) return { scheduled: false, reason: "disabled" };
      if (closed) return { scheduled: false, reason: "closed" };
      if (!isMainWindow()) return { scheduled: false, reason: "non_main_window" };

      const emails = Array.isArray(params.emails) ? params.emails : [];
      const currentIndex = Number.isInteger(params.currentIndex) ? params.currentIndex : -1;
      if (currentIndex < 0 || currentIndex >= emails.length) {
        return { scheduled: false, reason: "invalid_index" };
      }

      const accountId = String(params.accountId || emails[currentIndex]?.accountId || "");
      const folderId = String(params.folderId || emails[currentIndex]?.folderId || "");

      let direction = lastDirection;
      if (params.direction === "up" || params.direction === -1) {
        direction = "up";
      } else if (params.direction === "down" || params.direction === 1) {
        direction = "down";
      } else if (
        lastContext
        && lastContext.accountId === accountId
        && lastContext.folderId === folderId
        && Number.isInteger(lastContext.currentIndex)
        && currentIndex !== lastContext.currentIndex
      ) {
        direction = currentIndex < lastContext.currentIndex ? "up" : "down";
      }
      lastDirection = direction;
      lastContext = { accountId, folderId, currentIndex };

      const plan = selectNeighbors(emails, currentIndex, {
        direction,
        accountId,
        isAlreadyCached: params.isAlreadyCached,
        online: params.online,
      });

      if (plan.candidates.length === 0) {
        return { scheduled: false, reason: "no_candidates", direction, plan };
      }

      const runGen = scheduleGen;
      timerId = setTimer(() => {
        timerId = null;
        if (closed || runGen !== scheduleGen || !isMainWindow()) return;

        const cancelClient = resolveCancelClient();
        const token = cancelClient && typeof cancelClient.begin === "function"
          ? cancelClient.begin("message_body", { keepEpoch: true })
          : createFallbackCancelToken("message_body", runGen);
        activeToken = token;
        metrics.prefetchRuns += 1;

        const wireCancel = token && typeof token.wire === "function" ? token.wire() : null;
        const tasks = [];

        if (plan.local.length > 0 && typeof options.fetchCachedBodies === "function") {
          const localBuckets = groupEmailsByAccount(plan.local, accountId);
          for (const [bucketAccountId, bucketEmails] of localBuckets) {
            const localIds = bucketEmails.map((e) => e.id);
            let callResult;
            try {
              callResult = options.fetchCachedBodies({
                accountId: bucketAccountId,
                emailIds: localIds,
                emails: bucketEmails,
                token,
                cancel: wireCancel,
              });
            } catch {
              callResult = null;
            }
            const p = Promise.resolve(callResult)
              .then((res) => {
                if (closed || runGen !== scheduleGen || !token || !token.isCurrent()) return;
                ingestFetchedBodies(res, bucketAccountId);
              })
              .catch(() => {});
            tasks.push(p);
          }
        }

        if (plan.remote.length > 0 && isOnline() && typeof options.enqueueRemotePrefetch === "function") {
          const remoteBuckets = groupEmailsByAccount(plan.remote, accountId);
          for (const [bucketAccountId, bucketEmails] of remoteBuckets) {
            const remoteIds = bucketEmails.map((e) => e.id);
            let callResult;
            try {
              callResult = options.enqueueRemotePrefetch({
                accountId: bucketAccountId,
                emailIds: remoteIds,
                emails: bucketEmails,
                token,
                cancel: wireCancel,
              });
            } catch {
              callResult = null;
            }
            const p = Promise.resolve(callResult).catch(() => {});
            tasks.push(p);
          }
        }

        if (tasks.length > 0) {
          Promise.all(tasks).finally(() => {
            if (activeToken === token) activeToken = null;
          });
        } else if (activeToken === token) {
          activeToken = null;
        }
      }, dwellMs);

      return { scheduled: true, reason: null, direction, dwellMs, plan };
    }

    function onFolderSwitch() {
      return cancel("folder_switch");
    }

    function onWindowClose() {
      const didCancel = cancel("window_close");
      lru.clear();
      return didCancel;
    }

    function size() {
      return lru.size;
    }

    function stats() {
      return {
        ...metrics,
        size: lru.size,
        maxItems,
        maxBytesPerItem,
        dwellMs,
        batchLimit,
        lastDirection,
        windowRole: resolveWindowRole(),
        isPendingTimer: timerId !== null,
        hasActiveToken: activeToken !== null,
      };
    }

    return {
      ENABLE_NEIGHBOR_PREFETCH,
      PREFETCH_DWELL_MS,
      PREFETCH_MAX_ITEMS,
      PREFETCH_MAX_BYTES_PER_ITEM,
      PREFETCH_BATCH_LIMIT,
      schedule,
      cancel,
      onFolderSwitch,
      onWindowClose,
      selectNeighbors,
      getCached,
      setCached,
      hasCached,
      deleteCached,
      purgeAccount,
      clearCache,
      size,
      stats,
    };
  }

  return {
    MAX_REMOTE_ALLOWED,
    ENABLE_NEIGHBOR_PREFETCH,
    PREFETCH_DWELL_MS,
    PREFETCH_MAX_ITEMS,
    PREFETCH_MAX_BYTES_PER_ITEM,
    PREFETCH_BATCH_LIMIT,
    createRemoteAllowedStore,
    measureStickyHeight,
    createReaderController,
    createNeighborPrefetcher,
  };
});

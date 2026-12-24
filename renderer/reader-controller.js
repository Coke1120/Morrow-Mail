(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowReaderController = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const MAX_REMOTE_ALLOWED = 512;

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
      remoteAllowed,
      stickyObservers,
      measureStickyHeight,
      syncStickyMetrics,
      disconnectStickyObserver,
      disconnectAllStickyObservers,
      activeObserverCount,
      teardown,
      beginSeed,
    };
  }

  return {
    MAX_REMOTE_ALLOWED,
    createRemoteAllowedStore,
    measureStickyHeight,
    createReaderController,
  };
});

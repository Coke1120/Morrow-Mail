(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowCancelClient = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const SURFACES = Object.freeze([
    "list",
    "message_body",
    "search",
    "sender_history",
    "attachment",
    "ai_summary",
    "ai_translate",
    "timeline",
  ]);
  const SURFACE_SET = new Set(SURFACES);

  // Explicit allowlist of mail/search/read channels whose Rust handlers do NOT
  // use #[serde(deny_unknown_fields)]. Never add aiDraftWrite:*, timeline:*,
  // compose-assist, or summary channels here until host ingress stripping lands.
  const ALLOWLISTED_CHANNELS = new Set([
    "mail:listFromCache",
    "mail:listFromNetwork",
    "mail:openEmail",
    "mail:listThreadMessages",
    "mail:searchLocal",
    "mail:search",
    "mail:searchSender",
    "mail:suggestRecipients",
    "mail:readCachedBody",
  ]);

  const EXTENDED_SURFACE_MAP = Object.freeze({
    "mail:downloadAttachment": "attachment",
    "mail:downloadAttachmentsZip": "attachment",
    "mail:fetchAttachmentBytes": "attachment",
    "mail:previewAttachedMessage": "attachment",
    "mail:previewAttachmentData": "attachment",
    "mail:prepareSummary": "ai_summary",
    "mail:summarizeEmail": "ai_summary",
    "mail:translateStart": "ai_translate",
    "compose:translateSelection": "ai_translate",
    "timeline:check": "timeline",
    "timeline:search": "timeline",
    "timeline:source": "timeline",
    "timeline:prepare": "timeline",
    "timeline:download": "timeline",
    "timeline:generate": "timeline",
    "timeline:list": "timeline",
    "timeline:get": "timeline",
    "timeline:export": "timeline",
  });

  // Additional CancelSurface channels enabled only when the host explicitly
  // supports top-level "cancel" ingress stripping (P2-W4-A) before
  // #[serde(deny_unknown_fields)] domain deserialization.
  const EXTENDED_SURFACE_CHANNELS = new Set(Object.keys(EXTENDED_SURFACE_MAP));

  const MAX_SURFACE_LEN = 32;
  const MAX_REQUEST_ID_LEN = 64;

  function isPlainObject(value) {
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const proto = Object.getPrototypeOf(value);
    return proto === Object.prototype || proto === null;
  }

  function normalizeSurface(surface) {
    if (typeof surface !== "string" || !surface || surface.length > MAX_SURFACE_LEN) return "";
    return SURFACE_SET.has(surface) ? surface : "";
  }

  function isAllowlistedChannel(channel) {
    return typeof channel === "string" && ALLOWLISTED_CHANNELS.has(channel);
  }

  function setBoundedMap(map, key, value, maxSize) {
    if (!map || typeof map.set !== "function" || typeof map.delete !== "function") return map;
    const limit = Number.isInteger(maxSize) ? maxSize : 0;
    if (limit <= 0) {
      if (typeof map.clear === "function") map.clear();
      return map;
    }
    if (map.has(key)) map.delete(key);
    map.set(key, value);
    while (map.size > limit) {
      const oldest = map.keys().next().value;
      if (oldest === undefined && !map.has(undefined)) break;
      map.delete(oldest);
    }
    return map;
  }

  function createCancelClient() {
    const epochs = new Map();
    const controllers = new Map();
    let requestSeq = 0;
    let hostIngressStripSupported = false;

    function isChannelAllowed(channel) {
      if (typeof channel !== "string") return false;
      return ALLOWLISTED_CHANNELS.has(channel)
        || (hostIngressStripSupported && EXTENDED_SURFACE_CHANNELS.has(channel));
    }

    function setHostIngressStripSupported(enabled) {
      hostIngressStripSupported = enabled === true;
      return hostIngressStripSupported;
    }

    function isHostIngressStripSupported() {
      return hostIngressStripSupported;
    }

    function abortSurfaceControllers(surface) {
      const active = controllers.get(surface);
      if (!active || !active.size) return;
      for (const controller of active) {
        try {
          controller.abort();
        } catch {
          // Ignore AbortController teardown errors in synthetic test environments.
        }
      }
      active.clear();
    }

    function nextRequestId(surface) {
      requestSeq += 1;
      const raw = `r-${surface}-${requestSeq}`;
      return raw.length <= MAX_REQUEST_ID_LEN ? raw : raw.slice(0, MAX_REQUEST_ID_LEN);
    }

    function currentEpoch(surface) {
      const name = normalizeSurface(surface);
      return name ? (epochs.get(name) || 0) : 0;
    }

    function bump(surface) {
      const name = normalizeSurface(surface);
      if (!name) return 0;
      const next = (epochs.get(name) || 0) + 1;
      epochs.set(name, next);
      abortSurfaceControllers(name);
      return next;
    }

    function bumpAll(surfaceList) {
      const targets = Array.isArray(surfaceList) ? surfaceList : SURFACES;
      for (const surface of targets) bump(surface);
    }

    function begin(surface, options) {
      const name = normalizeSurface(surface);
      if (!name) return null;
      const keepEpoch = !!(options && options.keepEpoch === true);
      let epoch = epochs.get(name) || 0;
      if (!keepEpoch || epoch < 1) {
        epoch += 1;
        epochs.set(name, epoch);
        abortSurfaceControllers(name);
      }
      const requestId = nextRequestId(name);
      let cancelled = false;
      let controller = null;
      if (typeof AbortController === "function") {
        controller = new AbortController();
        let active = controllers.get(name);
        if (!active) {
          active = new Set();
          controllers.set(name, active);
        }
        active.add(controller);
      }

      const token = {
        surface: name,
        epoch,
        requestId,
        signal: controller ? controller.signal : null,
        isCurrent() {
          return !cancelled && epochs.get(name) === epoch;
        },
        cancel() {
          if (cancelled) return;
          cancelled = true;
          if (controller) {
            const active = controllers.get(name);
            if (active) active.delete(controller);
            try {
              controller.abort();
            } catch {
              // Ignore abort errors.
            }
          }
        },
        wire() {
          return { surface: name, epoch, requestId };
        },
      };
      return token;
    }

    function withCancel(surface, channel, payload, existingToken) {
      if (!isChannelAllowed(channel)) return payload;
      if (!isPlainObject(payload)) return payload;
      const token = existingToken && typeof existingToken === "object"
        ? existingToken
        : begin(surface);
      if (!token) return payload;
      const name = normalizeSurface(token.surface || surface);
      const epoch = Number.isSafeInteger(token.epoch) && token.epoch >= 1 ? token.epoch : 0;
      const requestId = typeof token.requestId === "string" && token.requestId.length > 0 && token.requestId.length <= MAX_REQUEST_ID_LEN
        ? token.requestId
        : "";
      if (!name || !epoch || !requestId) return payload;
      return {
        ...payload,
        cancel: { surface: name, epoch, requestId },
      };
    }

    function reset() {
      for (const surface of SURFACES) abortSurfaceControllers(surface);
      epochs.clear();
      controllers.clear();
      requestSeq = 0;
      hostIngressStripSupported = false;
    }

    function surfaceForChannel(channel) {
      if (typeof channel !== "string") return "";
      return EXTENDED_SURFACE_MAP[channel] || "";
    }

    return {
      SURFACES,
      ALLOWLISTED_CHANNELS,
      EXTENDED_SURFACE_CHANNELS,
      isAllowlistedChannel: isChannelAllowed,
      surfaceForChannel,
      setHostIngressStripSupported,
      isHostIngressStripSupported,
      currentEpoch,
      bump,
      bumpAll,
      begin,
      withCancel,
      setBoundedMap,
      createCancelClient,
      reset,
    };
  }

  return createCancelClient();
});

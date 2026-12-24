(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowAttachmentPreviewController = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const ZIP_RESERVED_DEVICE_RE = /^(?:con|prn|aux|nul|conin\$|conout\$|com[1-9¹²³]|lpt[1-9¹²³])$/i;
  const BASE64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const BASE64_DECODE_TABLE = new Int8Array(128).fill(-1);
  for (let i = 0; i < BASE64_ALPHABET.length; i += 1) {
    BASE64_DECODE_TABLE[BASE64_ALPHABET.charCodeAt(i)] = i;
  }

  function decodeBase64ToUint8Array(input) {
    if (typeof input !== "string" || !input.length) return new Uint8Array();
    let s = input;
    if (s.length % 4 !== 0 || /[-_\s]/.test(s)) {
      s = s.replace(/\s+/g, "").replace(/-/g, "+").replace(/_/g, "/");
      if (!s.length) return new Uint8Array();
      if (s.length % 4 !== 0) {
        if (s.includes("=") || s.length % 4 === 1) return new Uint8Array();
        s += s.length % 4 === 2 ? "==" : "=";
      }
    }
    if (typeof Uint8Array.fromBase64 === "function") {
      try {
        return Uint8Array.fromBase64(s);
      } catch {
        return new Uint8Array();
      }
    }
    const len = s.length;
    let pad = 0;
    if (s.charCodeAt(len - 1) === 61) {
      pad = 1;
      if (len >= 2 && s.charCodeAt(len - 2) === 61) pad = 2;
    }
    const outLen = (len / 4) * 3 - pad;
    if (outLen < 0) return new Uint8Array();
    if (typeof atob === "function") {
      const out = new Uint8Array(outLen);
      const chunkChars = 65536;
      let offset = 0;
      try {
        for (let i = 0; i < len; i += chunkChars) {
          const end = Math.min(i + chunkChars, len);
          const bin = atob(s.slice(i, end));
          const expected = end < len ? (chunkChars / 4) * 3 : outLen - offset;
          if (bin.length !== expected) return new Uint8Array();
          for (let j = 0; j < bin.length; j += 1) {
            out[offset++] = bin.charCodeAt(j);
          }
        }
      } catch {
        return new Uint8Array();
      }
      return offset === outLen ? out : new Uint8Array();
    }
    const out = new Uint8Array(outLen);
    let outPos = 0;
    for (let i = 0; i < len; i += 4) {
      const c0 = s.charCodeAt(i);
      const c1 = s.charCodeAt(i + 1);
      const c2 = s.charCodeAt(i + 2);
      const c3 = s.charCodeAt(i + 3);
      const a = c0 < 128 ? BASE64_DECODE_TABLE[c0] : -1;
      const b = c1 < 128 ? BASE64_DECODE_TABLE[c1] : -1;
      const isLast = i + 4 === len;
      const pad2 = isLast && pad === 2 && c2 === 61;
      const pad3 = isLast && pad >= 1 && c3 === 61;
      const c = pad2 ? 0 : (c2 < 128 ? BASE64_DECODE_TABLE[c2] : -1);
      const d = pad3 ? 0 : (c3 < 128 ? BASE64_DECODE_TABLE[c3] : -1);
      if ((a | b | c | d) < 0) return new Uint8Array();
      const n = (a << 18) | (b << 12) | (c << 6) | d;
      out[outPos++] = (n >> 16) & 255;
      if (!pad2) out[outPos++] = (n >> 8) & 255;
      if (!pad3) out[outPos++] = n & 255;
    }
    return out;
  }

  function decodeAttachmentBytes(data) {
    if (!data) return new Uint8Array();
    if (data instanceof Uint8Array) return data;
    if (data instanceof ArrayBuffer) return new Uint8Array(data);
    if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (typeof data === "object" && data.type === "Buffer" && Array.isArray(data.data)) {
      return Uint8Array.from(data.data);
    }
    if (typeof data === "object" && (data.encoding === "base64" || data.type === "Buffer") && typeof data.data === "string") {
      return decodeBase64ToUint8Array(data.data);
    }
    return new Uint8Array();
  }

  function attachmentPreviewKind(file, dataKindResolver) {
    if (!file || typeof file !== "object") return "";
    const mime = String(file.mimeType || file.contentType || "").toLowerCase().split(";")[0].trim();
    const name = String(file.filename || file.name || "").toLowerCase();
    const generic = !mime || mime === "application/octet-stream";
    if (mime === "application/pdf" || mime === "application/x-pdf") return "pdf";
    if (mime.startsWith("image/") && mime !== "image/svg+xml" && !mime.includes("tiff") && !mime.includes("heic") && !mime.includes("heif")) {
      return "image";
    }
    const resolver = typeof dataKindResolver === "function"
      ? dataKindResolver
      : (typeof globalThis !== "undefined" ? globalThis.morrowAttachmentDataKind : null);
    const dataKind = typeof resolver === "function" ? resolver(file) : "";
    if (dataKind) return dataKind;
    if (mime === "text/calendar" || mime === "application/ics") return "ics";
    if ((generic || mime === "text/plain") && name.endsWith(".ics")) return "ics";
    if (!generic) return "";
    if (name.endsWith(".pdf")) return "pdf";
    if (/\.(png|jpe?g|gif|webp|bmp|avif|apng|ico)$/.test(name)) return "image";
    return "";
  }

  function previewMime(file, kind) {
    if (kind === "pdf") return "application/pdf";
    const mime = String((file && (file.mimeType || file.contentType)) || "").toLowerCase().split(";")[0].trim();
    if (mime.startsWith("image/") && mime !== "image/svg+xml") return mime === "image/jpg" ? "image/jpeg" : mime;
    const name = String((file && (file.filename || file.name)) || "").toLowerCase();
    if (name.endsWith(".png") || name.endsWith(".apng")) return "image/png";
    if (name.endsWith(".gif")) return "image/gif";
    if (name.endsWith(".webp")) return "image/webp";
    if (name.endsWith(".bmp")) return "image/bmp";
    if (name.endsWith(".avif")) return "image/avif";
    if (name.endsWith(".ico")) return "image/x-icon";
    return "image/jpeg";
  }

  function zipSaveFilename(subject) {
    const cleaned = String(subject || "")
      .replace(/[\u0000-\u001f\u007f\\/:*?"<>|]/g, " ")
      .trim()
      .replace(/\s+/g, " ");
    let base = "attachments";
    if (cleaned && cleaned !== "." && cleaned !== "..") {
      const clipped = Array.from(cleaned).slice(0, 80).join("").replace(/[. ]+$/g, "").trim();
      const stem = clipped.split(".")[0].replace(/ +$/g, "");
      if (clipped && clipped !== "." && clipped !== ".." && !ZIP_RESERVED_DEVICE_RE.test(stem)) {
        base = clipped;
      }
    }
    return `${base}.zip`;
  }

  function pdfPreviewError(error, inCompose) {
    const name = error && error.name;
    if (name === "AbortError") return "";
    const message = name === "PasswordException"
      ? "This PDF is password-protected."
      : "This PDF could not be previewed.";
    return inCompose ? message : message + " Save or Open it instead.";
  }

  function attachmentTaskKey(email, ids) {
    return JSON.stringify([String(email.id), ids]);
  }

  function attachmentTaskCopy(task) {
    if (task.cancelRequested) return `${task.label}: cancelling…`;
    const phases = {
      choosing: "Choose a save location…",
      queued: "Waiting for mailbox…",
      connecting: "Connecting…",
      downloading: "Downloading…",
      ready: task.cached ? "Using cached file…" : "Download complete…",
      packing: "Creating ZIP…",
      waitingToSave: "Waiting to save…",
      writing: "Saving…",
      opening: "Opening application…",
    };
    const bytes = task.phase === "downloading" && task.loaded > 0
      ? ` (${Math.ceil(task.loaded / 1024).toLocaleString()} KiB received)`
      : "";
    const file = task.count > 1 ? ` File ${(task.index || 0) + 1} of ${task.count}.` : "";
    return `${task.label}: ${phases[task.phase] || "Waiting…"}${bytes}${file}`;
  }

  function createAttachmentPreviewController(options = {}) {
    const activeUrls = new Set();
    let currentUrl = "";
    let activeAbort = null;
    let token = 0;

    function resolveUrlApi(override) {
      if (override && typeof override.revokeObjectURL === "function") return override;
      if (options.urlApi && typeof options.urlApi.revokeObjectURL === "function") return options.urlApi;
      return typeof URL !== "undefined" ? URL : null;
    }

    function rememberUrl(url, urlApi) {
      const next = typeof url === "string" ? url : "";
      const api = resolveUrlApi(urlApi);
      const previous = currentUrl;
      currentUrl = next;
      if (previous && previous !== next) {
        activeUrls.delete(previous);
        api?.revokeObjectURL?.(previous);
      }
      if (next) activeUrls.add(next);
      return currentUrl;
    }

    function createBlobUrl(bytes, mime, urlApi) {
      const api = resolveUrlApi(urlApi);
      if (!api || typeof api.createObjectURL !== "function") return "";
      const blob = new Blob([bytes], { type: mime });
      const url = api.createObjectURL(blob);
      rememberUrl(url, api);
      return url;
    }

    function revokeCurrentUrl(urlApi) {
      if (!currentUrl) return false;
      const api = resolveUrlApi(urlApi);
      const url = currentUrl;
      currentUrl = "";
      activeUrls.delete(url);
      api?.revokeObjectURL?.(url);
      return true;
    }

    function revokeAllUrls(urlApi) {
      const api = resolveUrlApi(urlApi);
      let revoked = 0;
      if (currentUrl) activeUrls.add(currentUrl);
      for (const url of Array.from(activeUrls)) {
        activeUrls.delete(url);
        api?.revokeObjectURL?.(url);
        revoked += 1;
      }
      currentUrl = "";
      return revoked;
    }

    function beginAbortController() {
      if (activeAbort) {
        activeAbort.abort();
        activeAbort = null;
      }
      activeAbort = new AbortController();
      return activeAbort;
    }

    function abortActive() {
      if (!activeAbort) return false;
      const controller = activeAbort;
      activeAbort = null;
      controller.abort();
      return true;
    }

    function nextToken() {
      token += 1;
      return token;
    }

    function getToken() {
      return token;
    }

    function getCurrentUrl() {
      return currentUrl;
    }

    function getActiveUrlCount() {
      return activeUrls.size;
    }

    function isActive() {
      return activeUrls.size > 0 || activeAbort !== null;
    }

    function reset(urlApi) {
      token += 1;
      abortActive();
      const revoked = revokeAllUrls(urlApi);
      return { token, revoked };
    }

    return {
      rememberUrl,
      createBlobUrl,
      revokeCurrentUrl,
      revokeAllUrls,
      beginAbortController,
      abortActive,
      nextToken,
      getToken,
      getCurrentUrl,
      getActiveUrlCount,
      isActive,
      reset,
    };
  }

  return {
    decodeBase64ToUint8Array,
    decodeAttachmentBytes,
    attachmentPreviewKind,
    previewMime,
    zipSaveFilename,
    pdfPreviewError,
    attachmentTaskKey,
    attachmentTaskCopy,
    createAttachmentPreviewController,
  };
});

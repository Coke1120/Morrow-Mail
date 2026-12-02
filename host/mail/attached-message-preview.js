"use strict";

const { Worker, isMainThread, parentPort, workerData } = require("node:worker_threads");
const { LIMITS } = require("./mbox-reader");
const { matches } = require("../../shared/attached-message-preview");

const MAX_BYTES = 4 * 1024 * 1024;
const BODY_CHARS = LIMITS.headers;
const PREVIEW_MS = 4000;
const invalid = () => Object.assign(new Error("This attachment could not be read as an email message."), { code: "invalid-message-preview" });
const tooLarge = () => Object.assign(new Error("This attached message exceeds the 4 MiB preview limit. Save it to keep the original."), { code: "too-large" });

async function project(raw) {
  const headers = raw.subarray(0, LIMITS.headers).toString("latin1").split(/\r?\n\r?\n/, 2);
  if (headers.length !== 2 || !/^(?:from|to|subject|date|message-id):/im.test(headers[0])) throw invalid();
  const { simpleParser } = require("mailparser");
  const message = await simpleParser(raw, {
    maxHeadSize: LIMITS.headers, skipHtmlToText: true, skipTextToHtml: true, skipImageLinks: true,
    keepCidLinks: true, ignoreEmbedded: true,
  });
  const contentType = message.headers.get("content-type");
  if (contentType?.value?.startsWith("multipart/")) {
    const boundary = contentType.params?.boundary;
    if (!boundary || boundary.length > 200 || !raw.toString("latin1").split("\n")
      .some(line => line.trimEnd() === "--" + boundary + "--")) throw invalid();
  }
  const html = typeof message.html === "string" ? message.html : "";
  const plain = message.text || "";
  // MailParser substitutes the current time for an invalid Date header.
  const rawDate = message.headerLines.find(field => field.key === "date")?.line;
  const sentAt = rawDate ? Date.parse(rawDate.slice(rawDate.indexOf(":") + 1).replace(/\r?\n[ \t]+/g, " ")) : NaN;
  // Prefer readable text when the HTML exceeds the rendering budget.
  return {
    from: (message.from?.text || "").slice(0, 1024),
    subject: (message.subject || "").slice(0, 1024),
    date: Number.isFinite(sentAt) ? new Date(sentAt).toISOString() : null,
    htmlBody: html.length <= BODY_CHARS ? html : "",
    textBody: plain.slice(0, BODY_CHARS),
    files: message.attachments.filter(file => file.contentDisposition !== "inline" || !file.related)
      .slice(0, LIMITS.attachments).map(file => (file.filename || "Unnamed attachment").slice(0, 512)),
    truncated: html.length > BODY_CHARS || plain.length > BODY_CHARS || message.attachments.length > LIMITS.attachments,
  };
}

let active = 0;
async function parse(raw, signal) {
  signal.throwIfAborted();
  if (raw.byteLength > MAX_BYTES) throw tooLarge();
  if (active >= 2) throw Object.assign(new Error("Two attached messages are already being previewed. Try again shortly."), { code: "preview-busy" });
  const input = Uint8Array.from(raw);
  const worker = new Worker(__filename, {
    workerData: input, transferList: [input.buffer],
    resourceLimits: { maxOldGenerationSizeMb: 64, stackSizeMb: 4 },
  });
  active += 1;
  try {
    return await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(invalid()), PREVIEW_MS);
      const abort = () => reject(signal.reason);
      worker.once("message", result => result ? resolve(result) : reject(invalid()));
      worker.once("error", () => reject(invalid()));
      worker.once("exit", () => reject(invalid()));
      signal.addEventListener("abort", abort, { once: true });
      worker.once("exit", () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", abort);
      });
    });
  } finally {
    await worker.terminate().catch(() => {});
    active -= 1;
  }
}

if (!isMainThread && require.main === module) {
  project(Buffer.from(workerData.buffer)).then(result => parentPort.postMessage(result), () => parentPort.postMessage(null));
}

module.exports = { MAX_BYTES, matches, parse, tooLarge };

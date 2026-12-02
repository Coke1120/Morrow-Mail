"use strict";

const COPY_CHANNEL = "mail-list:copyAsTable";
const MAX_ROWS = 500;
const MAX_FIELD = 16_384;
const headers = "From\tSubject\tReceived\tMorrow link";

function spreadsheetCell(value) {
  let text = value.replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]+/g, " ");
  // Spreadsheet apps may trim whitespace or ignore formatting marks before
  // recognizing a formula. Quote the value as text before it reaches them.
  if (/^[\s\p{Cf}]*[=+\-@＝＋－＠]/u.test(text)) text = "'" + text;
  return text.includes('"') ? '"' + text.replace(/"/g, '""') + '"' : text;
}

function receiptTime(value) {
  if (typeof value !== "string" && !Number.isSafeInteger(value)) return "";
  const date = new Date(value);
  return Number.isFinite(date.getTime()) ? date.toISOString() : "";
}

function copyMailListTable(rows, { mintLink, writeText }) {
  if (!Array.isArray(rows) || !rows.length || rows.length > MAX_ROWS || rows.some(row =>
    !row || typeof row.from !== "string" || row.from.length > MAX_FIELD
    || typeof row.subject !== "string" || row.subject.length > MAX_FIELD)) {
    return { ok: false, message: "Select up to 500 visible messages with supported headers and try again." };
  }
  const cells = rows.map(({ from, subject, received, link }) => [
    spreadsheetCell(from), spreadsheetCell(subject), receiptTime(received), link ? mintLink(link) || "" : "",
  ].join("\t"));
  writeText([headers, ...cells].join("\r\n"));
  return { ok: true, count: cells.length };
}

function createCopyMailListTable({ allowed, mint, canOpenLinks, writeText }) {
  return (event, rows) => {
    if (!allowed(event)) return { ok: false };
    let linksReady;
    return copyMailListTable(rows, {
      mintLink(target) {
        if (!Number.isSafeInteger(target.bodyEpoch) || target.bodyEpoch < 0) return "";
        try {
          const url = mint(target, { metadataProof: true });
          if (url && (linksReady ??= canOpenLinks())) return url;
        } catch { /* A local link can be unavailable even when the headers are usable. */ }
        return "";
      },
      writeText,
    });
  };
}

module.exports = { COPY_CHANNEL, createCopyMailListTable };

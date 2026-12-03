(function (root) {
  function kind(file) {
    const mime = String(file?.mimeType || file?.contentType || "").toLowerCase().split(";")[0].trim();
    const name = String(file?.filename || file?.name || "").toLowerCase();
    if (mime === "text/csv" || mime === "application/csv") return "csv";
    if (mime === "text/tab-separated-values") return "tsv";
    if (mime === "application/zip" || mime === "application/x-zip-compressed") return "zip";
    if (!mime || mime === "application/octet-stream" || mime === "text/plain") {
      if (name.endsWith(".csv")) return "csv";
      if (name.endsWith(".tsv")) return "tsv";
      if (mime !== "text/plain" && name.endsWith(".zip")) return "zip";
    }
    return "";
  }
  if (typeof module === "object" && module.exports) module.exports = kind;
  else root.morrowAttachmentDataKind = kind;
})(globalThis);

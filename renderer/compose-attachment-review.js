/* Local check for missing attachments (exact filenames + false-positive-safe natural phrases). */
(function (root, factory) {
  if (typeof module === "object" && module.exports) module.exports = factory();
  else root.morrowComposeAttachmentReview = factory();
})(typeof window === "object" ? window : globalThis, function () {
  // Exact-filename declarations keep strict syntax and extension matching.
  const declaration = /^(?:attached\s+(?:is|are)\s+|attached\s*:\s*|please\s+find\s+attached\s+|i(?:\s+have|['’]ve)\s+attached\s+)(.+)$/i;
  const passive = /^(.+?)\s+(?:is|are)\s+attached$/i;
  const historyBoundary = /^(?:>|--$|-{2,}\s*(?:original|forwarded) message\s*-*|begin forwarded message:?$|on\s+.{1,240}\s+wrote\s*:$|(?:在|於|于)\s*.{1,240}(?:寫道|写道)\s*[:：]$|-{2,}\s*(?:原始郵件|原始邮件|轉寄郵件|转发邮件)\s*-*$)/i;
  const extensions = "pdf|csv|tsv|xlsx?|xlsm|docx?|pptx?|txt|zip|png|jpe?g|webp|gif|tiff?|eml|msg|ics|odt|ods|odp|rtf";
  const bare = new RegExp(`^[\\p{L}\\p{N}_-][\\p{L}\\p{M}\\p{N}_.-]*\\.(?:${extensions})$`, "iu");
  const quoted = new RegExp(`^[\\p{L}\\p{N}_-][\\p{L}\\p{M}\\p{N}_. ()&+-]*\\.(?:${extensions})$`, "iu");

  // Natural-language attachment promise phrases (English + Traditional/Simplified Chinese).
  // Fired only when zero files are attached and guarded against links, negations, requests,
  // conditionals, future promises, and quoted reply history.
  const phraseExclusion = /https?:\/\/|\b(?:not\s+attached|no\s+attachments?|without\s+(?:an?\s+)?attachments?|haven['’]?t\s+attached|have\s+not\s+attached|didn['’]?t\s+attach|did\s+not\s+attach|will\s+(?:attach|send)|shall\s+(?:attach|send)|going\s+to\s+attach|to\s+be\s+attached|(?:please|kindly|could\s+you|can\s+you|would\s+you)\s+attach|if\s+(?:approved|needed|required|requested))\b|(?:未|沒|没|沒有|没有|無|无|不用|不必|無需|无需|毋須|毋需|請|请|麻煩|麻烦|煩請|烦请|將會|将会|會|会|稍後|稍后|之後|之后|後補|后补)\s*附(?:件|上|檔|档)?/i;
  const englishPhrase = /(?:please\s+(?:see|find|check|review)\s+(?:the\s+)?attached\b|\b(?:see|find)\s+attached\b|\bi(?:\s+have|['’]ve)\s+attached\b|\b(?:the\s+)?attached\s+(?:file|files|document|documents|doc|docs|invoice|invoices|receipt|receipts|report|reports|pdf|spreadsheet|sheet|deck|slides|contract|proposal|statement|quote|form|photo|photos|image|images|screenshot|screenshots|summary|pack|copy|copies|draft|drafts|schedule|roster|list|agreement|letter|resume|cv)\b|\b(?:attachment|attachments)\s+(?:is\s+|are\s+)?(?:enclosed|included|attached)\b|\b(?:have|has)\s+enclosed\b)/i;
  const cjkPhrase = /(?:(?:詳見|详见|請見|请见|見|见|參見|参见|請查閱|请查阅|請參閱|请参阅|查收|請查收|请查收)\s*附件|附件(?:如下|已附|已夾帶|已夹带|包含|為|为|內含|内含|附上|見下|见下)|附上|(?:已|隨函|随函|隨信|随信)?夾帶(?:了|著)?(?:檔案|文件|附件)|(?:已|随函|随信)?夹带(?:了|着)?(?:文件|附件)|已附(?:件|檔|档))/u;

  function readNames(raw) {
    // Read all items or reject the line. Do not harvest a plausible substring
    // from "report.pdf if approved" or from an unquoted multiword filename.
    const names = [];
    let rest = raw.trim();
    while (rest && names.length < 12) {
      const match = rest.match(/^(?:"([^"]+)"|“([^”]+)”|([^\s,]+))/u);
      if (!match) return [];
      const name = match[1] || match[2] || match[3];
      if (name.length > 160 || !(match[3] ? bare : quoted).test(name)) return [];
      names.push(name);
      rest = rest.slice(match[0].length);
      if (!rest.trim()) return names;
      const separator = rest.match(/^(?:\s*,\s*(?:and\s+)?|\s+and\s+)/i);
      if (!separator || !rest.slice(separator[0].length).trim()) return [];
      rest = rest.slice(separator[0].length);
    }
    return [];
  }

  function hasNaturalAttachmentPromise(line) {
    if (phraseExclusion.test(line)) return false;
    return englishPhrase.test(line) || cjkPhrase.test(line);
  }

  function missing(authoredText, files) {
    if (typeof authoredText !== "string" || authoredText.length > 32000) return [];
    const included = new Set((Array.isArray(files) ? files : [])
      .filter(file => typeof file?.filename === "string").map(file => file.filename.normalize("NFC")));
    const seen = new Set();
    const seenPhrases = new Set();
    const findings = [];
    for (const raw of authoredText.split(/\r?\n/u)) {
      const line = raw.trim();
      if (historyBoundary.test(line)) break;
      if (line.length > 280 || !line || /[\u0000-\u001f\u007f]/u.test(line)) continue;
      const sentence = line.replace(/\.$/, "");
      const names = readNames((sentence.match(declaration) || sentence.match(passive))?.[1] || "");
      if (names.length) {
        for (const filename of names) {
          const key = filename.normalize("NFC");
          if (included.has(key) || seen.has(key)) continue;
          seen.add(key);
          findings.push({ filename, line });
          if (findings.length === 8) return findings;
        }
        continue;
      }
      if (included.size === 0 && !seenPhrases.has(line) && hasNaturalAttachmentPromise(line)) {
        seenPhrases.add(line);
        findings.push({ filename: "Attachment mentioned", line, kind: "phrase" });
        if (findings.length === 8) return findings;
      }
    }
    return findings;
  }

  return { missing };
});

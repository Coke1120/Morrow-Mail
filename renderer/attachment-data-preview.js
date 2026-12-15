(function () {
  const panel = () => document.getElementById("attachment-preview-data");

  function clear() {
    const container = panel();
    if (!container) return;
    container.replaceChildren();
    container.hidden = true;
  }

  function render(data, status) {
    const container = panel();
    if (!container) return;
    const zip = data.type === "zip";
    const values = zip ? data.entries.map(entry => [entry.name, String(entry.bytes)]) : data.rows;
    const headings = zip ? ["Entry path", "Uncompressed bytes"]
      : Array.from({ length: data.columns }, (_, index) => String(index + 1));
    const tabular = document.createElement("table");
    const caption = tabular.createCaption();
    caption.textContent = zip ? "ZIP directory"
      : data.type === "tsv" ? "TSV · Delimiter: tab" : "CSV · Delimiter: comma";
    const header = tabular.createTHead().insertRow();
    for (const label of headings) {
      const column = document.createElement("th");
      column.scope = "col";
      column.textContent = label;
      header.append(column);
    }
    const body = tabular.createTBody();
    for (const fields of values) {
      const row = body.insertRow();
      for (let column = 0; column < headings.length; column += 1) {
        row.insertCell().textContent = fields[column] ?? "";
      }
    }
    container.replaceChildren(tabular);
    container.hidden = false;
    if (!status) return;
    status.hidden = false;
    status.textContent = zip ? `${values.length} entries · 250-entry preview limit.`
      : `Showing ${values.length} of ${data.total} rows · 100-row preview limit.`;
    if (data.shortened) status.textContent += " The preview shows up to 32 columns and 4,096 characters per cell.";
  }

  window.morrowAttachmentDataPreview = { clear, render };
})();

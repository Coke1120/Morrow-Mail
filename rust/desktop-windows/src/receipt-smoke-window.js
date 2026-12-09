async expected => {
  const save = document.getElementById("save");
  const status = document.getElementById("status");
  const wait = async check => {
    for (let i = 0; i < 100; i++) {
      if (check()) return true;
      await new Promise(resolve => setTimeout(resolve, 25));
    }
    return false;
  };
  if (window.morrow || !window.receiptPdf || !await wait(() =>
    !save.disabled && document.querySelector("#pages canvas")?.width > 0)) return;
  for (const [assetPath, expectedMime] of [
    ["cmaps/Adobe-CNS1-UCS2.bcmap", "application/octet-stream"],
    ["standard_fonts/FoxitSerif.pfb", "application/octet-stream"],
    ["standard_fonts/LiberationSans-Regular.ttf", "font/ttf"],
    ["standard_fonts/LiberationSans-Bold.ttf", "font/ttf"],
  ]) {
    const resource = await fetch("./vendor/pdfjs/" + assetPath);
    const bytes = await resource.arrayBuffer();
    if (!resource.ok || resource.headers.get("content-type") !== expectedMime || !bytes.byteLength) return;
  }
  save.click();
  if (await wait(() => !save.disabled && status.textContent === expected)) {
    document.getElementById("cancel").click();
  }
}

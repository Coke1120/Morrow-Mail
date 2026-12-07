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
  save.click();
  if (await wait(() => !save.disabled && status.textContent === expected)) {
    document.getElementById("cancel").click();
  }
}

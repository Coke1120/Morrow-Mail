const preview = payload => morrow.invoke("receipt-pdf:smokeWindow", payload);
async function waitForPreview(id, expected) {
  for (let i = 0; i < 100; i++) {
    if (await preview({ id }) === expected) return;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error("Receipt PDF did not reach expected state: " + expected);
}
const first = await preview({ open: true });
await waitForPreview(first, true);
await preview({ id: first, exercise: true });
await waitForPreview(first, null);
const second = await preview({ open: true });
await waitForPreview(second, true);
if (first === second || await preview({ id: first, exercise: true }) !== null) {
  throw new Error("A closed Receipt PDF generation affected its replacement");
}
await preview({ id: second, exercise: true });
await waitForPreview(second, null);

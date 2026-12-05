const assert = (ok, message) => { if (!ok) throw new Error(message); };
const wait = async (find, message) => {
  for (let i = 0; i < 160; i++) {
    const value = await find();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(message + " / " + document.querySelector("#status")?.textContent);
};
const body = '#reader .body.is-plain[aria-label="Message body"]';
const expected = "Committed writer body — 收件匣 🌱";
const checkBody = () => wait(() => document.querySelector(body)?.innerText === expected, "Committed body missing");
if (location.search === "?role=reader") {
  await checkBody();
  return "Standalone writer snapshot Reader passed";
}

const row = await wait(() => document.querySelector('#message-list [data-email-id="committed"] button.message'),
  "Committed message did not reach native Mail");
row.click();
await checkBody();
const page = { accountId: "selected", folderId: "INBOX" };
const emails = (await morrow.invoke("mail:listFromCache", page)).data.emails;
assert(emails.length === 1 && emails[0].id === "committed", "Other scope or later commit leaked");
const accounts = (await morrow.invoke("mail:listAccounts")).data;
assert(accounts.length === 1 && accounts[0].id === "selected", "Other account exposed");
const rejected = (channel, payload) => morrow.invoke(channel, payload).then(() => false, () => true);
assert(await rejected("mail:listFromCache", { ...page, folderId: "Archive" }), "Archive admitted");
assert(await rejected("mail:openEmail", { ...page, emailId: "other-folder" }), "Other folder body admitted");
assert(await rejected("mail:openEmail", { ...page, emailId: "later" }), "Later body admitted");
assert(await rejected("mail:markRead", { ...page, emailId: "committed" }), "Read-state write admitted");
await morrow.openReaderWindow({ accountId: "selected", messageId: "committed" });
await wait(async () => (await morrow.invoke("reader:smokeStatus")) === 1, "Standalone Reader did not pass");
return "Writer snapshot Mail and Reader passed";

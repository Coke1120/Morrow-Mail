"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { app, BrowserWindow } = require("electron");
const { sourceSections, validateAnswer } = require("../host/reader-question");

const root = process.env.MORROW_READER_FIXTURE_ROOT;
assert.ok(root && path.isAbsolute(root), "set MORROW_READER_FIXTURE_ROOT to an isolated absolute directory");
fs.mkdirSync(root, { recursive: true, mode: 0o700 });
const profile = fs.mkdtempSync(path.join(root, "reader-"));
app.setPath("userData", profile);
app.commandLine.appendSwitch("disable-background-networking");

const contents = '<p>Use the main doors before 17:40.</p>'
  + '<p>After 17:40 use the <strong>Market Lane</strong> side entrance.</p>'
  + '<blockquote>Quoted instructions mention the main doors.</blockquote>'
  + '<p style="display:none">Hidden Market Lane note.</p>'
  + '<details><summary>More</summary>Hidden Market Lane note.</details>'
  + '<p style="content-visibility:hidden">Hidden Market Lane note.</p>'
  + '<p style="opacity:0">Hidden Market Lane note.</p>'
  + '<dl><dt>Previous venue</dt><dd>West Square</dd></dl>';
const sections = sourceSections({ bodyComplete: true, htmlBody: contents }, "html");
const citation = "After 17:40 use the Market Lane side entrance.";
const conflicting = "Quoted instructions mention the main doors.";
assert.deepEqual(sections.map(s => s.quoted), [false, true, false]);
assert.doesNotMatch(sections.map(s => s.text).join(" "), /Hidden Market Lane/);
assert.throws(() => sourceSections({ bodyComplete: false, htmlBody: contents }, "html"), /complete/);
const reviewed = validateAnswer({
  finishReason: "stop",
  text: JSON.stringify({ status: "answered", answer: "Use the side entrance.", passages: [citation] }),
}, sections);
assert.equal(reviewed.passages[0].text, citation);
assert.equal(validateAnswer({
  finishReason: "stop",
  text: JSON.stringify({ status: "answered", answer: "Use the doors.", passages: ["the main doors"] }),
}, sections), null);
const uncertain = validateAnswer({
  finishReason: "stop",
  text: JSON.stringify({ status: "conflicting", answer: "", passages: [citation, conflicting] }),
}, sections);
assert.equal(uncertain.status, "conflicting");
assert.equal(validateAnswer({
  finishReason: "stop",
  text: JSON.stringify({ status: "conflicting", answer: "", passages: ["Market Lane", citation] }),
}, sections), null);

async function run() {
  const fixture = path.join(profile, "reader.html");
  fs.writeFileSync(fixture, "<!doctype html><body><main class='reader'><button id='open'>Ask</button>"
    + "<div id='message' class='body is-html'>" + contents + "</div></main>");
  const win = new BrowserWindow({ show: false, webPreferences: { sandbox: true } });
  try {
    await win.loadFile(fixture);
    for (const file of ["reader-find.js", "reader-question.js"]) {
      await win.webContents.executeJavaScript(fs.readFileSync(path.join(__dirname, "../renderer", file), "utf8"));
    }
    const result = await win.webContents.executeJavaScript(`(async () => {
      const find = window.morrowReaderFind;
      let body = document.getElementById("message");
      const search = find.createReaderFind(document);
      const ensure = (condition, detail) => { if (!condition) throw new Error(detail); };
      const settle = () => new Promise(resolve => setTimeout(resolve, 0));
      const open = document.getElementById("open");
      open.focus();
      ensure(search.open(body), "finder opened");
      const query = document.querySelector(".reader-find input");
      const queryStatus = document.querySelector(".reader-find [role=status]");
      function searchText(value) {
        query.value = value;
        query.dispatchEvent(new Event("input", { bubbles: true }));
      }
      searchText("main doors");
      ensure(queryStatus.textContent === "1 of 2", "find both visible occurrences");
      document.querySelector(".reader-find button:nth-of-type(2)").click();
      ensure(queryStatus.textContent === "2 of 2", "next");
      document.querySelector(".reader-find button:first-of-type").click();
      ensure(queryStatus.textContent === "1 of 2", "previous");
      searchText("Market Lane");
      ensure(queryStatus.textContent === "1 of 1", "hidden text excluded");
      searchText("not available");
      ensure(queryStatus.textContent === "No matches", "zero matches");
      query.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
      ensure(query.closest("form").hidden && document.activeElement === open && !CSS.highlights.has("reader-find"), "Escape reset");
      ensure(find.locatePassage(body, ${JSON.stringify(citation)}).toString() === ${JSON.stringify(citation)}, "markup-spanning citation");
      ensure(!find.locatePassage(body, "the main doors"), "ambiguous original unlinked");
      ensure(!find.locatePassage(body, ${JSON.stringify(conflicting)}, false), "quoted text cannot be cited as current");
      ensure(!find.matchesReviewedText(body, [{ quoted: false, text: "Hidden Market Lane note." }]), "hidden host content cannot be approved");
      const calls = [];
      let response = ${JSON.stringify(reviewed)};
      let deferred;
      const panel = window.morrowReaderQuestion.createReaderQuestion(document, {
        body: () => body, source: () => ({ accountId: "test", emailId: "synthetic", bodyEpoch: 1, format: "html" }), find,
        invoke(channel, params) {
          calls.push([channel, params]);
          if (channel.endsWith("prepare")) return {
            success: true, data: { id: "review", subject: "Concert", destination: "loopback", model: "fixture",
              sections: ${JSON.stringify(sections)} },
          };
          if (channel.endsWith("ask") && response === null) return new Promise(resolve => { deferred = resolve; });
          return { success: true, data: response };
        },
      });
      const buttons = () => [...document.querySelectorAll(".reader-question button")];
      async function reviewAndAsk() {
        ensure(panel.open(open), "question panel opened");
        await settle();
        ensure(document.querySelector(".reader-question details").textContent.includes("Quoted message text"), "source reviewed");
        const input = document.querySelector(".reader-question textarea");
        input.value = "Which entrance after 17:40?";
        input.dispatchEvent(new Event("input"));
        buttons().find(button => button.textContent === "Get answer").click();
        await settle();
      }
      await reviewAndAsk();
      ensure(document.querySelector(".reader-question h4").textContent === "Tentative answer", "supported answer");
      buttons().find(button => button.textContent === "Show in message").click();
      await settle();
      ensure(CSS.highlights.has("reader-question-source"), "citation highlighted");
      panel.close();
      response = ${JSON.stringify(uncertain)};
      await reviewAndAsk();
      ensure(!document.querySelector(".reader-question h4") && document.querySelectorAll(".reader-question blockquote").length === 2, "conflicting passages shown without answer");
      panel.close();
      response = null;
      await reviewAndAsk();
      const requestId = calls.findLast(([channel]) => channel.endsWith("prepare"))[1].requestId;
      panel.close();
      body = document.createElement("div");
      document.querySelector("main").append(body);
      deferred({ success: true, data: ${JSON.stringify(reviewed)} });
      await settle();
      ensure(calls.some(([channel, params]) => channel.endsWith("cancel") && params.requestId === requestId) &&
        !document.querySelector(".reader-question") && !CSS.highlights.has("reader-question-source"), "cancel and source switch retire stale results");
      body.className = "body is-plain";
      body.innerHTML = "<p>First paragraph</p><p>Second paragraph<br></p>";
      body.lastElementChild.append(document.createTextNode("> Quoted "));
      const quotedLink = document.createElement("a");
      quotedLink.textContent = "paragraph";
      body.lastElementChild.append(quotedLink);
      ensure(search.open(body), "plain finder opened after switching");
      searchText("second paragraph");
      ensure(queryStatus.textContent === "1 of 1", "plain body searched");
      ensure(find.locatePassage(body, "> Quoted paragraph", true), "plain quoted source");
      body.lastElementChild.firstChild.data = "Edited";
      await settle();
      ensure(queryStatus.textContent === "No matches", "same-root mutation rebuilds matches");
      body.append(document.createTextNode("repeat ".repeat(600)));
      searchText("repeat");
      ensure(queryStatus.textContent === "1 of 600" && CSS.highlights.get("reader-find").size === 500,
        "long match list counts all offsets and bounds highlighted ranges");
      document.querySelector(".reader-find button:first-of-type").click();
      ensure(queryStatus.textContent === "600 of 600", "unpainted matches can still be visited");
      document.querySelector(".reader-find button:nth-of-type(2)").click();
      ensure(queryStatus.textContent === "1 of 600", "wrap back to the first page");
      search.close();
      return { find: true, citations: true, retired: true, electron: true };
    })()`);
    assert.deepEqual(result, { find: true, citations: true, retired: true, electron: true });
    console.log("Reader components passed on Electron: find, reviewed passages, conflict, cancellation and source switch.");
  } finally {
    win.destroy();
  }
}
app.whenReady().then(run).then(() => app.exit(0), error => { console.error(error); app.exit(1); });

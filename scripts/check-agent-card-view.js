// Synthetic Agent card view. No live mailbox, network, or consent files.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");

function tick() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function sectionNamed(root, name) {
  return [...root.querySelectorAll(".agent-section")].find((node) => (node.querySelector("h3") || {}).textContent.includes(name));
}

async function rendererChecks() {
  const dom = new JSDOM("<!doctype html><body></body>", { url: "https://morrow.test/agent" });
  const document = dom.window.document;
  if (typeof dom.window.PointerEvent !== "function") {
    dom.window.PointerEvent = class PointerEvent extends dom.window.MouseEvent {
      constructor(type, init) {
        super(type, init || {});
        this.pointerType = init && init.pointerType || "";
      }
    };
  }
  document.body.innerHTML = `
    <p id="status"></p><div id="notice"></div><button id="status-chip" hidden></button><button id="undo" hidden></button>
    <section id="agent-panel" class="primary-space" data-agent-pane="home">
      <div class="space-head">
        <h2 id="agent-greeting">Agent</h2>
        <div class="agent-view-switch" id="agent-view-switch" role="group" aria-label="Todo view">
          <button type="button" id="agent-view-list" data-agent-view="list" aria-pressed="true">List</button>
          <button type="button" id="agent-view-card" data-agent-view="card" aria-pressed="false">Card</button>
        </div>
      </div>
      <div id="agent-status-strip">
        <button type="button" id="agent-strip-ai"><span data-strip-label>AI</span></button>
        <button type="button" id="agent-strip-background"><span data-strip-label>Background</span></button>
        <button type="button" id="agent-strip-mcp"><span data-strip-label>MCP</span></button>
        <button type="button" id="agent-instructions-toggle">Instructions</button>
      </div>
      <div id="agent-setup" hidden><p id="agent-setup-copy"></p><button id="agent-setup-ai"></button><button id="agent-setup-connect"></button></div>
      <div id="agent-nav"><button data-agent-tab="home" aria-controls="agent-home"></button><button data-agent-tab="conversation" aria-controls="agent-conversation"></button><button data-agent-tab="tools" aria-controls="agent-tools"></button></div>
      <div id="agent-skill-chips"></div><details id="agent-safety-review"></details>
      <p id="agent-status"></p><p id="agent-context"></p>
      <div id="agent-home"></div>
      <div id="agent-conversation" hidden><div id="agent-sections"></div></div>
      <div id="agent-tools" hidden></div>
      <div id="agent-proposals"></div><div id="agent-history"></div>
    </section>
    <button type="button" id="outside">Outside</button>`;
  const calls = [];
  let mockBotAccess = { enabled: false, listen: { listening: false }, grants: [{ clientId: "b1", live: true }] };
  let mockAiConfig = { authMode: "chatgpt", hasKey: false };
  let mockChatgptStatus = { connected: true, planEnabled: true };
  let mockAiConsent = { background: true };
  const payload = {
    reason: "ready",
    sections: [
      { id: "needs-you", name: "Needs You", description: "Messages that need a reply or a decision from you.", items: [
        { messageId: "m1", accountId: "ada", subject: "First deadline", unread: true, from: "Ada <ada@example.test>", summary: "Ada asks for the Friday number before noon.", snippet: "Can you send Friday's number?" },
        { messageId: "m2", accountId: "grace", subject: "First deadline", unread: true, from: "Ada <ada@example.test>", summary: "Ada asks for the Friday number before noon." },
      ] },
      { id: "fyi", name: "FYI", description: "Newsletters, receipts, and notices to skim.", items: [
        { messageId: "m4", accountId: "ada", subject: "Newsletter", unread: true, from: "News <news@example.test>", summary: "Weekly notes." },
      ] },
    ],
  };
  dom.window.morrow = {
    invoke: async (channel, body) => {
      calls.push({ channel, payload: body });
      if (channel === "nativeAgent:home:todoUpdate") return { success: true, data: payload };
      if (channel === "bot:getAccess") return { success: true, data: mockBotAccess };
      if (channel === "host:aiGetConfig") return { success: true, data: mockAiConfig };
      if (channel === "host:chatgptStatus") return { success: true, data: mockChatgptStatus };
      if (channel === "host:aiConsentStatus") return { success: true, data: mockAiConsent };
      if (channel === "nativeAgent:learning:observe") return { success: true, data: { suppressed: [], patterns: [] } };
      return { success: true, data: {} };
    },
    on() { return function () {}; },
  };
  const { renderer } = require("./check-ux-workflows");
  const ui = renderer({
    document,
    window: dom.window,
    Node: dom.window.Node,
    HTMLElement: dom.window.HTMLElement,
    Element: dom.window.Element,
    Event: dom.window.Event,
    KeyboardEvent: dom.window.KeyboardEvent,
    PointerEvent: dom.window.PointerEvent,
    MouseEvent: dom.window.MouseEvent,
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
  });
  ui.context.localStorage = dom.window.localStorage;
  const home = document.getElementById("agent-home");
  const mailboxLines = (selector) => [...home.querySelectorAll(selector)].map((node) => node.textContent);
  const expectedMailboxes = ["Receiving mailbox: north@example.test", "Receiving mailbox: south@example.test"];
  ui.run(`
    state.view = "agent";
    state.accountId = "grace";
    state.accounts = [{ id: "ada", email: "north@example.test" }, { id: "grace", email: "south@example.test" }];
    agentPaintPayload = ${JSON.stringify(payload)};
    paintAgentHome(agentPaintPayload);
  `);
  assert.equal(home.dataset.todoView, "list");
  assert.equal(home.querySelectorAll('[data-testid="agent-card"]').length, 0);
  assert.ok(sectionNamed(home, "Needs You").querySelector('[data-testid="agent-todo-actions"]'));
  assert.deepEqual(mailboxLines(".agent-item-copy .agent-mailbox"), expectedMailboxes, "List labels only Needs You items by their own receiving account");
  assert.equal(document.getElementById("agent-view-card").getAttribute("aria-pressed"), "false");

  ui.run("wireAgentTodoView()");
  document.getElementById("agent-view-card").click();
  assert.equal(home.dataset.todoView, "card");
  assert.equal(document.getElementById("agent-view-card").getAttribute("aria-pressed"), "true");
  assert.equal(document.getElementById("agent-view-list").getAttribute("aria-pressed"), "false");
  assert.equal(home.querySelector('[data-testid="agent-todo-actions"]'), null);
  const needs = sectionNamed(home, "Needs You");
  const card = needs.querySelector('[data-testid="agent-card"]');
  const face = card.querySelector("[data-agent-face]");
  const detail = card.querySelector(".agent-card-detail");
  const summary = card.querySelector(".agent-card-summary");
  assert.equal(detail.getAttribute("role"), "group");
  assert.notEqual(detail.getAttribute("role"), "tooltip");
  assert.equal(card.querySelector(".agent-card-sender").textContent, "Ada");
  assert.equal(card.querySelector(".agent-card-subject").textContent, "First deadline");
  assert.equal(card.querySelector(".agent-card-line").textContent, "Ada asks for the Friday number before noon.");
  assert.deepEqual([...card.querySelectorAll(".agent-card-chips button")].map((button) => button.getAttribute("aria-label")), ["Reply", "Done"]);
  assert.deepEqual([...card.querySelectorAll(".agent-card-quick button")].map((button) => button.getAttribute("aria-label")), ["Reply", "Done", "Dismiss"]);
  assert.equal(summary.querySelector("button"), null);
  assert.equal(card.querySelector(".agent-card-class").textContent, "Needs You — Messages that need a reply or a decision from you.");
  assert.equal(card.querySelector(".agent-card-thread").textContent, "Can you send Friday's number?");
  assert.ok(card.querySelector(".agent-select"));
  const fyi = sectionNamed(home, "FYI").querySelector('[data-testid="agent-card"]');
  assert.ok(fyi.querySelector(".agent-select"));
  assert.equal(fyi.querySelector(".agent-select").getAttribute("aria-label"), "Select Newsletter");
  assert.equal(fyi.querySelector(".agent-card-thread").textContent, "Thread · Newsletter");
  assert.equal(needs.querySelector(".agent-section-head").getAttribute("aria-describedby"), null);
  assert.equal(document.querySelector(".space-head").querySelector("[aria-describedby]"), null);
  assert.equal(document.querySelector(".space-head").querySelector(".agent-card-detail"), null);
  assert.equal(detail.hidden, true);
  assert.deepEqual(mailboxLines(".agent-card-face .agent-mailbox"), expectedMailboxes, "Card shows both receiving addresses before disclosure");
  assert.equal(face.getAttribute("title"), "Ada asks for the Friday number before noon.");
  assert.equal(face.getAttribute("aria-describedby"), null);
  assert.equal(calls.length, 0, "painting and switching views does not read or complete mail");

  card.dispatchEvent(new dom.window.PointerEvent("pointerenter", { bubbles: false, pointerType: "mouse" }));
  assert.equal(card.classList.contains("is-open"), true);
  assert.equal(detail.hidden, false);
  assert.equal(face.getAttribute("title"), null, "native title is suppressed while the detail is open");
  assert.equal(face.getAttribute("aria-describedby"), summary.id);
  assert.equal(face.getAttribute("aria-expanded"), "true");
  const described = [...home.querySelectorAll("[aria-describedby]")].filter((node) => node.getAttribute("aria-describedby").split(/\s+/).includes(summary.id));
  assert.deepEqual(described, [face]);
  for (const button of card.querySelectorAll("button")) assert.equal(button.getAttribute("aria-describedby"), null);
  assert.equal(calls.length, 0, "opening the detail does not open the message or complete the todo");
  face.setAttribute("aria-describedby", summary.id + " kept-note");
  card.dispatchEvent(new dom.window.PointerEvent("pointerleave", { bubbles: false, pointerType: "mouse" }));
  assert.equal(card.classList.contains("is-open"), false);
  assert.equal(face.getAttribute("aria-describedby"), "kept-note");
  assert.equal(face.getAttribute("title"), "Ada asks for the Friday number before noon.");

  face.focus();
  assert.equal(card.classList.contains("is-open"), true);
  assert.equal(document.activeElement, face);
  face.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  assert.equal(card.classList.contains("is-open"), false);
  assert.equal(document.activeElement, face);
  assert.equal(face.getAttribute("title"), "Ada asks for the Friday number before noon.");
  assert.equal(face.getAttribute("aria-describedby"), "kept-note");
  card.dispatchEvent(new dom.window.PointerEvent("pointerenter", { bubbles: false, pointerType: "mouse" }));
  assert.equal(card.classList.contains("is-open"), false, "Escape keeps the detail closed until a new pointer entry");
  card.dispatchEvent(new dom.window.PointerEvent("pointerleave", { bubbles: false, pointerType: "mouse" }));
  card.dispatchEvent(new dom.window.PointerEvent("pointerenter", { bubbles: false, pointerType: "mouse" }));
  assert.equal(card.classList.contains("is-open"), true);
  document.getElementById("outside").focus();
  await tick();
  assert.equal(card.classList.contains("is-open"), false, "blur dismisses after focus leaves the card");

  face.focus();
  assert.equal(card.classList.contains("is-open"), true);
  document.getElementById("outside").dispatchEvent(new dom.window.PointerEvent("pointerdown", { bubbles: true, pointerType: "mouse" }));
  assert.equal(card.classList.contains("is-open"), false, "a press outside dismisses the detail");

  const reply = card.querySelector(".agent-card-chips [data-action='reply']");
  reply.dispatchEvent(new dom.window.PointerEvent("pointerdown", { bubbles: true, cancelable: true, pointerType: "touch" }));
  reply.dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(card.classList.contains("is-open"), true);
  assert.equal(calls.length, 0, "the first tap opens the detail and does not run the chip");
  reply.dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].channel, "mail:openEmail");
  assert.equal(calls.some((row) => row.channel === "nativeAgent:home:todoUpdate"), false);
  calls.length = 0;

  const done = card.querySelector(".agent-card-chips [data-action='done']");
  done.click();
  await tick();
  assert.equal(calls[0].channel, "nativeAgent:home:todoUpdate");
  assert.equal(calls[0].payload.status, "done");
  assert.equal(calls[0].payload.messageId, "m1");
  assert.equal(calls.some((row) => row.channel === "mail:markRead" || row.channel === "mail:markReadBatch"), false);
  calls.length = 0;
  sectionNamed(home, "Needs You").querySelector(".agent-card-quick [data-action='dismiss']").click();
  await tick();
  assert.equal(calls[0].payload.status, "dismissed");
  assert.equal(calls[0].payload.accountId, "ada");

  ui.run(`acceptBodyAccounts([{ id: "ada", email: "new-north@example.test" }, { id: "other", email: "other@example.test" }]);`);
  const refreshedMailboxes = mailboxLines(".agent-card-face .agent-mailbox");
  ui.run("acceptBodyAccounts(state.accounts.slice(0, 1));");
  assert.deepEqual({
    refreshedMailboxes,
    singleMailbox: mailboxLines(".agent-mailbox"),
    retainedFyi: fyi.isConnected,
  }, {
    refreshedMailboxes: ["Receiving mailbox: new-north@example.test"],
    singleMailbox: [],
    retainedFyi: true,
  }, "Account refresh updates addresses, drops missing and single-mailbox labels, and retains unrelated cards");

  document.getElementById("agent-view-list").click();
  assert.equal(home.dataset.todoView, "list");
  const listNeeds = sectionNamed(home, "Needs You");
  const listActionBar = listNeeds.querySelector('[data-testid="agent-todo-actions"]');
  assert.ok(listActionBar);
  assert.equal(home.querySelector('[data-testid="agent-card"]'), null);
  assert.equal(document.getElementById("agent-todo-note"), null, "168-word todo note wall is removed");
  assert.equal(dom.window.localStorage.getItem("morrow.agentTodoView"), "list");

  const primaryButtons = [...listActionBar.querySelectorAll(".agent-primary-actions > button")];
  assert.equal(primaryButtons.length, 3, "List row renders 2 primary actions (Reply + Done) plus 1 overflow button");
  const moreBtn = listActionBar.querySelector('[data-action="more"]');
  assert.ok(moreBtn && moreBtn.getAttribute("aria-haspopup") === "menu");
  moreBtn.click();
  const menu = document.querySelector('[data-testid="agent-row-menu"]');
  assert.ok(menu && menu.getAttribute("role") === "menu");
  const menuLabels = [...menu.querySelectorAll('[role="menuitem"]')].map((node) => node.textContent);
  for (const expected of ["Reply All", "Mark as read", "Mark read & done", "Move to FYI", "Move to Other", "Dismiss", "Open in Mail"]) {
    assert.ok(menuLabels.includes(expected), `Overflow menu includes ${expected}`);
  }
  menu.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  assert.equal(document.querySelector('[data-testid="agent-row-menu"]'), null, "Escape closes row menu");
  assert.equal(document.activeElement, moreBtn, "Escape returns focus to overflow trigger");

  // Finding 4: Right-click context menu — left-clicking same row closes menu without triggering peek; scroll & tab switch close menu
  calls.length = 0;
  const firstRow = listNeeds.querySelector(".agent-item.agent-row-interactive");
  assert.ok(firstRow, "List row has agent-row-interactive class");
  firstRow.dispatchEvent(new dom.window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 40, clientY: 60 }));
  assert.ok(document.querySelector('[data-testid="agent-row-menu"]'), "Right-click opens context menu");
  firstRow.dispatchEvent(new dom.window.PointerEvent("pointerdown", { bubbles: true, cancelable: true, button: 0 }));
  firstRow.dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
  await tick();
  assert.equal(document.querySelector('[data-testid="agent-row-menu"]'), null, "Left-clicking same row closes context menu");
  assert.equal(calls.some((row) => row.channel === "mail:openEmail"), false, "Closing context menu by clicking same row does not trigger peek");

  firstRow.dispatchEvent(new dom.window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 40, clientY: 60 }));
  assert.ok(document.querySelector('[data-testid="agent-row-menu"]'));
  document.getElementById("agent-panel").dispatchEvent(new dom.window.Event("scroll"));
  assert.equal(document.querySelector('[data-testid="agent-row-menu"]'), null, "Scrolling #agent-panel closes row menu");

  firstRow.dispatchEvent(new dom.window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 40, clientY: 60 }));
  assert.ok(document.querySelector('[data-testid="agent-row-menu"]'));
  ui.run('showAgentTab("conversation"); showAgentTab("home");');
  assert.equal(document.querySelector('[data-testid="agent-row-menu"]'), null, "Switching agent tab closes row menu");

  // Finding 1: Real bot:getAccess shape (grants[].live, enabled, listen.listening)
  const mcpBtn = document.getElementById("agent-strip-mcp");
  await ui.run("refreshAgentStripMcp()");
  assert.equal(mcpBtn.querySelector("[data-strip-label]").textContent, "MCP · Off", "!enabled never lights green even with live grants");
  assert.equal(mcpBtn.dataset.tone, "neutral");
  mockBotAccess = { enabled: true, listen: { listening: false }, grants: [{ clientId: "b1", live: true }] };
  await ui.run("refreshAgentStripMcp()");
  assert.equal(mcpBtn.querySelector("[data-strip-label]").textContent, "MCP · Not listening", "enabled && !listening shows warn");
  assert.equal(mcpBtn.dataset.tone, "warn");
  mockBotAccess = { enabled: true, listen: { listening: true }, grants: [{ clientId: "b1", live: true }, { clientId: "b2", live: false }] };
  await ui.run("refreshAgentStripMcp()");
  assert.equal(mcpBtn.querySelector("[data-strip-label]").textContent, "MCP · 1 active bot", "enabled && listening counts only live grants");
  assert.equal(mcpBtn.dataset.tone, "ok");

  // Finding 2: Real AI config + host:aiConsentStatus sync
  const aiBtn = document.getElementById("agent-strip-ai");
  const bgBtn = document.getElementById("agent-strip-background");
  await ui.run("refreshAiSetupState()");
  assert.equal(aiBtn.querySelector("[data-strip-label]").textContent, "ChatGPT · Ready");
  assert.equal(aiBtn.dataset.tone, "ok");
  assert.equal(bgBtn.querySelector("[data-strip-label]").textContent, "Background · Auto");
  assert.equal(bgBtn.dataset.tone, "ok");
  mockAiConfig = { authMode: "api_key", hasKey: false };
  mockAiConsent = { background: false };
  await ui.run("refreshAiSetupState()");
  assert.equal(aiBtn.querySelector("[data-strip-label]").textContent, "AI · Set up AI");
  assert.equal(aiBtn.dataset.tone, "warn");
  assert.equal(bgBtn.querySelector("[data-strip-label]").textContent, "Background · Manual");
  assert.equal(bgBtn.dataset.tone, "neutral");

  // Finding 5 (P2): Dismiss dynamicFollow gives immediate 1st-click feedback back to Reply
  const followPayload = {
    reason: "ready",
    sections: [{
      id: "needs-you",
      name: "Needs You",
      items: [{
        messageId: "m-follow",
        accountId: "ada",
        subject: "Invoice attached",
        unread: true,
        from: "Billing <billing@example.test>",
        summary: "Please review the draft.",
        followUps: [{ kind: "draft", label: "Review reply", messageId: "m-follow" }],
      }],
    }],
  };
  ui.run(`agentPaintPayload = ${JSON.stringify(followPayload)}; paintAgentHome(agentPaintPayload);`);
  let followRow = sectionNamed(home, "Needs You").querySelector(".agent-item.agent-row-interactive");
  assert.ok(followRow.querySelector(".agent-pill-primary").textContent.includes("Review reply"));
  followRow.querySelector('[data-action="more"]').click();
  const dismissFollowItem = document.querySelector('[data-testid="agent-row-menu"] [data-action="dismiss-suggestion"]');
  assert.ok(dismissFollowItem && dismissFollowItem.textContent === "Dismiss Review reply");
  dismissFollowItem.click();
  await tick();
  followRow = sectionNamed(home, "Needs You").querySelector(".agent-item.agent-row-interactive");
  assert.ok(followRow.querySelector(".agent-pill-primary").textContent.includes("Reply"), "1st-click Dismiss immediately switches primary button back to Reply");
}

function sourceChecks() {
  const root = path.join(__dirname, "..");
  const html = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
  const head = html.slice(html.indexOf('id="agent-panel"'), html.indexOf('id="agent-nav"'));
  assert.match(head, /id="agent-view-switch"/);
  assert.match(head, /id="agent-view-list"/);
  assert.match(head, /id="agent-view-card"[\s\S]*Card\s*<\/button>/);
  assert.doesNotMatch(head, /agent-card-detail|agent-card-summary|<details|aria-describedby="agent-detail/, "header has the switcher and no second detail disclosure");
  assert.doesNotMatch(html, /class="agent-card-detail"/, "detail is created with the card, not copied into the page");
  const css = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8");
  assert.match(css, /@media \(hover: none\), \(max-width: 720px\)/);
  assert.match(css, /\.agent-card-detail\[hidden\]/);
  const wsCss = fs.readFileSync(path.join(root, "renderer/agent-workspace.css"), "utf8");
  assert.match(wsCss, /#agent-panel\.primary-space\s*\{[^}]*padding:\s*28px 36px 48px/);
  assert.match(wsCss, /#agent-panel\.primary-space:not\(\[data-agent-pane="conversation"\]\)\s*\{[^}]*overflow-x:\s*clip/);
  assert.match(wsCss, /#agent-panel\s+\.agent-item\.agent-row-interactive\s*\{[^}]*flex-direction:\s*row/);
  assert.match(wsCss, /#agent-panel\s+\.agent-card\s*\{[^}]*border:\s*1px solid/);
  assert.doesNotMatch(wsCss, /#0066cc|#0052a3|#0055b3|#4da3ff|#70b5ff|#8cc2ff|rgba\(\s*0,\s*102,\s*204|rgba\(\s*77,\s*163,\s*255/i, "Agent workspace derives accent from :root theme tokens instead of hardcoded Apple blue");
  assert.match(wsCss, /--aw-accent:\s*var\(--accent\b/, "Agent workspace accent derives from :root --accent");
  assert.match(wsCss, /--aw-accent-ink:\s*var\(--accent-ink\b/, "Agent workspace accent ink derives from :root --accent-ink");
  assert.match(wsCss, /--aw-canvas:\s*var\(--paper\b/, "Agent workspace canvas derives from :root --paper");
  assert.match(wsCss, /--aw-surface:[^;]*var\(--paper\b[^;]*var\(--canvas\b/, "Agent workspace surface derives from :root --paper and --canvas");
  assert.match(wsCss, /--aw-hairline:\s*var\(--line\b/, "Agent workspace hairline derives from :root --line");
  assert.match(wsCss, /#agent-panel\s+\.agent-kbd\s*\{[^}]*opacity:\s*1;/, "kbd.agent-kbd keeps full opacity for >= 4.5:1 WCAG AA contrast");
  assert.doesNotMatch(wsCss, /opacity:\s*0\.78/, "low-contrast 0.78 keycap opacity removed");
  assert.match(wsCss, /\.agent-card-chips\s+\.agent-action\[data-action="reply"\]/, "Card Reply pill mirrors List primary button hierarchy");
  assert.match(wsCss, /\.agent-card-chips\s+\.agent-action\[data-action="done"\]/, "Card Done pill mirrors List neutral secondary button hierarchy");
  assert.match(wsCss, /#agent-panel\s*>\s*\.page-busy\s*\{[^}]*align-items:\s*center;[^}]*justify-content:\s*center;[^}]*animation:\s*none;/s, "Agent refresh overlay shows immediate centre-centre spinner");
  assert.match(wsCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)[\s\S]*?#agent-panel\s*>\s*\.page-busy\s+\.page-busy-spin/, "OS reduced-motion stops Agent busy spinner");
  assert.match(wsCss, /:root\[data-reduced-motion="1"\][\s\S]*?#agent-panel\s*>\s*\.page-busy\s+\.page-busy-spin/, "App reduced-motion stops Agent busy spinner");
  const wsJs = fs.readFileSync(path.join(root, "renderer/agent-workspace.js"), "utf8");
  assert.doesNotMatch(wsJs, /\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b/, "agent-workspace.js uses 0 innerHTML");
  assert.doesNotMatch(wsJs, /svg\.classList\./, "agent-workspace.js sets SVG classes via setAttribute");
  assert.match(wsJs, /svg\.setAttribute\("class",\s*className\)/, "createSvg sets class via setAttribute");
  assert.match(wsJs, /ico-p ico-stem/, "alert icon uses semantic ico-p parts");
  assert.match(wsJs, /ico-p ico-hand-min/, "clock icon uses semantic ico-p parts");
  assert.match(wsJs, /ico-p ico-spark-main/, "sparkles icon uses semantic ico-p parts");
  const appJs = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8");
  assert.equal(appJs.includes("aiBackgroundEnabled"), false, "non-existent state.prefs.aiBackgroundEnabled removed");
  assert.match(appJs, /applyAgentMcpStripData\(access\)/, "paintBotAccess syncs MCP strip");
  const catalog = require("../renderer/features-catalog").items.find((row) => row.id === "agent-triage");
  assert.match(catalog.blurb, /Todos switcher includes List and Card/);
  assert.match(catalog.blurb, /page header does not repeat that detail/);
  assert.match(catalog.blurb, /Opening the detail does not open the message or complete the todo/);
}

async function main() {
  sourceChecks();
  await rendererChecks();
  console.log("agent card view ok");
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});

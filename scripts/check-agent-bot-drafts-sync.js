// Synthetic regression checks for Agent Bot Drafts accountId fallback & open-in-compose refresh.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

async function run() {
  const html = fs.readFileSync(path.join(__dirname, "../renderer/index.html"), "utf8");
  const dom = new JSDOM(html, { runScripts: "outside-only", url: "https://morrow.test/agent" });
  const { window } = dom;
  const { document } = window;
  const id = (name) => document.getElementById(name);
  const calls = [];
  const composeCalls = [];
  let failGetAccess = false;
  let botAccessState = {
    enabled: true,
    listen: { listening: true },
    accounts: [{ accountId: "acc-1", email: "ops@example.com", displayName: "Ops" }],
    grants: [{ clientId: "client-1", label: "OpenBot", live: true }],
    drafts: [
      {
        proposalId: "prop-1",
        accountId: "acc-1",
        clientId: "client-1",
        subject: "Quarterly update",
        to: ["lead@example.com"],
        bodyText: "Ready to review.",
        status: "pending",
      },
    ],
  };

  window.morrow = {
    async invoke(channel, payload) {
      calls.push([channel, payload]);
      if (channel === "bot:draftComposeSeed") {
        botAccessState = {
          ...botAccessState,
          drafts: botAccessState.drafts.map((row) => (
            row.proposalId === payload.proposalId ? { ...row, status: "opened" } : row
          )),
        };
        const target = botAccessState.drafts.find((row) => row.proposalId === payload.proposalId);
        return {
          success: true,
          data: {
            proposalId: target.proposalId,
            accountId: target.accountId,
            to: target.to,
            cc: [],
            bcc: [],
            subject: target.subject,
            body: target.bodyText,
          },
        };
      }
      if (channel === "bot:getAccess") {
        if (failGetAccess) return { success: false, error: "refresh unavailable" };
        return { success: true, data: botAccessState };
      }
      return { success: true, data: {} };
    },
  };

  const ui = renderer({
    document,
    window,
    morrowDisplayFormat: require("../shared/display-format"),
    morrowAgentWorkspace: require("../renderer/agent-workspace"),
  });
  ui.context.__recordCompose = (payload) => { composeCalls.push(payload); };
  ui.run(`
    state.view = "agent";
    state.accounts = [];
    state.botAccess = null;
    $("agent-panel").hidden = false;
    presentCompose = async (payload) => { __recordCompose(payload); };
  `);

  const tick = () => new Promise((resolve) => setTimeout(resolve, 10));

  try {
    // 1a. agentBotAccountsCache fallback must match bot:getAccess accounts[].accountId
    ui.run(`applyAgentMcpStripData(${JSON.stringify(botAccessState)})`);
    let card = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    assert.ok(card, "renders bot draft card");
    assert.match(card.textContent, /Mailbox: ops@example\.com/, "agentBotAccountsCache fallback resolves accountId");
    assert.doesNotMatch(card.textContent, /Opened in compose\./, "pending draft does not show opened status yet");

    // 1b. state.botAccess.accounts fallback must also match accounts[].accountId when cache & state.accounts are empty
    ui.run(`
      state.accounts = [];
      agentBotAccountsCache = [];
      state.botAccess = { accounts: [{ accountId: "acc-2", email: "finance@example.com" }] };
      paintAgentBotDrafts({
        drafts: [{
          proposalId: "prop-2",
          accountId: "acc-2",
          clientId: "client-1",
          subject: "Budget check",
          to: ["cfo@example.com"],
          bodyText: "Looks good.",
          status: "pending",
        }],
      });
    `);
    card = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    assert.ok(card, "renders bot draft card from state.botAccess fallback");
    assert.match(card.textContent, /Mailbox: finance@example\.com/, "state.botAccess.accounts fallback resolves accountId");

    // 2a. Clicking "Open in compose" refreshes bot:getAccess and immediately shows "Opened in compose."
    ui.run(`
      state.accounts = [];
      state.botAccess = null;
      applyAgentMcpStripData(${JSON.stringify(botAccessState)});
    `);
    card = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    const openBtn = card.querySelector("[data-card-action='open-compose']");
    assert.ok(openBtn, "open-compose button exists");
    openBtn.click();
    await tick();

    assert.equal(composeCalls.length, 1, "presentCompose called once");
    assert.equal(composeCalls[0].botDraft.proposalId, "prop-1");
    assert.ok(calls.some(([ch]) => ch === "bot:draftComposeSeed"), "bot:draftComposeSeed called");
    assert.ok(calls.some(([ch]) => ch === "bot:getAccess"), "bot:getAccess called to refresh card state");
    card = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    assert.match(card.textContent, /Opened in compose\./, "card immediately reflects opened status after openBotDraft");
    assert.match(card.textContent, /Mailbox: ops@example\.com/, "mailbox line remains visible after refresh");
    assert.match(id("agent-skill-status").textContent, /Opened in compose\./, "agent skill status confirms draft opened");
    assert.equal(id("agent-skill-status").classList.contains("error"), false);

    // 2b. Even if bot:getAccess refresh fails, openBotDraft still updates local card status without failing compose
    botAccessState = {
      ...botAccessState,
      drafts: [
        {
          proposalId: "prop-3",
          accountId: "acc-1",
          clientId: "client-1",
          subject: "Fallback refresh draft",
          to: ["team@example.com"],
          bodyText: "Checking fallback.",
          status: "pending",
        },
      ],
    };
    failGetAccess = true;
    ui.run(`applyAgentMcpStripData(${JSON.stringify(botAccessState)})`);
    card = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    assert.doesNotMatch(card.textContent, /Opened in compose\./);
    card.querySelector("[data-card-action='open-compose']").click();
    await tick();

    card = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    assert.match(card.textContent, /Opened in compose\./, "local fallback marks opened even if bot:getAccess fails");
    assert.equal(id("agent-skill-status").classList.contains("error"), false, "refresh failure does not surface as open error");

    console.log("agent-bot-drafts-sync-ok");
  } finally {
    dom.window.close();
  }
}

module.exports = { run };
if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}

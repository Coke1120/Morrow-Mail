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
  const id = name => document.getElementById(name);
  const calls = [];
  const scrolls = [];
  let snapshot;
  let botAccessState = null;
  window.HTMLElement.prototype.scrollIntoView = function () { scrolls.push(this.id); };
  window.morrow = {
    async invoke(channel, payload) {
      calls.push([channel, payload]);
      if (channel === "emailBrain:runSkill") {
        return { success: true, data: { accepted: true, name: payload.name || "Custom Brief", summary: "Inline result ready.", sections: [{ title: "Highlights", items: ["Test item"] }] } };
      }
      if (channel === "bot:dismissDraftProposal" && botAccessState) {
        botAccessState = {
          ...botAccessState,
          drafts: (botAccessState.drafts || []).map((draft) => (
            draft.proposalId === payload.proposalId ? { ...draft, status: "dismissed" } : draft
          )),
        };
        return { success: true, data: botAccessState };
      }
      return { success: true, data: channel === "nativeAgent:history" ? snapshot : { turns: [] } };
    },
  };
  const ui = renderer({
    document,
    window,
    morrowDisplayFormat: require("../shared/display-format"),
    morrowAgentWorkspace: require("../renderer/agent-workspace"),
  });
  ui.run(`
    state.view = "agent";
    $("agent-panel").hidden = false;
    loadStudio = async () => {};
    loadBrainSkills = async () => {};
    showAgentTab("tools");
  `);
  const history = id("agent-history");
  const proposals = id("agent-proposals");
  const at = "2026-12-19T14:25:00.000Z";
  const rows = () => [...proposals.querySelectorAll(".proposal-row")];
  const entry = runId => history.querySelector(`.history-entry[data-run-id="${runId}"]`);
  const tick = () => new Promise(resolve => setImmediate(resolve));

  try {
    const refusal = {
      id: "refusal", name: "Morning Brief", triggerSource: "scheduled", status: "not_started",
      reason: "consent_required", summary: "Run background AI in Settings → AI.", at, collapsedCount: 5,
    };
    const legacy = { id: "legacy", name: "Earlier skill", summary: "<img src=fixture>", accepted: true };
    const failed = { id: "failed", name: "Morning Brief", triggerSource: "manual", status: "failed", summary: "Model unavailable", at, accepted: false };
    ui.run(`paintAgentHistory(${JSON.stringify({ runs: [refusal, failed, legacy], proposals: [] })})`);
    assert.deepEqual([...entry("refusal").querySelectorAll(".brain-skill-chip")].map(node => node.textContent), ["Scheduled", "Not started", "Repeated ×5"]);
    assert.equal(entry("refusal").querySelector("time").dateTime, at);
    assert.equal(entry("refusal").querySelector("time").textContent, ui.run(`formatBrainTime(${JSON.stringify(at)})`));
    assert.match(entry("failed").textContent, /Manual.*Failed/);
    assert.match(entry("legacy").textContent, /Time not recorded.*Unknown source.*Completed/);
    assert.match(entry("legacy").textContent, /<img src=fixture>/);
    assert.equal(entry("legacy").querySelector("img"), null);
    assert.match(proposals.textContent, /No pending move proposals.*Important mail/);
    assert.equal(id("agent-history-disclaimer"), null);
    assert.equal(id("agent-manage-skills").hidden, true);
    assert.equal(id("agent-triage").hidden, true);
    ui.run('showAgentTab("home")');
    assert.equal(id("agent-manage-skills").hidden, false);
    assert.equal(id("agent-triage").hidden, false);
    ui.run('showAgentTab("tools")');

    const blocked = entry("refusal").querySelector("button");
    blocked.focus();
    assert.equal(document.activeElement, blocked);
    blocked.click();
    assert.equal(document.activeElement, id("agent-skill-status"));
    assert.equal(scrolls.at(-1), "agent-skill-status");
    assert.match(id("agent-skill-status").textContent, /Run background AI/);
    assert.equal(id("agent-skill-open-ai-settings").hidden, false);
    assert.equal(id("agent-panel").dataset.agentPane, "tools");
    assert.deepEqual(calls, []);

    const finished = ["scheduled", "manual"].map(source => ({
      id: source, name: "Organize Inbox", status: "completed", triggerSource: source, at, pendingProposalCount: 1,
    }));
    const moves = ["Scheduled budget", "Manual project"].map((subject, i) => ({
      id: `proposal-${i}`, runId: finished[i].id, subject, labelName: "Planning", status: "pending",
    }));
    snapshot = { runs: [refusal, ...finished, failed, legacy], proposals: moves };
    id("agent-input").value = "Draft question";
    ui.run('onScheduleFired({ accepted: true, result: { name: "Organize Inbox" } })');
    await tick();
    assert.equal(id("agent-input").value, "Draft question");
    assert.deepEqual(calls.map(([channel]) => channel), ["nativeAgent:history"]);
    assert.equal(rows().length, 2);
    assert.equal(entry("refusal").querySelector("button"), blocked, "unchanged rows keep their nodes");

    for (const [i, item] of finished.entries()) {
      const jump = entry(item.id).querySelector(".history-proposals-link");
      assert.equal(jump.textContent, "Review 1 pending proposal");
      assert.equal(jump.getAttribute("aria-controls"), proposals.id);
      jump.focus();
      assert.equal(document.activeElement, jump);
      jump.click();
      assert.equal(scrolls.at(-1), "agent-proposals-wrap");
      assert.equal(rows().length, 1);
      assert.ok(rows()[0].textContent.includes(moves[i].subject));
      assert.ok(rows()[0].querySelector(".hint").textContent.includes(i ? "Manual" : "Scheduled"));
      assert.ok(rows()[0].contains(document.activeElement));
      const reset = proposals.querySelector(".proposal-run-reset");
      assert.equal(reset.textContent, "Show all pending (2)");
      reset.click();
      assert.equal(rows().length, 2);
      assert.ok(proposals.contains(document.activeElement));
    }

    let axePath;
    try {
      axePath = require.resolve(process.env.MORROW_AXE_MODULE || "axe-core/axe.min.js");
    } catch (error) {
      if (process.env.MORROW_AXE_MODULE || error.code !== "MODULE_NOT_FOUND") throw error;
    }
    if (axePath) {
      window.eval(fs.readFileSync(axePath, "utf8"));
      const audit = await window.axe.run(id("agent-tools"), {
        rules: { "color-contrast": { enabled: false } }, // WKWebView covers computed contrast.
        runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] },
      });
      assert.deepEqual(Array.from(audit.violations, item => item.id), []);
    }

    ui.run(`paintAgentHistory({ proposals: ${JSON.stringify(moves.slice(1))} })`);
    assert.equal(entry("scheduled").querySelector(".history-proposals-link"), null);
    assert.equal(rows().length, 1);

    const customSkill = { id: "custom-brief", name: "Custom Brief", description: "User-authored morning focus.", custom: true, schedule: "disabled" };
    ui.run(`paintSkillList($("studio-home"), [${JSON.stringify(customSkill)}], "No home skills.", "run")`);
    const studioRow = id("studio-home").querySelector(".studio-row");
    assert.ok(studioRow.querySelector(".studio-chips .is-custom"));
    assert.deepEqual([...studioRow.querySelectorAll(".studio-actions [data-skill-action]")].map(b => b.dataset.skillAction), ["run", "dry-run", "manage"]);
    assert.equal(id("agent-result").hidden, true);
    studioRow.querySelector("[data-skill-action='run']").click();
    await tick();
    await tick();
    assert.equal(calls.some(([channel]) => channel === "emailBrain:runSkill"), true);
    assert.equal(id("agent-panel").dataset.agentPane, "tools");
    assert.equal(id("agent-result").hidden, false);
    assert.match(id("agent-result").textContent, /Inline result ready\./);
    ui.run(`paintBrainSkillDialog(${JSON.stringify(customSkill)}, "run")`);
    assert.equal(id("brain-skill-dialog-detail").textContent, "User-authored morning focus.");
    assert.deepEqual([...id("brain-skill-dialog-actions").querySelectorAll("[data-skill-action]")].map(b => b.dataset.skillAction), ["run", "dry-run", "remove"]);

    entry("failed").querySelector("button").click();
    await tick();
    assert.equal(id("agent-panel").dataset.agentPane, "conversation");
    assert.equal(calls.at(-1)[0], "nativeAgent:chatShow");
    assert.equal(calls.at(-1)[1].runId, "failed");

    // Slice 2: unified Review & Activity (.agent-action-card) + MCP Bot drafts + real Rust shape + Dismiss + badge reset
    ui.run('showAgentTab("tools")');
    assert.ok(rows()[0].classList.contains("agent-action-card"), "proposal row uses unified .agent-action-card");
    assert.ok(rows()[0].querySelector(".agent-target-badge"), "proposal card shows destination folder badge");
    const longDraftBody = "Line 1: Thanks for reaching out.\nLine 2: Reviewing Q4 contract terms.\nLine 3: Clause 4 looks good to proceed.\nLine 4: Please send the signed PDF by Friday afternoon.";
    botAccessState = {
      enabled: true,
      listen: { listening: true },
      accounts: [{ id: "acc-work-secret", email: "work@example.com" }],
      grants: [{ clientId: "client-openbot-secret", label: "OpenBot", live: true }],
      drafts: [
        {
          proposalId: "raw-prop-secret-id",
          accountId: "acc-work-secret",
          clientId: "client-openbot-secret",
          subject: "Re: Q4 Contract <img src=x>",
          to: ["alex@example.com"],
          bcc: ["legal@example.com"],
          bodyStored: true,
          bodyBytes: 142,
          status: "pending",
        },
        {
          proposalId: "raw-prop-opened-id",
          accountId: "acc-work-secret",
          clientId: "client-openbot-secret",
          subject: "Opened follow-up",
          to: ["pat@example.com"],
          bodyText: longDraftBody,
          status: "opened",
        },
        {
          proposalId: "raw-prop-expired-id",
          accountId: "acc-work-secret",
          clientId: "client-openbot-secret",
          subject: "Expired draft",
          to: ["old@example.com"],
          bodyStored: true,
          bodyBytes: 30,
          status: "expired",
        },
      ],
    };
    ui.run(`applyAgentMcpStripData(${JSON.stringify(botAccessState)})`);
    let botCards = [...id("agent-bot-drafts").querySelectorAll("[data-testid='agent-bot-draft-card']")];
    assert.equal(botCards.length, 2, "expired drafts are filtered out while pending/opened remain");
    const [rustDraftCard, openedDraftCard] = botCards;
    assert.ok(rustDraftCard.classList.contains("agent-action-card"), "bot draft uses .agent-action-card");
    assert.ok(rustDraftCard.textContent.includes("MCP Bot · OpenBot"), "bot card resolves clientId against grants[].clientId");
    assert.ok(rustDraftCard.textContent.includes("Mailbox: work@example.com"), "bot card shows mailbox email");
    assert.ok(rustDraftCard.textContent.includes("Bcc: legal@example.com"), "bot card shows Bcc recipients");
    assert.ok(rustDraftCard.textContent.includes("Draft body saved (142 bytes)"), "bot card shows bodyBytes summary when bodyText is omitted");
    assert.ok(!rustDraftCard.textContent.includes("raw-prop-secret-id"), "bot card does not print raw proposalId");
    assert.ok(!rustDraftCard.textContent.includes("acc-work-secret"), "bot card does not print raw accountId");
    assert.ok(!rustDraftCard.textContent.includes("client-openbot-secret"), "bot card does not print raw clientId");
    assert.equal(rustDraftCard.querySelector("img"), null, "bot card renders plain text only");
    assert.ok(openedDraftCard.textContent.includes("Opened in compose."), "opened bot draft shows status note");
    const previewToggle = openedDraftCard.querySelector(".agent-preview-toggle");
    assert.ok(previewToggle && previewToggle.getAttribute("aria-expanded") === "false");
    previewToggle.click();
    assert.equal(previewToggle.getAttribute("aria-expanded"), "true");
    assert.equal(id("agent-review-count").textContent, "4", "review badge counts 2 move proposals + 2 active bot drafts");
    assert.equal(id("agent-review-count").hidden, false);

    rustDraftCard.querySelector("[data-card-action='dismiss']").click();
    await tick();
    assert.equal(calls.at(-1)[0], "bot:dismissDraftProposal");
    assert.equal(calls.at(-1)[1].proposalId, "raw-prop-secret-id");
    botCards = [...id("agent-bot-drafts").querySelectorAll("[data-testid='agent-bot-draft-card']")];
    assert.equal(botCards.length, 1, "dismissed draft disappears even when Rust returns status: dismissed in drafts");
    assert.equal(id("agent-review-count").textContent, "3");

    botCards[0].querySelector("[data-card-action='dismiss']").click();
    await tick();
    assert.equal(id("agent-bot-drafts").querySelectorAll("[data-testid='agent-bot-draft-card']").length, 0);
    assert.match(id("agent-bot-drafts").textContent, /No external MCP Bot draft proposals waiting\./);
    assert.equal(id("agent-review-count").textContent, "2");

    // Clearing the last move proposal must also sync #agent-review-count to 0 (hidden)
    ui.run('paintAgentHistory({ proposals: [] })');
    assert.equal(rows().length, 0);
    assert.equal(id("agent-review-count").textContent, "0");
    assert.equal(id("agent-review-count").hidden, true);

    // Slice 2: #agent-contact mounted inside Brief This Person card, preserves focus/selection across repaints, & never leaks into ordinary chat
    const briefSkill = { id: "brief-this-person", name: "Brief This Person", description: "Summarize a contact.", person: true, schedule: "disabled" };
    const customPersonSkill = { id: "custom-person-brief", name: "VIP Dossier", description: "Person scoped custom skill.", custom: true, person: true, schedule: "disabled" };
    ui.run(`brainSkillCache = {}; paintSkillList($("studio-home"), [${JSON.stringify(customSkill)}, ${JSON.stringify(briefSkill)}, ${JSON.stringify(customPersonSkill)}], "No home skills.", "run")`);
    const briefRow = id("studio-home").querySelector('.studio-row[data-skill-id="brief-this-person"]');
    assert.ok(briefRow && briefRow.contains(id("agent-contact")), "#agent-contact mounted inside Brief This Person card");
    assert.equal(id("agent-contact-slot").hidden, false);
    id("agent-contact").value = "alice@example.com";
    id("agent-contact").focus();
    ui.run(`paintSkillList($("studio-home"), [${JSON.stringify(customSkill)}, ${JSON.stringify(briefSkill)}, ${JSON.stringify(customPersonSkill)}], "No home skills.", "run")`);
    assert.equal(document.activeElement, id("agent-contact"), "repainting studio-home preserves #agent-contact focus");
    id("agent-contact").type = "text";
    id("agent-contact").focus();
    id("agent-contact").setSelectionRange(2, 5);
    ui.run(`paintSkillList($("studio-home"), [${JSON.stringify(customSkill)}, ${JSON.stringify(briefSkill)}, ${JSON.stringify(customPersonSkill)}], "No home skills.", "run")`);
    assert.equal(document.activeElement, id("agent-contact"), "repainting studio-home preserves #agent-contact focus and selection");
    assert.equal(id("agent-contact").selectionStart, 2);
    assert.equal(id("agent-contact").selectionEnd, 5);
    id("agent-contact").type = "email";
    const ordinaryReq = JSON.parse(ui.run('JSON.stringify(agentChatRequest("What invoices are due?"))'));
    assert.equal(ordinaryReq.contactEmail, undefined, "ordinary chat must not read hidden/skill #agent-contact");
    const personReq = JSON.parse(ui.run('JSON.stringify(agentChatRequest("Brief This Person", "brief-this-person"))'));
    assert.equal(personReq.contactEmail, "alice@example.com", "Brief This Person reads #agent-contact");
    const customPersonReq = JSON.parse(ui.run('JSON.stringify(agentChatRequest("VIP Dossier", "custom-person-brief"))'));
    assert.equal(customPersonReq.contactEmail, "alice@example.com", "studio-home cache enables person-scoped custom skills without Email Brain open");

    // Slice 2: Conversation empty state (Scope Pill + 4 one-click starter cards) & showAgent syncs scope pill
    ui.run('agentTurns = []; agentThreadKey = ""; state.email = null; paintThread(); showAgentTab("conversation");');
    assert.match(id("agent-scope-pill").textContent, /Scope:.*mailbox/);
    const starters = [...id("agent-sections").querySelectorAll(".agent-starter-card")];
    assert.equal(starters.length, 4, "Conversation empty state renders 4 starter cards");
    assert.deepEqual(starters.map(el => el.dataset.starterId), ["morning-brief", "needs-reply", "summarize-fyi", "organize-dry-run"]);
    ui.run('startAgentPoll = () => {}; loadAgent = async () => {}; state.email = { id: "m-1", subject: "Board deck review", from: "ceo@example.com" }; showAgent();');
    assert.match(id("agent-scope-pill").textContent, /Scope: Selected mail · Board deck review/);

    // Regression P1: Pending decisions buttons in tools tab (Open source, Recognize this time, Not me, Clear local decision)
    window.morrowAgentActions = require("../renderer/agent-actions");
    const peeked = [];
    ui.context.peeked = peeked;
    ui.run(`
      state.view = "agent";
      state.accounts = [{ id: "ada", email: "ada@example.test", bodyEpoch: 3 }];
      peekMessage = async (messageId, focus, accountId) => { peeked.push({ messageId, accountId }); };
      showStatus = (text) => { document.getElementById("agent-status").textContent = text; };
      paintAgentHome({
        sections: [
          { id: "needs-you", name: "Needs You", items: [{ messageId: "sec-1", accountId: "ada", subject: "New sign-in notice", from: "security@example.test", unread: false, folderId: "INBOX" }] },
        ],
      });
      showAgentTab("tools");
    `);
    const reviewBtn = (action) => id("agent-review-decisions").querySelector(`button[data-card-action="${action}"]`);
    assert.ok(reviewBtn("open-source"), "tools tab renders Open source button");
    reviewBtn("open-source").click();
    await tick();
    assert.deepEqual(JSON.parse(JSON.stringify(peeked)), [{ messageId: "sec-1", accountId: "ada" }], "tools tab Open source opens message");
    reviewBtn("recognize").click();
    await tick();
    assert.ok(reviewBtn("clear-decision"), "tools tab Recognize this time updates card and reveals Clear local decision");
    assert.match(id("agent-review-decisions").textContent, /Recognized this time/);
    reviewBtn("clear-decision").click();
    await tick();
    assert.ok(reviewBtn("not-me"), "tools tab Clear local decision restores Not me button");
    reviewBtn("not-me").click();
    await tick();
    assert.match(id("agent-review-decisions").textContent, /Not me · still unresolved/);
    // Tab safety guard: decision buttons must reject when not on their owning tab
    assert.equal(ui.run(`showAgentTab("conversation"); currentAgentDecisionRow(agentUxRows().find(r => r.reason), "tools")`), null, "tools decision guard rejects conversation tab");

    // Regression P2: Conversation starter errors render visibly in #agent-status (not hidden #agent-skill-status)
    const chatRequests = [];
    let chatResponder = async () => ({ success: false, error: "Model unavailable" });
    ui.context.chatRequests = chatRequests;
    ui.context.runChatResponder = (payload) => chatResponder(payload);
    ui.run(`
      agentTurns = [];
      agentThreadKey = "";
      agentChatBusy = false;
      setAgentSkillStatus("", false);
      agentPaintPayload = { sections: [{ id: "needs-you", name: "Needs You", items: [{ messageId: "sec-1", accountId: "ada", subject: "Keep me", from: "a@example.test", unread: true, folderId: "INBOX" }] }] };
      call = async (channel, payload) => {
        if (channel === "nativeAgent:chat") {
          chatRequests.push(payload);
          const res = await runChatResponder(payload);
          if (!res.success) throw new Error(res.error);
          return res.data;
        }
        return { turns: [] };
      };
      paintThread();
      showAgentTab("conversation");
    `);
    id("agent-sections").querySelector(`.agent-starter-card[data-starter-id="needs-reply"]`).click();
    await tick();
    assert.match(id("agent-status").textContent, /Model unavailable/, "starter error surfaces in visible #agent-status");
    assert.equal(id("agent-status").classList.contains("error"), true);
    assert.equal(id("agent-skill-status").textContent, "", "starter error does not write to hidden #agent-skill-status");

    // Regression P2b: Morning Brief starter falls back to ordinary chat when morning-brief skill is removed, or surfaces visible error if fallback fails
    chatRequests.length = 0;
    chatResponder = async (payload) => {
      if (payload.skillId === "morning-brief") {
        return { success: false, error: "That skill is no longer installed. Refresh Skills before running it." };
      }
      return { success: true, data: { intent: "chat", turns: [{ id: "t-fb", role: "assistant", text: "Fallback brief ready." }] } };
    };
    ui.run(`agentTurns = []; agentThreadKey = ""; paintThread(); showAgentTab("conversation");`);
    id("agent-sections").querySelector(`.agent-starter-card[data-starter-id="morning-brief"]`).click();
    await tick();
    await tick();
    assert.equal(chatRequests.length, 2, "morning-brief removed triggers fallback chat request");
    assert.equal(chatRequests[0].skillId, "morning-brief");
    assert.equal(chatRequests[1].skillId, undefined);
    assert.match(id("agent-sections").textContent, /Fallback brief ready\./);

    chatRequests.length = 0;
    chatResponder = async (payload) => {
      if (payload.skillId === "morning-brief") {
        return { success: false, error: "That skill is no longer installed. Refresh Skills before running it." };
      }
      return { success: false, error: "AI setup required." };
    };
    ui.run(`agentTurns = []; agentThreadKey = ""; setAgentSkillStatus("", false); paintThread(); showAgentTab("conversation");`);
    id("agent-sections").querySelector(`.agent-starter-card[data-starter-id="morning-brief"]`).click();
    await tick();
    await tick();
    assert.match(id("agent-status").textContent, /AI setup required\./, "morning-brief fallback error surfaces in visible #agent-status");
    assert.equal(id("agent-status").classList.contains("error"), true);
    assert.equal(id("agent-skill-status").textContent, "", "morning-brief fallback error does not write to hidden #agent-skill-status");

    console.log(`Agent run history renderer checks passed${axePath ? " with axe-core" : ""}.`);
  } finally {
    window.close();
  }
}

if (require.main === module) {
  run().catch(error => { console.error(error); process.exitCode = 1; });
}

module.exports = { run };

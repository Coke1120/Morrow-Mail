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
  window.HTMLElement.prototype.scrollIntoView = function () { scrolls.push(this.id); };
  window.morrow = {
    async invoke(channel, payload) {
      calls.push([channel, payload]);
      if (channel === "emailBrain:runSkill") {
        return { success: true, data: { accepted: true, name: payload.name || "Custom Brief", summary: "Inline result ready.", sections: [{ title: "Highlights", items: ["Test item"] }] } };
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

    // Slice 2: unified Review & Activity (.agent-action-card) + MCP Bot drafts + clamped preview + Dismiss
    ui.run('showAgentTab("tools")');
    assert.ok(rows()[0].classList.contains("agent-action-card"), "proposal row uses unified .agent-action-card");
    assert.ok(rows()[0].querySelector(".agent-target-badge"), "proposal card shows destination folder badge");
    const longDraftBody = "Line 1: Thanks for reaching out.\nLine 2: Reviewing Q4 contract terms.\nLine 3: Clause 4 looks good to proceed.\nLine 4: Please send the signed PDF by Friday afternoon.";
    ui.run(`applyAgentMcpStripData(${JSON.stringify({
      enabled: true,
      listen: { listening: true },
      grants: [{ id: "g-openbot", label: "OpenBot", live: true }],
      drafts: [{
        proposalId: "raw-prop-secret-id",
        grantId: "g-openbot",
        subject: "Re: Q4 Contract <img src=x>",
        to: ["alex@example.com"],
        bodyText: longDraftBody,
        status: "pending",
      }],
    })})`);
    const botCard = id("agent-bot-drafts").querySelector("[data-testid='agent-bot-draft-card']");
    assert.ok(botCard && botCard.classList.contains("agent-action-card"), "bot draft uses .agent-action-card");
    assert.ok(botCard.textContent.includes("MCP Bot · OpenBot"), "bot card shows bot source eyebrow");
    assert.ok(!botCard.textContent.includes("raw-prop-secret-id"), "bot card does not print raw proposalId");
    assert.equal(botCard.querySelector("img"), null, "bot card renders plain text only");
    const previewToggle = botCard.querySelector(".agent-preview-toggle");
    assert.ok(previewToggle && previewToggle.getAttribute("aria-expanded") === "false");
    previewToggle.click();
    assert.equal(previewToggle.getAttribute("aria-expanded"), "true");
    botCard.querySelector("[data-card-action='dismiss']").click();
    await tick();
    assert.equal(calls.at(-1)[0], "bot:dismissDraftProposal");
    assert.equal(calls.at(-1)[1].proposalId, "raw-prop-secret-id");

    // Slice 2: #agent-contact mounted inside Brief This Person card & never leaks into ordinary chat
    const briefSkill = { id: "brief-this-person", name: "Brief This Person", description: "Summarize a contact.", person: true, schedule: "disabled" };
    ui.run(`paintSkillList($("studio-home"), [${JSON.stringify(customSkill)}, ${JSON.stringify(briefSkill)}], "No home skills.", "run")`);
    const briefRow = id("studio-home").querySelector('.studio-row[data-skill-id="brief-this-person"]');
    assert.ok(briefRow && briefRow.contains(id("agent-contact")), "#agent-contact mounted inside Brief This Person card");
    assert.equal(id("agent-contact-slot").hidden, false);
    id("agent-contact").value = "alice@example.com";
    const ordinaryReq = JSON.parse(ui.run('JSON.stringify(agentChatRequest("What invoices are due?"))'));
    assert.equal(ordinaryReq.contactEmail, undefined, "ordinary chat must not read hidden/skill #agent-contact");
    const personReq = JSON.parse(ui.run('JSON.stringify(agentChatRequest("Brief This Person", "brief-this-person"))'));
    assert.equal(personReq.contactEmail, "alice@example.com", "Brief This Person reads #agent-contact");

    // Slice 2: Conversation empty state (Scope Pill + 4 one-click starter cards)
    ui.run('agentTurns = []; agentThreadKey = ""; state.email = null; paintThread(); showAgentTab("conversation");');
    assert.match(id("agent-scope-pill").textContent, /Scope:.*mailbox/);
    const starters = [...id("agent-sections").querySelectorAll(".agent-starter-card")];
    assert.equal(starters.length, 4, "Conversation empty state renders 4 starter cards");
    assert.deepEqual(starters.map(el => el.dataset.starterId), ["morning-brief", "needs-reply", "summarize-fyi", "organize-dry-run"]);
    ui.run('state.email = { id: "m-1", subject: "Board deck review", from: "ceo@example.com" }; syncAgentScopePill();');
    assert.match(id("agent-scope-pill").textContent, /Scope: Selected mail · Board deck review/);

    console.log(`Agent run history renderer checks passed${axePath ? " with axe-core" : ""}.`);
  } finally {
    window.close();
  }
}

if (require.main === module) {
  run().catch(error => { console.error(error); process.exitCode = 1; });
}

module.exports = { run };

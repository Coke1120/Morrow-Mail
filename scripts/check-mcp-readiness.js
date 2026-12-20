"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");

const root = path.resolve(__dirname, "..");
const axePath = require.resolve(process.env.MORROW_AXE_MODULE || "axe-core/axe.min.js");

async function checkReadiness() {
  generateFeatureCatalog();
  const browser = await chromium.launch({ executablePath: process.env.MORROW_CHROMIUM || undefined });
  const server = http.createServer((req, res) => {
    const file = path.resolve(root, "." + new URL(req.url, "http://127.0.0.1").pathname);
    if (!file.startsWith(root + path.sep)) return res.writeHead(403).end();
    try {
      const axe = req.url === "/axe.js";
      let source = fs.readFileSync(axe ? axePath : file);
      if (file.endsWith("/renderer/app.js")) source = source.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      res.setHeader("Content-Type", axe || file.endsWith(".js") ? "text/javascript"
        : file.endsWith(".css") ? "text/css" : "text/html");
      res.end(source);
    } catch { res.writeHead(404).end(); }
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  try {
    const page = await browser.newPage({ viewport: { width: 640, height: 800 }, reducedMotion: "reduce" });
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.route("**/*", route => route.request().url().startsWith(origin + "/") ? route.continue() : route.abort());
    await page.addInitScript(() => {
      const grant = (clientId, caps, more) => ({
        clientId, label: "Triage", platform: "mcp_agent", live: true, accountIds: ["alpha"],
        expiry: { kind: "never" }, capabilities: ["accounts.read", ...caps], ...more,
      });
      window.calls = [];
      window.access = {
        enabled: false, available: true, listen: { listening: false },
        installationId: "11111111-1111-4111-8111-111111111111",
        mcp: { mode: "native", launcherAvailable: true, launcherPath: "/Applications/Morrow.app/morrow-mcp-native" },
        accounts: [{ accountId: "alpha", email: "synthetic@example.test" }],
        grants: [
          grant("read", []),
          grant("draft", ["draft.proposals.create"]),
          grant("write", ["mail.archive", "mail.send"], { accountIds: ["alpha", "gone"] }),
          grant("expired", [], { live: false, expired: true, expiry: { kind: "finite", expiresAt: "2000-01-01T00:00:00Z" } }),
          grant("revoked", [], { live: false, expired: true, revokedAt: "2026-01-01T00:00:00Z" }),
        ],
        drafts: [], sends: [], mailActions: [], audit: [{ clientId: "read", operation: "accounts.list", code: "OK" }],
      };
      window.morrow = { on() { return () => {}; }, async invoke(channel, payload) {
        if (!channel.startsWith("bot:") && channel !== "mail:send") return { success: true, data: [] };
        calls.push({ channel, payload });
        if (channel !== "bot:getAccess" || (payload && payload.mode !== "readiness")) throw Error("Unexpected IPC: " + channel);
        if (!payload) return { success: true, data: access };
        if (window.deferReadiness) await new Promise(resolve => { window.resolveReadiness = resolve; });
        const { audit, drafts, sends, mailActions, ...snapshot } = access;
        return { success: true, data: { ...snapshot, checkedAt: new Date().toISOString(), readOnly: true } };
      } };
    });
    await page.goto(origin + "/renderer/index.html");
    await page.evaluate(async () => {
      wire();
      setSettingsFold("bot", true, false);
      openDialog("settings");
      await loadSettingsFold("bot");
    });
    const initialCalls = await page.evaluate(() => calls);
    assert.ok(initialCalls.length && initialCalls.every(({ channel, payload }) => channel === "bot:getAccess" && !payload));
    await page.locator("#bot-tab-agent").click();
    const picker = page.locator("#bot-setup-client");
    const details = page.locator("#bot-mcp-readiness-list");
    const detail = async (pattern) => assert.match(await details.textContent(), pattern);
    const token = page.locator("#bot-mcp-token-file");
    const copy = page.locator("#bot-mcp-copy");
    await detail(/Active.*Read-only.*Off\./s);
    await detail(/synthetic@example\.test.*Native stdio adapter.*Waiting for an absolute/s);
    assert.equal(await picker.locator("option").count(), 5);
    assert.match(await picker.locator('option[value="read"]').textContent(), /· read$/);
    await token.fill("/private/synthetic-token-file");
    assert.equal(await copy.isEnabled(), true);

    await picker.selectOption("draft");
    await detail(/inert draft proposals/);
    await picker.selectOption("write");
    await detail(/Disconnected mailbox \(gone\).*Write-enabled.*send mail immediately as you/s);
    for (const [id, status] of [["expired", "Expired"], ["revoked", "Revoked"]]) {
      await picker.selectOption(id);
      await detail(new RegExp(status + ".*permissions are inactive", "s"));
      assert.match(await picker.locator(`option[value="${id}"]`).textContent(), new RegExp(`\\(${id}\\)$`));
      assert.equal(await copy.isDisabled(), true);
      assert.equal(await page.locator("#bot-mcp-config").textContent(), "");
    }
    await page.locator("#bot-mcp-open-local").click();
    assert.equal(await page.locator("#bot-enabled").evaluate(node => node === document.activeElement), true);
    await page.locator("#bot-tab-agent").click();
    assert.deepEqual(await page.evaluate(() => calls), initialCalls, "Tab, selection and form edits must be in memory");

    await page.evaluate(() => {
      access.enabled = true;
      access.listen = { listening: false, error: "port_in_use" };
      access.mcp = { ...access.mcp, mode: "node", launcherPath: "/checkout/scripts/morrow-mcp.js", sourceCheckout: true };
    });
    await picker.selectOption("write");
    const check = page.locator("#bot-mcp-check-readiness");
    await check.click();
    await page.waitForFunction(() => !document.getElementById("bot-mcp-check-readiness").disabled);
    await detail(/On\..*Port conflict.*Source stdio adapter.*Not checked/s);
    assert.deepEqual(await page.evaluate(() => calls.at(-1)), {
      channel: "bot:getAccess", payload: { mode: "readiness", clientId: "write" },
    });
    assert.equal(await page.evaluate(() => state.botAccess.audit.length), 1);
    await token.fill("mmb_v1_DO_NOT_PASTE");
    await detail(/Enter an absolute private secret-file path/);
    assert.equal(await copy.isDisabled(), true);
    assert.doesNotMatch(await details.textContent(), /mmb_v1_/);

    await page.evaluate(() => { window.deferReadiness = true; });
    await check.click();
    await page.waitForFunction(() => window.resolveReadiness);
    await page.evaluate(() => {
      paintBotAccess({ ...state.botAccess, enabled: false, grants: access.grants.map(grant => (
        grant.clientId === "write" ? { ...grant, live: false, revokedAt: "2026-01-01T00:00:00Z" } : grant
      )) });
      window.resolveReadiness();
    });
    await page.waitForFunction(() => !document.getElementById("bot-mcp-check-readiness").disabled);
    await detail(/Revoked.*Off\./s);
    assert.equal(await copy.isDisabled(), true);
    assert.equal(await page.evaluate(() => {
      const settings = document.getElementById("settings");
      return settings.scrollWidth <= settings.clientWidth + 2;
    }), true, "Narrow settings must fit the viewport");
    const cols640 = await page.evaluate(() => getComputedStyle(document.querySelector(".bot-readiness-list > div")).gridTemplateColumns.split(" ").filter(Boolean).length);
    assert.equal(cols640, 1, "Readiness rows collapse to 1 column at 640px");
    await page.setViewportSize({ width: 960, height: 800 });
    const cols960 = await page.evaluate(() => getComputedStyle(document.querySelector(".bot-readiness-list > div")).gridTemplateColumns.split(" ").filter(Boolean).length);
    assert.equal(cols960, 2, "Readiness rows use 2-column framing at 960px");
    await page.setViewportSize({ width: 640, height: 800 });
    await page.addScriptTag({ url: origin + "/axe.js" });
    const violations = await page.evaluate(async () => (await axe.run(document.getElementById("settings"), {
      runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] },
    })).violations.map(({ id, nodes }) => ({ id, nodes: nodes.map(node => node.target) })));
    assert.deepEqual(violations, []);
    assert.deepEqual(errors, []);
    assert.equal(await page.evaluate(() => calls.length), initialCalls.length + 2);
    console.log("mcp-readiness-ok (selection, tiers, disconnected mailboxes, expiry/revocation, off/conflict, adapter and path checks, stale reply, 640px and axe)");
  } finally {
    await browser.close();
    await new Promise(resolve => server.close(resolve));
  }
}

checkReadiness().catch(error => { console.error(error); process.exitCode = 1; });

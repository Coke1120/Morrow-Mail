"use strict";
// Render the actual Settings/Features/CLI in Chromium with synthetic IPC only.
const { chromium } = require(process.env.MORROW_PLAYWRIGHT_MODULE || "playwright");
const assert = require("node:assert/strict");
const fs = require("node:fs"), http = require("node:http"), os = require("node:os"), path = require("node:path");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
const root = path.join(__dirname, "..");
const output = process.env.MORROW_UI_OUTPUT || path.join(os.tmpdir(), "morrow-mcp-browser");

const MODES = [
  {
    name: "node",
    native: false,
    screenshotPrefix: "mcp",
    mcp: { launcherAvailable: true, launcherPath: "/Applications/Morrow Mail.app/Contents/Resources/morrow-mcp.cjs", sourceCheckout: false, platform: "darwin", remoteMcp: false },
  },
  {
    name: "native",
    native: true,
    screenshotPrefix: "mcp-native",
    mcp: { transport: "stdio", mode: "native", requiresNode: false, command: "/Applications/Morrow Mail.app/Contents/MacOS/morrow-mcp-native", launcherAvailable: true, launcherPath: "/Applications/Morrow Mail.app/Contents/MacOS/morrow-mcp-native", sourceCheckout: false, platform: "darwin", remoteMcp: false },
  },
];

(async () => {
  generateFeatureCatalog();
  const server = http.createServer((req, res) => {
    try {
      const target = path.resolve(root, "." + req.url.split("?")[0]);
      if (!target.startsWith(root + path.sep)) { res.writeHead(403).end(); return; }
      const isAxe = req.url === "/axe.js";
      let data = fs.readFileSync(isAxe ? require.resolve(process.env.MORROW_AXE_MODULE || "axe-core/axe.min.js") : target);
      if (target.endsWith("/renderer/app.js")) data = data.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      res.setHeader("Content-Type", target.endsWith(".js") ? "text/javascript" : target.endsWith(".css") ? "text/css" : "text/html");
      res.end(data);
    } catch { res.writeHead(404).end(); }
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const browser = await chromium.launch({ executablePath: process.env.MORROW_CHROMIUM || "/usr/bin/chromium", headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  fs.mkdirSync(output, { recursive: true });
  try {
    for (const mode of MODES) {
      for (const [theme, width, reducedMotion] of [["light", 1280, "no-preference"], ["dark", 640, "reduce"]]) {
        const context = await browser.newContext({ reducedMotion, viewport: { width, height: 800 }, permissions: ["clipboard-read", "clipboard-write"] });
        const page = await context.newPage(), errors = [], external = [];
        page.on("pageerror", error => errors.push(error.message));
        await page.route("**/*", route => {
          if (route.request().url().startsWith(origin + "/")) return route.continue();
          external.push(route.request().url()); return route.abort();
        });
        await page.addInitScript(mcp => {
          window.requests = [];
          window.fixtureAccess = () => ({ enabled: true, installationId: "11111111-1111-4111-8111-111111111111", listen: { listening: true }, mcp,
            accounts: [{ accountId: "alpha", email: "synthetic@example.test" }],
            grants: [{ clientId: "synthetic-mcp", label: "Synthetic MCP", platform: "mcp_agent", live: true, revision: 1,
              accountIds: ["alpha"], capabilities: ["accounts.read", "mail.headers.read", "health.read"], proactive: null }],
            drafts: [],
            sends: [{ auditId: "aud-1", state: "sent", accountId: "alpha", subject: "Quarterly update", recipientSummary: { to: ["alex@example.test"] }, claimedAt: "2026-12-21T10:00:00Z", finishedAt: "2026-12-21T10:01:00Z" }],
            mailActions: [{ operation: "mail.archive", state: "confirmed", accountId: "alpha", messageId: "msg-9", requestId: "req-9", finishedAt: "2026-12-21T10:02:00Z" }],
            audit: [] });
          window.morrow = { on() { return () => {}; }, async invoke(channel) {
            requests.push(channel);
            if (channel === "bot:getAccess") return { success: true, data: fixtureAccess() };
            if (channel === "bot:setupText") return { success: true, data: { prompt: "Synthetic compatibility prompt; no secret", skillMarkdown: "Synthetic skill" } };
            if (channel.startsWith("bot:") || channel === "mail:send") throw Error("Unexpected mutation: " + channel);
            return { success: true, data: [] };
          } };
        }, mode.mcp);
        await page.goto(origin + "/renderer/index.html");
        await page.evaluate(async theme => { document.documentElement.dataset.theme = theme; wire(); setSettingsFold("bot", true, false); await loadBotAccess(); openDialog("settings"); }, theme);
        assert.equal(await page.locator("#settings-tab-bot").textContent(), "Agent access / MCP");
        await page.locator("#bot-tab-grants").focus(); await page.keyboard.press("ArrowRight"); await page.keyboard.press("ArrowRight");
        await page.waitForFunction(() => document.activeElement.id === "bot-tab-agent" && !document.getElementById("bot-panel-agent").hidden);
        assert.equal(await page.locator("#bot-legacy-setup").evaluate(node => node.open), false);
        assert.equal(await page.locator("#bot-mcp-copy").isDisabled(), true);
        assert.equal(await page.locator("#bot-mcp-node").isHidden(), mode.native);
        assert.equal(await page.locator('label[for="bot-mcp-node"]').isHidden(), mode.native);
        assert.equal(await page.locator("#bot-mcp-node-help").isHidden(), mode.native);
        const tokenFile = "/Users/Synthetic/Private files/" + "long-folder/".repeat(12) + "agent.token";
        if (mode.native) {
          assert.equal(await page.locator("#bot-mcp-launcher").textContent(),
            `Built-in native MCP adapter included with this app: ${mode.mcp.launcherPath}. No Node.js runtime is required.`);
        } else {
          await page.locator("#bot-mcp-node").fill("/usr/local/bin/node");
        }
        await page.locator("#bot-mcp-token-file").fill(tokenFile);
        if (mode.native) {
          assert.match(await page.locator("#bot-mcp-status").textContent(), /^Configuration ready \(zero-Node native adapter\)\./);
        }
        await page.locator("#bot-mcp-copy").scrollIntoViewIfNeeded();
        assert.equal(await page.locator("#bot-mcp-copy").isEnabled(), true);
        await page.locator("#bot-mcp-copy").click();
        await page.waitForFunction(() => document.getElementById("bot-mcp-status").textContent.includes("configuration copied"));
        const copied = JSON.parse(await page.evaluate(() => navigator.clipboard.readText()));
        if (mode.native) {
          assert.ok(copied.mcpServers["morrow-mail"].command.endsWith("morrow-mcp-native"));
          assert.equal(copied.mcpServers["morrow-mail"].args[0], "--token-file");
          assert.equal(copied.mcpServers["morrow-mail"].args[1], tokenFile);
          assert.equal(copied.mcpServers["morrow-mail"].args[2], "--installation");
          assert.equal(copied.mcpServers["morrow-mail"].args[3], "11111111-1111-4111-8111-111111111111");
        } else {
          assert.equal(copied.mcpServers["morrow-mail"].command, "/usr/local/bin/node");
          assert.ok(copied.mcpServers["morrow-mail"].args[0].includes("Contents/Resources/morrow-mcp.cjs"));
        }
        assert.equal(await page.evaluate(() => document.getElementById("settings").scrollWidth <= document.getElementById("settings").clientWidth + 2), true, "narrow configuration wraps without dialog overflow");
        await page.addScriptTag({ url: origin + "/axe.js" });
        const violations = await page.evaluate(async () => (await axe.run(document.getElementById("settings"),
          { runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] } })).violations.map(row => ({ id: row.id, nodes: row.nodes.map(n => n.target) })));
        assert.deepEqual(violations, []);
        await page.screenshot({ path: path.join(output, `${mode.screenshotPrefix}-${theme}-${width}.png`) });
        await page.locator("#bot-mcp-token-file").fill("mmb_v1_DO_NOT_PASTE_A_SECRET");
        assert.equal(await page.locator("#bot-mcp-copy").isDisabled(), true);
        assert.equal(await page.locator("#bot-mcp-config").textContent(), "");
        if (!mode.native) {
          await page.evaluate(() => {
            const next = fixtureAccess();
            next.mcp = { transport: "stdio", mode: "node", requiresNode: true, command: "node", launcherAvailable: true,
              launcherPath: "/Users/Synthetic/Morrow-Mail/scripts/morrow-mcp.js", sourceCheckout: true, platform: "darwin", remoteMcp: false };
            paintBotAccess(next);
          });
          assert.equal(await page.locator("#bot-mcp-node").isHidden(), false);
          assert.match(await page.locator("#bot-mcp-launcher").textContent(), /Source-checkout adapter \(npm ci required\)/);
        }
        await page.locator("#bot-legacy-setup > summary").click();
        await page.locator("#bot-copy-setup").click();
        await page.waitForFunction(() => requests.includes("bot:setupText"));
        await page.locator("#bot-tab-tailscale").click();
        assert.equal(await page.locator("#bot-tailscale-compat").evaluate(node => node.open), false, "Tailscale compatibility stays collapsed by default");
        await page.locator("#bot-tailscale-compat > summary").click();
        await page.locator("#bot-serve-host").waitFor({ state: "visible" });
        await page.locator("#bot-tab-activity").click(); await page.locator("#bot-audit").waitFor({ state: "visible" });
        assert.equal(await page.locator("#bot-sends .bot-receipt-card").count(), 1, "Send receipt renders as structured card");
        assert.equal(await page.locator("#bot-mail-actions .bot-receipt-card").count(), 1, "Mail change receipt renders as structured card");
        assert.match(await page.locator("#bot-sends .bot-receipt-card").textContent(), /Quarterly update.*alex@example\.test.*synthetic@example\.test/s);
        assert.match(await page.locator("#bot-mail-actions .bot-receipt-card").textContent(), /Archive mail.*mail\.archive.*confirmed/s);
        await page.keyboard.press("Escape");
        await page.evaluate(() => { showFeatures(); showFeaturesTab("cli"); });
        await page.locator("#cli-mcp").waitFor({ state: "visible" });
        assert.match(await page.locator("#cli-mcp").textContent(), /morrow-mcp-native/);
        assert.match(await page.locator("#cli-mcp").textContent(), /no remote MCP endpoint/);
        await page.evaluate(() => showFeaturesTab("catalog"));
        const feature = page.locator('.feature-card').filter({ hasText: "Agent access / MCP" });
        assert.ok(await feature.count() >= 1);
        assert.match(await feature.first().textContent(), /morrow-mcp-native/);
        assert.match(await feature.first().textContent(), /Node.js 20\+/);
        assert.deepEqual(errors, []); assert.deepEqual(external, []);
        assert.ok((await page.evaluate(() => requests)).every(channel => !["mail:send", "bot:mintGrant", "bot:setEnabled", "bot:configureProactive"].includes(channel)));
        await context.close();
      }
    }
    console.log("mcp-browser-ok (node+native dual-mode, light/dark, narrow, reduced motion, keyboard, clipboard, compatibility, Features/CLI, axe; synthetic IPC only)");
  } finally { await browser.close(); await new Promise(resolve => server.close(resolve)); }
})().catch(error => { console.error(error); process.exitCode = 1; });

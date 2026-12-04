"use strict";
const path = require("node:path");
const fs = require("node:fs");
const root = path.join(__dirname, "..");
function bundle(outfile = path.join(root, "resources", "morrow-mcp.cjs"), { nativeDevelopment = false } = {}) {
  fs.mkdirSync(path.dirname(outfile), { recursive: true });
  const licenses = nativeDevelopment ? ["ajv", "fast-deep-equal", "fast-uri"].map(name => {
    const license = fs.readFileSync(path.join(root, "node_modules", name, "LICENSE"), "utf8");
    return `/* ${name}\n${license.trim()}\n*/`;
  }).join("\n") : "";
  require("esbuild").buildSync({ entryPoints: [path.join(root, "scripts", "morrow-mcp.js")], outfile,
    define: { MORROW_BUNDLED_MCP_HELPER: String(nativeDevelopment) }, footer: { js: licenses },
    bundle: true, platform: "node", target: "node20", format: "cjs", legalComments: "eof" });
  return outfile;
}
if (require.main === module) { bundle(); console.log("Bundled local MCP adapter (separate Node.js 20+ runtime required)."); }
module.exports = { bundle };

"use strict";

const fs = require("node:fs");
const path = require("node:path");
const zlib = require("node:zlib");

function decodeBytes(value) {
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) value[i] = decodeBytes(value[i]);
    return value;
  }
  if (value && typeof value === "object") {
    if (typeof value.__b64 === "string" && Object.keys(value).length === 1) {
      return Array.from(Buffer.from(value.__b64, "base64"));
    }
    for (const key of Object.keys(value)) value[key] = decodeBytes(value[key]);
  }
  return value;
}

function loadParityFixture(name) {
  const gzPath = path.join(__dirname, name.endsWith(".gz") ? name : `${name}.gz`);
  const jsonPath = path.join(__dirname, name.replace(/\.gz$/, ""));
  const raw = fs.existsSync(gzPath)
    ? zlib.gunzipSync(fs.readFileSync(gzPath))
    : fs.readFileSync(jsonPath);
  return decodeBytes(JSON.parse(raw.toString("utf8")));
}

module.exports = { loadParityFixture };

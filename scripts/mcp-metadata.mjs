// SPDX-License-Identifier: GPL-3.0-or-later
// Records what the extension's MCP configuration bridge (extension/mcp-host.js)
// describes beside the settings themselves, so the relay's port
// (src/host/mcp.rs) describes the same:
//
//   node scripts/mcp-metadata.mjs ../hachidori
//
// writes src/host/mcp.json: the extension version, the settings' metadata from
// reader-options.js and the theme index. The language packs come from
// src/host/registry.json (scripts/registry.mjs).

import { readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const source = resolve(process.argv[2] ?? "../hachidori");
const load = (path) => import(pathToFileURL(join(source, path)));
await load("extension/vendor/languages/registry.js");
await load("extension/reader-options.js");
const options = globalThis.HDReaderOptions;
const read = (path) => JSON.parse(readFileSync(join(source, path), "utf8"));

const metadata = {
  version: read("extension/manifest.json").version,
  defaults: options.DEFAULT_OPTIONS,
  globalOptionKeys: options.GLOBAL_OPTION_KEYS,
  choices: Object.fromEntries(Object.entries(options.ENUMERATED_OPTIONS).map(([key, values]) => [key, [...values]])),
  numberRanges: options.NUMBER_RANGES,
  optionRequirements: options.OPTION_REQUIREMENTS,
  experimentalFeatures: options.EXPERIMENTAL_FEATURES,
  themes: read("extension/vendor/themes/index.json"),
};

const out = new URL("../src/host/mcp.json", import.meta.url);
writeFileSync(out, `${JSON.stringify(metadata, null, 1)}\n`);
console.log(`${metadata.themes.themes.length} themes`);

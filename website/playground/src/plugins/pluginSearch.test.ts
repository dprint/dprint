/// <reference lib="deno.ns" />

import { deepStrictEqual, strictEqual, throws } from "node:assert/strict";
import { buildPlaygroundPlugins, createCustomPlugin, filterPlugins, getPluginDisplayNameFromPluginUrl, groupPlugins } from "./pluginSearch.ts";

const sampleInfo = {
  schemaVersion: 4,
  latest: [
    {
      name: "dprint-plugin-prettier",
      url: "https://plugins.dprint.dev/prettier-0.67.0.json",
      version: "0.67.0",
    },
    {
      name: "dprint-plugin-biome",
      description: "Biome (JS/TS/JSON/CSS/GraphQL) wrapper plugin.",
      configKey: "biome",
      keywords: ["javascript", "typescript", "css"],
      fileExtensions: ["js", "ts", "css"],
      version: "0.11.0",
      url: "https://plugins.dprint.dev/biome-0.11.0.wasm",
      npm: { name: "@dprint/biome", version: "0.11.0" },
    },
    {
      name: "dprint_plugin_malva",
      displayName: "g-plane/malva",
      description: "CSS/SCSS/Sass/Less formatter.",
      configKey: "malva",
      keywords: ["css", "scss", "sass", "less"],
      fileExtensions: ["css", "scss", "sass", "less"],
      version: "0.16.2",
      url: "https://plugins.dprint.dev/g-plane/malva-v0.16.2.wasm",
    },
    {
      name: "dprint-plugin-typescript",
      description: "TypeScript/JavaScript code formatter.",
      configKey: "typescript",
      keywords: ["javascript", "typescript"],
      fileExtensions: ["ts", "tsx", "js", "jsx"],
      version: "0.97.1",
      url: "https://plugins.dprint.dev/typescript-0.97.1.wasm",
      npm: { name: "@dprint/typescript", version: "0.97.1" },
    },
    {
      name: "dprint-plugin-new-wasm",
      displayName: "someone/new-wasm",
      description: "Formats Foo files.",
      configKey: "foo",
      keywords: ["foo"],
      fileExtensions: ["foo"],
      fileNames: ["Foofile"],
      version: "1.2.3",
      url: "https://plugins.dprint.dev/someone/new_wasm-v1.2.3.wasm",
    },
  ],
};

Deno.test("builds grouped Wasm plugins and skips process plugins", () => {
  const plugins = buildPlaygroundPlugins(sampleInfo);

  deepStrictEqual(
    plugins.map(p => ({ name: p.name, groupId: p.groupId, specifier: p.specifier, version: p.version })),
    [
      {
        name: "TypeScript / JavaScript",
        groupId: "official-plugins",
        specifier: "npm:@dprint/typescript@0.97.1",
        version: "0.97.1",
      },
      {
        name: "Malva",
        groupId: "community-plugins",
        specifier: "https://plugins.dprint.dev/g-plane/malva-v0.16.2.wasm",
        version: "0.16.2",
      },
      {
        name: "Biome",
        groupId: "wrapper-plugins",
        specifier: "npm:@dprint/biome@0.11.0",
        version: "0.11.0",
      },
      {
        name: "someone/new-wasm",
        groupId: "other-plugins",
        specifier: "https://plugins.dprint.dev/someone/new_wasm-v1.2.3.wasm",
        version: "1.2.3",
      },
    ],
  );
  strictEqual(plugins[3].ext, ".foo · Foofile");
});

Deno.test("filters plugins by name, extension, keyword, description, specifier, and multiple terms", () => {
  const plugins = buildPlaygroundPlugins(sampleInfo);

  strictEqual(filterPlugins(plugins, "").length, 4);
  strictEqual(filterPlugins(plugins, "   ").length, 4);

  // matches dotted and undotted extensions from info.json
  deepStrictEqual(filterPlugins(plugins, ".jsx").map(p => p.name), ["TypeScript / JavaScript"]);
  deepStrictEqual(filterPlugins(plugins, "jsx").map(p => p.name), ["TypeScript / JavaScript"]);

  // matches keywords and descriptions
  deepStrictEqual(filterPlugins(plugins, "scss").map(p => p.name), ["Malva"]);
  deepStrictEqual(filterPlugins(plugins, "foofile").map(p => p.name), ["someone/new-wasm"]);

  // matches npm specifier and url owner
  deepStrictEqual(filterPlugins(plugins, "@dprint/biome").map(p => p.name), ["Biome"]);
  deepStrictEqual(filterPlugins(plugins, "g-plane").map(p => p.name), ["Malva"]);

  // matches across multiple whitespace-separated terms
  deepStrictEqual(filterPlugins(plugins, "css wrapper").map(p => p.name), ["Biome"]);
  deepStrictEqual(filterPlugins(plugins, "nonexistent"), []);
});

Deno.test("groups plugins while preserving flat indices", () => {
  const plugins = [...buildPlaygroundPlugins(sampleInfo), createCustomPlugin("https://example.com/custom.wasm")];
  const groups = groupPlugins(plugins);

  deepStrictEqual(
    groups.map(g => ({ id: g.id, heading: g.heading, indices: g.items.map(i => i.index) })),
    [
      { id: "official-plugins", heading: "Official Plugins", indices: [0] },
      { id: "community-plugins", heading: "Community Plugins", indices: [1] },
      { id: "wrapper-plugins", heading: "Wrapper Plugins", indices: [2] },
      { id: "other-plugins", heading: "Other Plugins", indices: [3] },
      { id: "custom", heading: "Custom", indices: [4] },
    ],
  );
});

Deno.test("creates custom plugin metadata for arbitrary and plugins.dprint.dev urls", () => {
  const arbitrary = createCustomPlugin("https://example.com/my-plugin.wasm");
  strictEqual(arbitrary.name, "https://example.com/my-plugin.wasm");
  strictEqual(arbitrary.specifier, "https://example.com/my-plugin.wasm");
  strictEqual(arbitrary.ext, "Custom Wasm plugin");

  const pinned = createCustomPlugin("https://plugins.dprint.dev/typescript-0.90.0.wasm");
  strictEqual(pinned.name, "typescript");
  strictEqual(pinned.ext, "https://plugins.dprint.dev/typescript-0.90.0.wasm");
});

Deno.test("rejects unsupported schema versions", () => {
  throws(
    () => buildPlaygroundPlugins({ schemaVersion: 3, latest: [] }),
    /Expected schema version 4, but found 3\./,
  );
});

Deno.test("groups jolt as a community plugin and parses its url", () => {
  const url = "https://plugins.dprint.dev/sargunv/jolt-0.20261215.0.wasm";
  const plugins = buildPlaygroundPlugins({
    schemaVersion: 4,
    latest: [{
      name: "jolt_fmt_dprint",
      displayName: "sargunv/jolt",
      description: "Java code formatter (Jolt).",
      configKey: "jolt",
      keywords: ["java", "jolt"],
      fileExtensions: ["java"],
      version: "0.20261215.0",
      url,
    }],
  });

  deepStrictEqual(
    plugins.map(p => ({ name: p.name, ext: p.ext, groupId: p.groupId, specifier: p.specifier, version: p.version })),
    [{
      name: "Jolt",
      ext: "Java",
      groupId: "community-plugins",
      specifier: url,
      version: "0.20261215.0",
    }],
  );
  strictEqual(getPluginDisplayNameFromPluginUrl(url), "jolt");
  deepStrictEqual(filterPlugins(plugins, ".java").map(p => p.name), ["Jolt"]);
});

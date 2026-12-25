import pluginGroups from "../../../src/_data/pluginGroups.json" with { type: "json" };

export interface PlaygroundPlugin {
  /** The url of the Wasm plugin, which is what it is loaded from. */
  url: string;
  /** The plugin's npm specifier when it has one, otherwise its url. */
  specifier: string;
  /** The plugin's version from info.json, if known. */
  version: string | undefined;
  /** The display name shown in the plugin picker (ex. "TypeScript / JavaScript"). */
  name: string;
  /** Summary of supported languages or file extensions (ex. ".ts · .tsx · .js"). */
  ext: string;
  /** Section id matching pluginGroups.json, or "other-plugins" / "custom". */
  groupId: string;
  /** Section heading shown when not searching (ex. "Official Plugins"). */
  groupHeading: string;
  /** Swatch style kind ("" for official, "community" / "wrapper" / "other"). */
  groupKind: string;
  /** Lowercased text matched against by the plugin search. */
  searchText: string;
}

export interface PlaygroundPluginGroup {
  id: string;
  heading: string;
  items: { plugin: PlaygroundPlugin; index: number }[];
}

export const RE_PLUGIN_URL = /https:\/\/plugins\.dprint\.dev\/(?:[a-z_-]+\/)?([a-z_-]+)-v?[0-9]+\.[0-9]+\.[0-9]+\.wasm$/;

interface PluginGroupEntry {
  slug: string;
  info: string;
  name: string;
  ext: string;
}

interface PluginGroupData {
  id: string;
  heading: string;
  kind: string;
  plugins: PluginGroupEntry[];
}

interface InfoJsonPlugin {
  url: string;
  name: string | undefined;
  displayName: string | undefined;
  description: string | undefined;
  version: string | undefined;
  configKey: string | undefined;
  npm: { name: string; version: string } | undefined;
  keywords: string[];
  fileExtensions: string[];
  fileNames: string[];
}

/**
 * Builds the playground's plugin list from plugins.dprint.dev's info.json,
 * grouped like the website's plugins page and keeping every Wasm plugin.
 */
export function buildPlaygroundPlugins(
  json: unknown,
  groups: readonly PluginGroupData[] = pluginGroups,
): PlaygroundPlugin[] {
  const info = json as { schemaVersion?: unknown; latest?: unknown };
  const expectedSchemaVersion = 4;

  if (info?.schemaVersion !== expectedSchemaVersion) {
    throw new Error(`Expected schema version ${expectedSchemaVersion}, but found ${info?.schemaVersion}.`);
  }
  if (!Array.isArray(info.latest)) {
    throw new Error("Expected latest plugins array in info.json.");
  }

  // every Wasm plugin, since process plugins can't run in the browser
  const wasmPlugins = info.latest
    .map(parseInfoPlugin)
    .filter((plugin): plugin is InfoJsonPlugin => plugin != null && plugin.url.endsWith(".wasm"));

  const wasmByName = new Map<string, InfoJsonPlugin>();
  for (const plugin of wasmPlugins) {
    if (plugin.name != null && !wasmByName.has(plugin.name)) {
      wasmByName.set(plugin.name, plugin);
    }
  }

  const result: PlaygroundPlugin[] = [];
  const matchedUrls = new Set<string>();

  for (const group of groups) {
    for (const entry of group.plugins) {
      const infoPlugin = wasmByName.get(entry.info);
      if (infoPlugin == null || matchedUrls.has(infoPlugin.url)) {
        continue;
      }
      matchedUrls.add(infoPlugin.url);
      result.push(createCatalogPlugin(infoPlugin, {
        groupId: group.id,
        groupHeading: group.heading,
        groupKind: group.kind,
        entry,
      }));
    }
  }

  for (const infoPlugin of wasmPlugins) {
    if (matchedUrls.has(infoPlugin.url)) {
      continue;
    }
    matchedUrls.add(infoPlugin.url);
    result.push(createCatalogPlugin(infoPlugin, {
      groupId: "other-plugins",
      groupHeading: "Other Plugins",
      groupKind: "other",
    }));
  }

  return result;
}

/** Creates a plugin entry for a custom Wasm plugin url not in info.json. */
export function createCustomPlugin(url: string): PlaygroundPlugin {
  const shortName = getPluginDisplayNameFromPluginUrl(url);
  return {
    url,
    specifier: url,
    version: undefined,
    name: shortName ?? url,
    ext: shortName != null ? url : "Custom Wasm plugin",
    groupId: "custom",
    groupHeading: "Custom",
    groupKind: "other",
    searchText: buildSearchText([shortName, url]),
  };
}

/** Filters plugins by all whitespace-separated search terms, case-insensitively. */
export function filterPlugins(plugins: readonly PlaygroundPlugin[], query: string): PlaygroundPlugin[] {
  const trimmed = query.trim().toLowerCase();
  if (trimmed === "") {
    return [...plugins];
  }
  const terms = trimmed.split(/\s+/);
  return plugins.filter(plugin => terms.every(term => plugin.searchText.includes(term)));
}

/** Groups plugins by section while preserving each item's flat list index. */
export function groupPlugins(plugins: readonly PlaygroundPlugin[]): PlaygroundPluginGroup[] {
  const groups: PlaygroundPluginGroup[] = [];
  const groupsById = new Map<string, PlaygroundPluginGroup>();

  for (let index = 0; index < plugins.length; index++) {
    const plugin = plugins[index];
    let group = groupsById.get(plugin.groupId);
    if (group == null) {
      group = {
        id: plugin.groupId,
        heading: plugin.groupHeading,
        items: [],
      };
      groupsById.set(plugin.groupId, group);
      groups.push(group);
    }
    group.items.push({ plugin, index });
  }

  return groups;
}

// the name to show for a plugin, which unlike its short name isn't
// limited to the plugins that have a short name in shared urls
export function getPluginDisplayNameFromPluginUrl(url: string) {
  return RE_PLUGIN_URL.exec(url)?.[1];
}

function createCatalogPlugin(
  infoPlugin: InfoJsonPlugin,
  meta: {
    groupId: string;
    groupHeading: string;
    groupKind: string;
    entry?: PluginGroupEntry;
  },
): PlaygroundPlugin {
  const specifier = infoPlugin.npm != null
    ? `npm:${infoPlugin.npm.name}@${infoPlugin.npm.version}`
    : infoPlugin.url;
  const fallbackExt = formatFallbackExt(infoPlugin);

  return {
    url: infoPlugin.url,
    specifier,
    version: infoPlugin.version,
    name: meta.entry?.name ?? infoPlugin.displayName ?? infoPlugin.name ?? getPluginDisplayNameFromPluginUrl(infoPlugin.url) ?? infoPlugin.url,
    ext: meta.entry?.ext ?? fallbackExt,
    groupId: meta.groupId,
    groupHeading: meta.groupHeading,
    groupKind: meta.groupKind,
    searchText: buildSearchText([
      meta.entry?.name,
      meta.entry?.ext,
      meta.entry?.slug,
      meta.entry?.info,
      infoPlugin.name,
      infoPlugin.displayName,
      infoPlugin.description,
      infoPlugin.configKey,
      infoPlugin.npm?.name,
      specifier,
      infoPlugin.url,
      ...infoPlugin.keywords,
      // prefix with "." so both "tsx" and ".tsx" match
      ...infoPlugin.fileExtensions.map(ext => `.${ext}`),
      ...infoPlugin.fileNames,
    ]),
  };
}

function parseInfoPlugin(raw: unknown): InfoJsonPlugin | undefined {
  if (typeof raw !== "object" || raw == null) {
    return undefined;
  }
  const obj = raw as Record<string, unknown>;
  const url = getString(obj.url);
  if (url == null) {
    return undefined;
  }
  const npmObj = typeof obj.npm === "object" && obj.npm != null ? obj.npm as Record<string, unknown> : undefined;
  const npmName = getString(npmObj?.name);
  const npmVersion = getString(npmObj?.version);

  return {
    url,
    name: getString(obj.name),
    displayName: getString(obj.displayName),
    description: getString(obj.description),
    version: getString(obj.version),
    configKey: getString(obj.configKey),
    npm: npmName != null && npmVersion != null ? { name: npmName, version: npmVersion } : undefined,
    keywords: getStrings(obj.keywords),
    fileExtensions: getStrings(obj.fileExtensions),
    fileNames: getStrings(obj.fileNames),
  };
}

function formatFallbackExt(plugin: InfoJsonPlugin): string {
  const files = [...plugin.fileExtensions.map(ext => `.${ext}`), ...plugin.fileNames];
  if (files.length > 0) {
    return files.join(" · ");
  }
  return plugin.description ?? "";
}

function buildSearchText(parts: (string | undefined)[]): string {
  return parts.filter((part): part is string => part != null && part !== "").join(" ").toLowerCase();
}

function getString(value: unknown): string | undefined {
  return typeof value === "string" && value !== "" ? value : undefined;
}

function getStrings(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === "string" && item !== "") : [];
}

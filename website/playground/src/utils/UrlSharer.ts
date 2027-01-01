import { compressToEncodedURIComponent, decompressFromEncodedURIComponent } from "lz-string";

export const knownPlugins = new Set([
  "typescript",
  "json",
  "markdown",
  "toml",
  "dockerfile",
  "biome",
  "oxc",
  "bun",
  "tidy",
  "ini",
  "asciidoc",
  "dlang",
  "blood",
  "mago",
  "ruff",
  "rustfmt",
  "apfmt",
  "roslyn",
  "csharpier",
  "fantomas",
  "clang-format",
  "cedar",
  "sql",
  "typstyle",
  "nix",
  "alejandra",
  "kdl",
  "shuck",
  "shfmt",
  "stylua",
  "zig",
  "gleam",
  "rubyfmt",
  "texfmt",
  "terraform",
  "buildifier",
  "wat",
  "jupyter",
  // third party plugins, but user name is removed because there can't be `/` in the url
  "malva",
  "markup_fmt",
  "pretty_yaml",
  "pretty_graphql",
  "jolt",
]);

export class UrlSaver {
  getUrlInfo() {
    const locationHash = document.location.hash || "";

    return {
      text: getText(),
      configText: getConfigText(),
      ext: getExtension(),
      ...getPlugin(),
    };

    function getText() {
      const matches = /code\/([^/]+)/.exec(locationHash);
      if (matches == null || matches.length !== 2) {
        return "";
      }

      try {
        return decompress(matches[1]);
      } catch (err) {
        console.error(err);
        return "";
      }
    }

    function getConfigText(): string | undefined {
      const matches = /config\/([^/]+)/.exec(locationHash);
      if (matches == null || matches.length !== 2) {
        return undefined;
      }

      try {
        return decompress(matches[1]);
      } catch (err) {
        console.error(err);
        return undefined;
      }
    }

    function getPlugin(): { pluginName?: string; pluginUrl?: string } {
      const matches = /plugin\/([^/]+)/.exec(locationHash);
      if (matches == null || matches.length !== 2) {
        return {
          pluginName: getLegacyLanguage(),
          pluginUrl: undefined,
        };
      }

      if (knownPlugins.has(matches[1])) {
        return {
          pluginName: matches[1] as string,
          pluginUrl: undefined,
        };
      }

      try {
        return {
          pluginName: undefined,
          pluginUrl: decompress(matches[1]),
        };
      } catch (err) {
        console.error(err);
        return {};
      }
    }

    function getExtension(): string | undefined {
      const matches = /ext\/([^/]+)/.exec(locationHash);
      if (matches == null || matches.length !== 2) {
        return undefined;
      }

      try {
        return matches[1];
      } catch (err) {
        console.error(err);
        return undefined;
      }
    }

    function getLegacyLanguage(): string {
      const matches = /language\/([^/]+)/.exec(locationHash);
      if (matches == null || matches.length !== 2) {
        return "typescript";
      }

      try {
        if (knownPlugins.has(matches[1])) {
          return matches[1] as string;
        } else {
          return "typescript";
        }
      } catch (err) {
        console.error(err);
        return "typescript";
      }
    }
  }

  updateUrl({ text, configText, plugin, ext }: {
    text: string;
    configText?: string;
    plugin?: string;
    ext?: string;
  }) {
    let url = `#code/${compressToEncodedURIComponent(text)}`;
    if (configText != null) {
      url += `/config/${compressToEncodedURIComponent(configText)}`;
    }
    if (plugin != null) {
      url += `/plugin/${knownPlugins.has(plugin) ? plugin : compressToEncodedURIComponent(plugin)}`;
    }
    if (ext != null) {
      url += `/ext/${ext}`;
    }
    window.history.replaceState(
      undefined,
      "",
      url,
    );
  }
}

function decompress(text: string) {
  return decompressFromEncodedURIComponent(text.trim()) || ""; // will be null on error
}

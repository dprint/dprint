---
title: Configuration
description: Documentation on dprint's configuration file.
layout: layouts/documentation.njk
---

# Configuration

Configuration allows you to modify how dprint and its plugins behave.

## Setup

See [Setup](/setup).

## Example

```json
{
  "lineWidth": 80,
  "typescript": {
    // This applies to both JavaScript & TypeScript
    "quoteStyle": "preferSingle",
    "binaryExpression.operatorPosition": "sameLine"
  },
  "json": {
    "indentWidth": 2
  },
  "excludes": [
    "**/*-lock.json"
  ],
  "plugins": [
    // You may specify any npm specifiers, urls, or file paths here that you wish.
    "npm:@dprint/typescript@x.x.x",
    "npm:@dprint/json@x.x.x",
    "npm:@dprint/markdown@x.x.x"
  ]
}
```

## Plugins

The `plugins` property specifies which plugins to use for formatting. These may be npm specifiers, URLs, or file paths to a WebAssembly file of the plugin, a process plugin's JSON manifest, or a [process plugin's executable](#using-a-process-plugin-executable).

```json
{
  // ...omitted...
  "plugins": [
    // You may specify any npm specifiers, urls, or file paths here that you wish.
    "npm:@dprint/typescript@x.x.x",
    "npm:@dprint/json@x.x.x",
    "npm:@dprint/markdown@x.x.x"
  ]
}
```

Alternatively, these may be provided to the CLI via the `--plugins <plugin urls or file paths...>` flag.

Note: The order of the plugins in this array defines the precedence. If two plugins support the same file extension then define the one you want to format that extension with first. For more fine grained control, see "associations" below.

### Adding Plugins via CLI

You may add a plugin via the CLI by running:

```sh
dprint add
```

This will prompt asking you which of the standard plugins you want to add.

Alternatively, specify the specific name of the plugin to add based on its GitHub repo:

```sh
dprint add dprint/dprint-plugin-typescript
dprint add g-plane/malva
```

Or for the plugins in the dprint GitHub organization, you can just do:

```sh
dprint add typescript
```

You can also add multiple plugins at once:

```sh
dprint add typescript json markdown
```

Or specify a plugin url:

```sh
dprint add https://plugins.dprint.dev/json-x.x.x.wasm
```

Or from npm:

```sh
dprint add npm:@dprint/json
```

By default Wasm plugins are added without a checksum (process plugins always get one). Use `--checksum` to pin a checksum on the added plugin regardless:

```sh
dprint add --checksum typescript
```

Note: `dprint config add` also works and is equivalent.

### Minimum Dependency Age

For plugins on npm, you can specify a `--minimum-dependency-age`:

```sh
dprint config update --minimum-dependency-age=P3D
```

The value takes the following forms: an ISO-8601 duration (`P3D`, `PT72H`), a plain number of minutes (`1440`), an absolute date (`2026-01-15`) or RFC3339 timestamp to hold back everything published after it, or `0` to turn the requirement off.

With no flag, dprint reads `min-release-age` (in whole days) from the nearest `.npmrc` walking up from the configuration file, then `~/.npmrc` — the same npm setting other tools honour:

```
min-release-age=3
```

There is no minimum otherwise — a version is only ever held back when you ask for one. Some other notes:

- It applies to npm-distributed plugins. Plugins served from a URL carry no publish date for dprint to check, so they resolve as they always have.
- It never downgrades an entry you already have. Existing plugin versions are left alone, and a version you write out yourself (`dprint config add npm:@dprint/json@1.2.3`) is taken as your decision and added as-is — so an explicit version is a way to opt a single plugin out.
- Only stable releases at or below the package's `latest` tag are considered when walking back, so a prerelease can't be selected by a walk back you didn't ask for. A package whose `latest` tag is itself a prerelease walks back through prereleases, since that's all it has.
- `dprint config update` leaves a plugin where it is when no version of its package is old enough, reporting it rather than failing. `dprint init` and `dprint config add` error in the same situation, since there's nothing to write.

### Installing Plugins via CLI

Plugins are downloaded and set up automatically the first time they're needed. To do this ahead of time for the plugins in the configuration file, run:

```sh
dprint install
```

To also install the plugins of the configuration files in descendant directories, run `dprint install --recursive`.

Providing plugins acts like `dprint add` and then installs the plugins in the configuration file:

```sh
dprint install typescript json markdown
```

Note: `dprint config install` also works and is equivalent.

### Updating Plugins via CLI

Plugins can be updated to the latest version in the configuration file by running:

```sh
dprint config update
```

To update configuration files in descendant directories, run `dprint config update --recursive`.

This also updates the npm specifiers with a version in the configuration file's [`extends`](#extending-a-different-configuration-file) (ex. `npm:my-dprint-config@1.0.0` to `npm:my-dprint-config@1.1.0`), computing the new checksum when the specifier has one. Updating an npm specifier with a checksum asks for confirmation first unless `--yes` is provided, since configuration extended with a checksum is trusted to configure process plugins.

To preview the updates that would be made without modifying any files, run `dprint config update --dry-run`.

### Using Plugins from npm

Plugins can be referenced by npm specifiers instead of HTTPS URLs. This is useful in environments where downloading from `plugins.dprint.dev` or other domains is restricted, or when you're already using npm and want one place to download dependencies from.

Supported `npm:` specifier forms:

```jsonc
{
  "plugins": [
    // resolve a pinned version from the npm registry (wasm plugin)
    "npm:@dprint/typescript@0.95.15",

    // process plugin — requires a tarball checksum
    "npm:@dprint/exec@0.9.0/plugin.json@<sha256>",

    // a plugin that isn't at the root of its package
    "npm:@dprint/example@1.0.0/json/plugin.wasm",

    // resolve from your local node_modules, walking up from the config file
    // (use this when an npm package manager manages the version)
    "npm:@dprint/json",
  ],
}
```

Behaviour:

- A version after `@` makes dprint fetch the package from the npm registry and cache it. Wasm plugins don't need a checksum; process plugins do (the `@<sha256>` after the path).
- Omitting the version (`npm:@scope/name`) tells dprint to look up the package in `node_modules` walking up from the config file's directory. Use this when you want npm and your lockfile to be the source of truth.
- The registry is resolved from `NPM_CONFIG_REGISTRY`, then `.npmrc` files walking up from the config, then `~/.npmrc`, then the default `https://registry.npmjs.org`. Scoped registries are supported.
- `dprint config update` will bump versioned npm specifiers to the latest published version (and compute the new checksum for process plugins). Unversioned specifiers are managed by your package manager, so they're skipped. See [Minimum Dependency Age](#minimum-dependency-age) to hold off on npm dependencies that are only days old.
- `dprint add npm:@scope/name` resolves to the latest version and writes the pinned form, unless the package is listed in a nearby `package.json` under `devDependencies` — in which case the unversioned form is written so npm/`package-lock.json` stays the source of truth. When you don't include a plugin path, dprint inspects the package to detect whether it's a Wasm or process plugin and writes the right form automatically — for a process plugin that means `npm:@scope/name@<version>/plugin.json@<sha256>`.

Available npm packages include `@dprint/typescript`, `@dprint/json`, `@dprint/markdown`, `@dprint/asciidoc`, `@dprint/dlang`, `@dprint/blood`, `@dprint/toml`, `@dprint/dockerfile`, `@dprint/biome`, `@dprint/oxc`, `@dprint/bun`, `@dprint/ruff`, `@dprint/sql`, `@dprint/mago`, `@dprint/clang-format`, `@dprint/cedar`, `@dprint/jupyter`, `@dprint/roslyn`, `@dprint/csharpier`, `@dprint/fantomas`, `@dprint/gleam`, `@dprint/rubyfmt`, `@dprint/texfmt`, `@dprint/apfmt`, `@dprint/exec`, and `@dprint/prettier`.

You can also reference a plugin file directly in `node_modules` if you prefer (`"./node_modules/@dprint/typescript/plugin.wasm"`); the `npm:` form just removes the need for that path.

#### Private npm registries

dprint reads `.npmrc` files (walking up from the config, then `~/.npmrc`) to pick a registry and credentials. Both common auth schemes are supported:

```
@mycorp:registry=https://npm.mycorp.com
//npm.mycorp.com/:_authToken=${MYCORP_NPM_TOKEN}
```

- `_authToken=…` → sent as `Authorization: Bearer …`
- `_auth=…` (already base64-encoded user:pass) → sent as `Authorization: Basic …`
- `${VAR}` substitution works the same as for npm itself.

Credentials are dropped on cross-origin redirects (e.g. a registry that redirects tarball downloads to a CDN on a different host), so they never leak outside the configured registry.

npm's proxy settings are also read from `.npmrc` and used for requests to the registry:

```
https-proxy=http://proxy.mycorp.com:8080
noproxy=npm.mycorp.com,localhost
```

- `https-proxy` is preferred over `proxy`, and the nearest `.npmrc` that sets either is used.
- Hosts listed in `noproxy` are connected to directly.
- The `NPM_CONFIG_HTTPS_PROXY`, `NPM_CONFIG_PROXY`, and `NPM_CONFIG_NOPROXY` environment variables take precedence over `.npmrc` files.
- `http://`, `https://`, and `socks` proxies are supported. The setting of an `.npmrc` file other than your own `~/.npmrc` is ignored with a warning when it isn't the url of a proxy (a scheme, a host, and optionally a port and credentials, ex. `http://user:pass@proxy.mycorp.com:8080`), like one with a path or with text after the url, because the editors show it when asking whether to use it.
- When npm has no proxy configured, the `HTTPS_PROXY`/`HTTP_PROXY` environment variables are used the same as for any other download (see [Proxy](/setup#proxy)).

#### Cache layout

Resolved npm packages are extracted under `<dprint-cache>/npm/<registry-host>/<name>@<version>/`. Different registries (public vs. private mirror) get separate directories. Compiled Wasm modules and extracted process-plugin binaries continue to live under `<dprint-cache>/plugins/`. `dprint clear-cache` wipes everything.

### Installing a Process Plugin Offline

For a process plugin distributed as a JSON manifest and platform ZIP archives, download the manifest and the ZIP for your operating system and architecture while you have network access.

1. Copy both files to a local directory, such as `plugins/` next to your dprint configuration.
2. In the manifest entry for your platform, change `reference` to the ZIP's path relative to the manifest, such as `./formatter-windows-x86_64.zip`.
3. Reference the manifest in your configuration's `plugins` array:

   ```jsonc
   {
     "plugins": ["./plugins/plugin.json"]
   }
   ```

Checksums aren't required for local files because nothing is downloaded. To pin them, keep the release's ZIP checksum in the manifest entry and append the SHA-256 checksum of the edited manifest to its path (ex. `"./plugins/plugin.json@<sha256>"`), which then also needs to be updated when the manifest is edited. A manifest with a checksum needs a checksum for what it references, and local process plugins in remote configuration need checksums. To format entirely offline, make sure every plugin in your configuration is available locally.

Alternatively, extract the executable from the ZIP and [reference it directly](#using-a-process-plugin-executable), or reference it in the manifest instead of the ZIP (see below).

### Using a Process Plugin Executable

A process plugin's executable may be referenced by its file path, which is useful when it's installed or built by another tool (ex. Nix). A path is treated as an executable when it ends with `.exe` or, except on Windows, doesn't have an extension. The executable is run where it is instead of being extracted to the cache.

```jsonc
{
  "plugins": [
    // optionally with its SHA-256 checksum, which is then verified (ex. `./tools/dprint-plugin-exec@<sha256>`)
    "./tools/dprint-plugin-exec"
  ]
}
```

To use a different executable on each platform (ex. in a repository that's used on Linux and Windows), reference them in a process plugin's manifest instead of ZIP files:

```jsonc
// ./tools/plugin.json
{
  "schemaVersion": 2,
  "kind": "process",
  "name": "dprint-plugin-exec",
  "version": "0.9.1",
  "linux-x86_64": { "reference": "./linux-x86_64/dprint-plugin-exec" },
  "windows-x86_64": { "reference": "./windows-x86_64/dprint-plugin-exec.exe" }
}
```

Then reference the manifest (ex. `"./tools/plugin.json"`). The executables are run where they are. To pin them, add their SHA-256 checksums to the manifest's entries (ex. `"checksum": "<sha256>"`) and the manifest's checksum to its path (ex. `"./tools/plugin.json@<sha256>"`).

A checksum isn't required for a local process plugin because nothing is downloaded, except in remote configuration files. Without one, editors ask again before running it when it changes (see `editor.allowProcessPlugins` in the [settings file](/global-config#settings-file)). When [`DPRINT_AUTO_INSTALL`](/setup#automatic-installation) doesn't allow process plugins (ex. `0` or `wasm`), a new or changed local process plugin isn't run until you run `dprint install`, the same as for other process plugins.

## Editing Config via CLI

```sh
dprint config edit
```

Editing the configuration file will use the editor configured in the `DPRINT_EDITOR` environment variable, then `VISUAL`, then `EDITOR`. If none of these environment variables are set, it will launch `notepad` on Windows and `nano` elsewhere.

## Excludes

The `excludes` property specifies the file paths exclude from formatting.

These should be file globs according to [`gitignore`'s extended glob syntax](https://git-scm.com/docs/gitignore#_pattern_format):

```json
{
  // ...omitted...
  "excludes": [
    "**/*-lock.json"
  ]
}
```

### Un-excluding gitignored files

Files that are gitignored will be excluded by default, but you can "un-exclude" them by specifying a negated glob:

```json
{
  "excludes": [
    // will format dist.js even though it's gitignored
    "!dist.js"
  ]
}
```

Alternatively, you can disable all `.gitignore` handling with the `--no-gitignore` CLI flag (see [CLI docs](/cli#ignoring-.gitignore)).

### Un-excluding `node_modules`

Directories named `node_modules` are excluded by default, but you can "un-exclude" specific ones by specifying a negated glob:

```json
{
  "excludes": [
    // will format the files in this directory even though it's named node_modules
    "!**/fixtures/node_modules"
  ]
}
```

Note that this needs to match the `node_modules` directory itself and not only the files within it (ex. `!**/fixtures/node_modules/**` won't work) because dprint doesn't look inside an excluded directory.

Alternatively, you can stop excluding all `node_modules` directories with the `--allow-node-modules` CLI flag.

### Escaping glob characters

To match a path that contains glob characters (ex. `[` or `{`) in `includes`/`excludes`, wrap each one in a character class:

```jsonc
{
  "excludes": [
    // excludes a file named {{myfile}}.json
    "[{][{]myfile[}][}].json",
    // excludes a directory named [id]
    "routes/[[]id[]]"
  ]
}
```

## Includes

The `includes` property can be used to limit dprint to only formatting certain files. Generally, you don't need to bother providing this.

```json
{
  // ...omitted...
  "includes": [
    "src/**/*.{ts,tsx,js,jsx,json}"
  ]
}
```

## Associations

By default, plugins will pull in files based on their extension. Sometimes a file may have a different extension or no extension at all, but you still want to format it with a certain plugin. The plugin `"associations"` config allows you to do that by associating a certain file pattern to one or multiple plugins.

For example:

```json
{
  "json": {
    "associations": [
      // format any file named `.myconfigrc` matched by the
      // includes/excludes patterns in any directory with
      // the json plugin
      ".myconfigrc",
      // format this specific file using the json plugin
      "./my-relative-path/to-file",
      // format files that match this pattern
      "**/*.myconfig"
    ]
  },
  "plugins": [
    "npm:@dprint/json@x.x.x"
  ]
}
```

Note that first the `"includes"`/`"excludes"` file resolution occurs and then the associations is used to map those files to a plugin. Specifying associations may also be useful for formatting a file with multiple plugins or forcing a file to be formatted with a specific plugin.

Associations are _additive_: the patterns you specify are matched **in addition to** the file extensions and file names the plugin matches by default. For example, a plugin that formats `.json` files by default will also format `.myconfig` files once `"associations": ["**/*.myconfig"]` is set—`.json` files keep being formatted. To stop matching a default extension or file name, use a negated glob (see below).

### Excluding paths from plugin

A negated glob (`!`) is the way to stop a plugin from matching a file it would otherwise format by default—whether that's a default file extension, a default file name, or a path.

In the following example, both the TypeScript plugin and Prettier plugin support formatting `.js` and `.ts` files. Say we want to only format `.ts` files with the TypeScript plugin and `.js` files with the prettier plugin. To do that, we can place the typescript plugin to have higher precedence in the "plugins" array, then add an excludes for only `!**/*.js`. This will cause the TypeScript plugin to match based on the file extension for `.ts` files, but then be excluded from matching on `.js` files.

```json
{
  "typescript": {
    "associations": [
      "!**/*.js" // don't format javascript files
    ]
  },
  "plugins": [
    "npm:@dprint/typescript@x.x.x",
    "npm:@dprint/prettier@x.x.x"
  ]
}
```

## Shebangs

Scripts on POSIX systems often have no file extension and are identified only by their shebang (ex. `#!/usr/bin/env bash`). The `"shebangs"` config maps a shebang line to a file extension so these files get picked up by the plugin that handles that extension.

```json
{
  "shebangs": {
    "#!/bin/sh": "sh",
    "#!/usr/bin/env bash": "sh",
    "#!/usr/bin/env deno run": "ts"
  }
}
```

With the above, a file named `build` starting with `#!/bin/sh` is formatted as if it were a `.sh` file. Some notes:

- It only applies to files that have no extension and didn't otherwise match a plugin (a plugin's `"associations"` still win, and a negated association pattern is checked against the file's real path). A plugin that handles the mapped extension must be in the `"plugins"` list, otherwise the file is skipped.
- A configured shebang matches when the file's first line equals it or starts with it followed by whitespace, so `#!/usr/bin/env deno run` matches `#!/usr/bin/env deno run --allow-read` but not `#!/usr/bin/env deno runtest`. When multiple entries match, the longest one wins. `#!/usr/bin/env -S deno run` is a different line, so list it separately if you use it.
- Extensionless files are checked for a matching shebang regardless of the config file's `"includes"` patterns. Negated include patterns, `"excludes"`, gitignore, and file patterns provided on the command line (including `--includes-override`) still apply.
- dprint only reads the first line of extensionless files to check for a shebang.
- When using `"extends"`, the shebangs are merged with the extending config's entries taking precedence. A nested config inherits them with `"inherit": true` unless it specifies its own.

## Overrides

The plugin `"overrides"` config changes plugin configuration for specific files
that are already formatted by that plugin.

For example:

```json
{
  "json": {
    "overrides": {
      "files": ["**/package.json", "**/composer.json"],
      "indentWidth": 4,
      "useTabs": false
    }
  },
  "plugins": [
    "npm:@dprint/json@x.x.x"
  ]
}
```

For multiple overrides, change it to an array:

```json
{
  "json": {
    "overrides": [
      {
        "files": ["**/package.json", "**/composer.json"],
        "indentWidth": 4,
        "useTabs": false
      },
      {
        "files": "**/special-package.json",
        "lineWidth": 80
      }
    ]
  },
  "plugins": [
    "npm:@dprint/json@x.x.x"
  ]
}
```

Each override must specify a `"files"` pattern or list of patterns. All other
properties in the override are plugin configuration properties.

Note that `"overrides"` only changes configuration. It does not include files,
exclude files, or associate files with a plugin. File discovery still uses the
top-level `"includes"` and `"excludes"` settings, and plugin routing still uses
the plugin's supported file names, file extensions, and `"associations"`.

When multiple override blocks match the same file, they are applied in order and
later values win.

## Extending a Different Configuration File

You may extend other configuration files by specifying an `extends` property. This may be a file path, URL, or relative path (remote configuration may extend other configuration files via a relative path).

<!-- dprint-ignore -->

```json
{
  "extends": "https://dprint.dev/path/to/config/file.v1.json",
  // ...omitted...
}
```

Referencing multiple configuration files is also supported. These should be ordered by precedence:

```json
{
  "extends": [
    "https://dprint.dev/path/to/config/file.v1.json",
    "https://dprint.dev/path/to/config/other.v1.json"
  ]
}
```

Configuration files in npm packages may be extended with an `npm:` specifier (ex. `npm:my-dprint-config@1.0.0`).

Note: The `includes` property and negated `excludes` (ex. `!**/*.txt`) of extended _remote_ configuration are ignored for security reasons out of an abundance of caution (to disallow the dprint cli pulling in sensitive files) and additionally non-Wasm plugins and the configuration for them (ex. the commands of dprint-plugin-exec) are ignored in remote configuration because they don't run sandboxed. Specify the configuration for process plugins in a local configuration file or [extend the remote configuration with a checksum](#extending-with-a-checksum) instead.

### Extending with a checksum

Put an `@` followed by the SHA-256 checksum of the configuration file at the end of an `extends` entry to ensure the configuration file has exactly that content:

<!-- dprint-ignore -->

```json
{
  "extends": "https://dprint.dev/path/to/config/file.v1.json@<sha256-checksum>"
}
```

The checksum is the SHA-256 hash of the file's bytes, which you can get by running something like `curl -fsSL https://dprint.dev/path/to/config/file.v1.json | sha256sum`. dprint errors when the file's checksum doesn't match, showing the actual checksum. This also works for relative paths and npm specifiers with a version (ex. `npm:@scope/name@1.0.0/dprint.json@<sha256-checksum>`). For npm specifiers, it's the checksum of the package's tarball—the same as for npm plugins.

Remote configuration that a local configuration file extends with a checksum is trusted to specify the configuration of process plugins (ex. the commands of dprint-plugin-exec), since its content can't change without the checksum changing. The same goes for what that configuration extends with a checksum. Everything a configuration file extended with a checksum extends must also have a checksum. It may also specify non-Wasm plugins, negated `excludes`, and associations reaching a parent directory. Otherwise, the rest of the remote configuration restrictions still apply (ex. its `includes` are ignored).

### Remote configuration caching

A remote configuration file is cached and used until it expires according to the caching headers of the response (ex. `Cache-Control: max-age`), or for a day when the response has none. After that, dprint checks the server for a newer version and keeps using the cached one when it's unchanged or the server can't be reached. Run with `--reload=config` to check the server right away (see [reloading remote configuration files and plugins](/cli#reloading-remote-configuration-files-and-plugins)), or put a version in the file name (ex. `file.v1.json`) when a configuration should never change out from under its users.

## Directory Specific Configuration

Useful for monorepos, you may place additional configuration files in descendant directories, including in a descendant directory's [_.config_ directory](/setup#.config-directory). When dprint searches for files to format, it stops descending into a directory once it discovers a configuration file there and uses that configuration file for the files in that subtree instead (see [changing config discovery](/cli#changing-config-discovery)).

By default a nested configuration file is completely independent—it does not pick up the plugins or configuration of the ancestor configuration file:

<!-- dprint-ignore -->

```json
// ./sub-project/dprint.json
{
  // only TOML files in ./sub-project will be formatted
  "plugins": [
    "npm:@dprint/toml@x.x.x"
  ]
}
```

To instead inherit the plugins and configuration of the ancestor configuration file, specify `"inherit": true`:

<!-- dprint-ignore -->

```json
// ./sub-project/dprint.json
{
  "inherit": true,
  "typescript": {
    // inherits the ancestor's TypeScript config, but overrides the indent width
    "indentWidth": 2
  }
}
```

When inheriting:

- Plugins specified in the nested configuration file have precedence over the ancestor's plugins. Any plugins not specified are inherited from the ancestor.
- Plugin configuration is merged with the nested configuration file winning on conflicts.
- The ancestor's `excludes` are combined with the nested configuration file's `excludes`.
- The ancestor's `includes` are _not_ inherited.

Inheriting is opt-in (rather than opt-out) so that adding a configuration file higher up in the directory structure does not unexpectedly start affecting a nested configuration file.

## Incremental

By default, dprint will only format files that have changed since the last time you formatted the code in order to drastically improve performance.

You can disable this or choose how dprint finds the files that changed in your dprint configuration file:

```json
{
  // etc...
  "incremental": false
  // etc...
}
```

The possible values are:

- `true` (default) - Uses `"metadata"` on macOS except on a CI and `"content"` everywhere else.
- `false` - Formats every file.
- `"content"` - Opens every file and compares its content. Specify this if your files are on a file system where the metadata isn't reliable (ex. some network drives).
- `"metadata"` - Does not open the files whose metadata (ex. size, modified time, and change time) has not changed and compares the content of the rest. On Windows, this does not notice a change made through a memory mapped file, and needs Windows 11 24H2 or Windows Server 2025 (`"content"` is used in older versions).

Alternatively, specify the value on the CLI:

```sh
dprint fmt --incremental=false
```

Or set the `DPRINT_INCREMENTAL` environment variable, which is useful for choosing what's best for your machine in every project:

```sh
export DPRINT_INCREMENTAL=metadata
```

Specifying only to enable it (`--incremental`, `--incremental=true`, or `DPRINT_INCREMENTAL=true`) still uses `content` or `metadata` when that's what the environment variable or otherwise the configuration file specifies.

### Incremental cache directory

To reuse the incremental cache across checkouts, set `incrementalCacheDir` in the project's own configuration file and save that directory as a task output. Choose `"content"` to use the same cache format on systems with different defaults.

```json
{
  "incremental": "content",
  "incrementalCacheDir": ".cache/dprint"
}
```

Use a dedicated subdirectory relative to the configuration file, with forward slashes and no `..` components. For example, with `.config/dprint.json` the cache above goes in `.config/.cache/dprint`. Ignore the directory in version control. Plugins still use the [usual cache directory](/setup#custom-cache-directory).

This setting takes precedence over automatic `node_modules` discovery. Setting [`DPRINT_NODE_MODULES_CACHE` to `0` or `false`](/cli#incremental-formatting) overrides both locations and uses dprint's usual cache directory. This is useful when CI saves only that directory.

Global, remote and extended configurations can't set `incrementalCacheDir`, and nested configurations don't inherit it. If the directory can't be created or the path goes through a symlink, dprint falls back to its usual cache directory. The generated cache files are excluded from formatting. Other files in the directory are still eligible.

## Global Configuration

There are certain non-language specific configuration that can be specified. These are specified on the main configuration object, but can be overridden on a per-plugin basis.

For example:

```json
{
  "lineWidth": 160,
  "useTabs": true,
  "typescript": {
    "lineWidth": 80
  },
  "json": {
    "indentWidth": 2,
    "useTabs": false
  },
  "plugins": [
    // etc...
  ]
}
```

Note: dprint does not provide or enforce any defaults for the global configuration. The defaults are set on a per plugin basis. When a value is not provided, the plugin may choose to use its default.

### `lineWidth`

The width of a line the formatter will try to stay under. Note that this limit will be exceeded in certain cases.

### `indentWidth`

The number of spaces for an indent when using spaces or the number of characters to treat an indent as when using tabs.

### `newLineKind`

The kind of newline to use.

- `auto` - For each file, uses the newline kind found at the end of the last line.
- `crlf` - Uses carriage return, line feed.
- `lf` - Uses line feed.
- `system` - Uses the system standard (ex. crlf on Windows).

### `useTabs`

Whether to use tabs (`true`) or spaces (`false`).

## Locking Configuration—Opinionated Configurations

You may want to publish your own opinionated configuration and disallow anyone using it from overriding the properties.

This can be done by adding a `"locked": true` property to each plugin configuration you wish to lock.

Note: When doing this, ensure you set all the global configuration values if you wish to enforce those.

### Example

Say the following configuration were published at `https://dprint.dev/configs/my-config.json`:

```json
{
  "typescript": {
    "locked": true,
    "lineWidth": 80,
    "indentWidth": 2,
    "useTabs": false,
    "quoteStyle": "preferSingle",
    "binaryExpression.operatorPosition": "sameLine"
  },
  "json": {
    "locked": true,
    "lineWidth": 80,
    "indentWidth": 2,
    "useTabs": false
  }
}
```

The following would work fine:

```json
{
  "extends": "https://dprint.dev/configs/my-config.json",
  "myOtherPlugin": {
    "propertySeparator": "comma"
  },
  "plugins": [
    "npm:@dprint/typescript@x.x.x",
    "npm:@dprint/json@x.x.x",
    "https://plugins.dprint.dev/my-other-plugin-0.1.0.wasm"
  ]
}
```

But specifying properties in the `"typescript"` or `"json"` objects would cause an error when running in the CLI:

```json
{
  "extends": "https://dprint.dev/configs/my-config.json",
  "typescript": {
    "useBraces": "always" // error, "typescript" config was locked
  },
  "json": {
    "lineWidth": 120 // error, "json" config was locked
  },
  "myOtherPlugin": {
    "propertySeparator": "comma"
  },
  "plugins": [
    "npm:@dprint/typescript@x.x.x",
    "npm:@dprint/json@x.x.x",
    "https://plugins.dprint.dev/my-other-plugin-0.1.0.wasm"
  ]
}
```

## Configuration Variables

Requires dprint >= 0.47.0

dprint expands certain variables in the config:

- `${configDir}` - The current configuration's directory.
- `${originConfigDir}` - The original configuration's directory. Useful when the current config is being extended by another configuration file and you want the original directory.

For example, in a JSON value you might do `"rustfmt --config-path ${configDir}/rustfmt.toml"`.

This is useful to use in some scenarios like with [dprint-plugin-exec](https://github.com/dprint/dprint-plugin-exec) because the CLI will only launch a single plugin for many configs and when resolving configs, the plugins have no concept of where that config was resolved from. Additionally, configs may resolve other configs and perhaps you want to use the directory of a configuration file that was extended.

Note: dprint will error for unknown configuration variables (ex. `"${unknown}"`). You can get around this by escaping the `$` sign (ex. `"\\${unknown}"`).

## Plugin/Language Specific Configuration

Running `dprint help` will list the help urls for all the configured plugins in your configuration file. On those pages you can view the help information.

For information on the official plugins' configuration, see the [plugins](https://dprint.dev/plugins/) section.

Next step: [CLI](/cli)

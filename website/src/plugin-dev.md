---
title: Creating a Plugin
description: Documentation on creating your own dprint formatting plugin.
layout: layouts/plugins_page.njk
---

# Creating a Plugin

As outlined in [plugins](/plugins), there are Wasm plugins and process plugins.

- Wasm plugins can be written in any language that supports compiling to a WebAssembly file (_.wasm_) (highly recommended)
- Process plugins can be written in any language that supports compiling to an executable.

Links:

- [Wasm plugin development](https://github.com/dprint/dprint/blob/main/docs/wasm-plugin-development.md)
- [Process plugin development](https://github.com/dprint/dprint/blob/main/docs/process-plugin-development.md)

Note that plugins only need to conform to a general interface that doesn't prescribe a certain way of implementing the formatter. In Rust, you may want to use the `dprint-core` crate's [`formatting`](https://docs.rs/dprint-core/0.28.0/dprint_core/formatting/index.html) feature as it provides a better starting point for implementing a formatter. See an overview [here](https://github.com/dprint/dprint/blob/main/docs/overview.md)

## Package a Wasm plugin for npm

The dprint CLI looks for `plugin.wasm` at the root of an npm package by default. Put your compiled Wasm plugin there and add a `package.json`:

```json
{
  "name": "@example/plugin",
  "version": "0.1.0"
}
```

To test the package without publishing it:

1. Run `npm pack --dry-run --ignore-scripts` in the package directory to check that `plugin.wasm` is included, then run `npm pack --ignore-scripts` to create the tarball.
2. In a separate test project, install the tarball with `npm install --ignore-scripts --save-dev ../path/to/example-plugin-0.1.0.tgz`.
3. Add `"npm:@example/plugin"` to the `plugins` array in `dprint.json` and run `dprint fmt` on a file your plugin supports.

Once you [publish the package](https://docs.npmjs.com/cli/v11/commands/npm-publish/), users can pin it with `npm:@example/plugin@0.1.0`. See [npm plugin specifiers](/config/#plugins) for registry and local resolution details.

## Listing your plugin on dprint.dev

Release plugins from a public GitHub repository through [plugins.dprint.dev](https://plugins.dprint.dev). Create a GitHub release that contains a `plugin.wasm` asset (or `plugin.json` for a process plugin) and, when your plugin has configuration options, a `schema.json` asset. Plugin tags cannot contain a dash; use a tag like `0.1.0` so the plugin URL has the same shape as other plugins:

```text
https://plugins.dprint.dev/<username>/<repo_name>-<tag_name>.wasm
https://plugins.dprint.dev/<username>/<repo_name>/<tag_name>/schema.json
```

Once the release exists, request approval by opening a pull request to the [`dprint/plugins` repository](https://github.com/dprint/plugins) with your GitHub username and plugin repository. Its README covers release-asset serving for approved repositories and URL conventions. Adding `x-plugin` metadata to your schema (below) also gives the plugins site the display name, description, config key, and file types it uses when listing your plugin on [dprint.dev/plugins](https://dprint.dev/plugins/).

## Your plugin's page on dprint.dev

A plugin listed on [dprint.dev](/plugins/) can write the overview on its page. Add an `x-overview` property with markdown to the root of the `schema.json` of a release (or, when your configuration is nested under a key, to the schema of that key):

```json
{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "x-overview": "Formats Example files.\n\n## Install and Setup\n\n...",
  "properties": {}
}
```

Markdown is awkward to write in a JSON string, so it's easier to keep the overview in an `overview.md` beside the schema and add it when releasing with [`@dprint/automation`'s release-schema task](https://github.com/dprint/automation#publishing-a-config-schema), which the dprint plugins use. It also sets the version in the schema's `$id` and puts it in the plugin's own npm specifier. Add it to your deno.json with `deno add jsr:@dprint/automation`, then run:

```shellsession
deno run -A @dprint/automation/tasks/release-schema deployment/schema.json 0.1.0 --npm @example/plugin
```

The page shows the overview of the latest release, or the overview written on dprint.dev when the release doesn't have one. Start the headings at `##`, since the page's title is the plugin's name. To keep the page safe for visitors:

- HTML is shown as text.
- Images are shown as their alt text.
- Links are only kept when they're relative or to a trusted site, like dprint.dev, plugins.dprint.dev, github.com, or npmjs.com. Other links are shown as text.

A `"npm:@example/plugin@x.x.x"` string in a code block is replaced with the latest version, like on the rest of dprint.dev.

## Your plugin's details on plugins.dprint.dev

The [plugins.dprint.dev](https://plugins.dprint.dev) info file, which `dprint init`, `dprint add`, and this site use, lists what a plugin formats and how to find it. A plugin can say these itself with an `x-plugin` property at the root of the `schema.json` of a release, which replaces what's listed for it:

```json
{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "x-plugin": {
    "displayName": "example",
    "description": "Example code formatter.",
    "keywords": ["example"],
    "configKey": "example",
    "fileExtensions": ["ex"],
    "fileNames": [],
    "configExcludes": ["**/node_modules"]
  },
  "properties": {}
}
```

It can also have a `defaultConfig` with the configuration `dprint init` adds for the plugin (ex. associations it recommends, like `{ "associations": ["**/Dockerfile.*"] }`), and `configItems` with configuration `dprint init` merges in when it finds files with certain extensions (ex. `[{ "match": { "fileExtensions": ["sh"] }, "config": { "commands": [{ "command": "shfmt", "exts": ["sh"] }] } }]`).

The file extensions and names can leave out ones the plugin formats, but shouldn't have others. For a Wasm plugin, [`@dprint/automation`'s publish-schema task](https://github.com/dprint/automation#publishing-a-config-schema) checks this and that the config key is the plugin's.

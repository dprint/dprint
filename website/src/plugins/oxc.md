---
title: Oxc Plugin
description: Documentation on the Oxc code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats files via [Oxc](https://oxc.rs). It formats the languages that Oxc's formatter formats natively in Rust:

- JavaScript and TypeScript (including JSX)
- JSON, JSONC, and JSON5
- CSS, SCSS, and Less
- GraphQL
- YAML
- TOML
- Markdown
- HTML and XHTML (including Angular templates named `*.component.html`)
- Vue

Code embedded in these files is also formatted (ex. CSS or GraphQL in a JavaScript template literal, or code blocks in Markdown).

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add oxc
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"oxc"` property to add configuration:

```json
{
  "oxc": {
    // oxc's config goes here
  },
  "plugins": [
    "npm:@dprint/oxc@x.x.x"
  ]
}
```

## Configuration

The configuration is shared between the languages. For example, `quoteStyle` applies to JavaScript, CSS, YAML, and so on.

### Disabling languages

Every language is formatted by default. To have the plugin leave the files of a language alone, set its `<language>.enabled` option to `false`:

```json
{
  "oxc": {
    "markdown.enabled": false,
    "yaml.enabled": false
  }
}
```

The languages are `javascript`, `typescript`, `json`, `jsonc`, `json5`, `graphql`, `css`, `scss`, `less`, `yaml`, `markdown`, `toml`, `html`, and `vue`. JSX is part of `javascript`, TSX is part of `typescript`, and Angular templates are part of `html`.

A disabled language's files are no longer matched by this plugin, so dprint formats them with the next plugin that matches them, if any. This only decides which files are formatted: code embedded in a file of an enabled language is still formatted (ex. CSS in a JavaScript template literal when `css.enabled` is `false`).

## Using with other plugins

This plugin formats many kinds of files, so it may match the same files as another plugin in your config file. The order of the `"plugins"` array defines the precedence, so list a plugin before this one to have it format the files they both match:

```json
{
  "plugins": [
    // formats .json files instead of the Oxc plugin
    "npm:@dprint/json@x.x.x",
    "npm:@dprint/oxc@x.x.x"
  ]
}
```

For more fine grained control, see [associations](/config/#associations) or see [disabling languages](#disabling-languages).

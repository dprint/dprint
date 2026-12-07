---
title: Biome Plugin
description: Documentation on the Biome code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats JavaScript, TypeScript, JSON, and JSONC files via [Biome](https://biomejs.dev). It also formats CSS and GraphQL files when [enabled](#enabling-and-disabling-languages).

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add biome
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"biome"` property to add configuration:

```json
{
  "biome": {
    // biome's config goes here
  },
  "plugins": [
    "npm:@dprint/biome@x.x.x"
  ]
}
```

## Enabling and disabling languages

Each language has a `<language>.enabled` option that decides if the plugin formats the files of that language:

```json
{
  "biome": {
    "css.enabled": true,
    "json.enabled": false,
    "jsonc.enabled": false
  }
}
```

| Option               | Files                           | Default |
| -------------------- | ------------------------------- | ------- |
| `javascript.enabled` | `.js`, `.jsx`, `.cjs`, `.mjs`   | `true`  |
| `typescript.enabled` | `.ts`, `.tsx`, `.cts`, `.mts`   | `true`  |
| `json.enabled`       | `.json`                         | `true`  |
| `jsonc.enabled`      | `.jsonc`                        | `true`  |
| `css.enabled`        | `.css`                          | `false` |
| `graphql.enabled`    | `.graphql`, `.graphqls`, `.gql` | `false` |

A disabled language's files are no longer matched by this plugin, so dprint formats them with the next plugin that matches them, if any.

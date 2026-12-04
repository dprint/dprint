---
title: JSON Plugin
description: Documentation on the JSON code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Supports:

- JSON
- JSONC (JSON with comments)
- JSON5 (`.json5` files)

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add json
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"json"` property to add configuration:

```json
{
  "json": {
    // json config goes here
  },
  "plugins": [
    "npm:@dprint/json@x.x.x"
  ]
}
```

## JSON5

In `.json5` files, the plugin keeps what JSON5 allows as written: property names without quotes or in single quotes, strings in single quotes, and numbers like `.5`, `0xFF` or `Infinity`. Trailing commas follow `"trailingCommas": "jsonc"` like `.jsonc` files do.

To remove or add the quotes of property names, set `json5.quoteProps`, and to change the quotes of strings, set `json5.quoteStyle` (see the [configuration](/plugins/json/config/)). Files with other extensions are always written as JSON.

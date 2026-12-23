---
title: Blood Plugin
description: Documentation on the Blood code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Formats [Blood](https://github.com/anomalyco/blood) files (`.blood`).

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add blood
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"blood"` property to add configuration:

```jsonc
{
  "blood": {
    // blood config goes here
  },
  "plugins": [
    "npm:@dprint/blood@x.x.x"
  ]
}
```

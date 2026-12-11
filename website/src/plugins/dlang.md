---
title: D Plugin
description: Documentation on the D code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Formats [D](https://dlang.org) files (`.d` and `.di`).

The plugin formats in the style of the [D style guide](https://dlang.org/dstyle.html) and Phobos by default, with its own parser, so nothing else needs to be installed. Formatting only ever changes the whitespace between tokens, and a file is left as it is with an error if anything else would change. A declaration or statement the parser doesn't understand is left as it is while the rest of the file is formatted, and so are `asm` blocks.

The defaults of `lineWidth` (120), `indentWidth` (4), `useTabs` and `newLineKind` (`lf`) are the D style guide's rather than dprint's, but the global configuration still applies when it's set.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add dlang
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"dlang"` property to add configuration:

```jsonc
{
  "dlang": {
    // dlang config goes here
    "braceStyle": "otbs"
  },
  "plugins": [
    "npm:@dprint/dlang@x.x.x"
  ]
}
```

The `braceStyle` option says where the opening brace of a block goes: `allman` (the default, on its own line), `otbs` (at the end of the line, with `} else {`) or `stroustrup` (at the end of the line, with `else` on its own line).

A `// dprint-ignore` comment leaves the declaration or statement after it as it is, and a `// dprint-ignore-file` comment at the start of a file leaves the whole file as it is.

---
title: tex-fmt Plugin
description: Documentation on the tex-fmt (LaTeX and BibTeX) code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Wrapper plugin that formats LaTeX and BibTeX code via [tex-fmt](https://github.com/WGUNDERWOOD/tex-fmt). It runs tex-fmt's own code compiled to Wasm, so it formats like the tex-fmt CLI.

Formats .tex, .sty, .cls and .bib files.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add texfmt
```

This will update your config file to have an entry for the plugin. Then optionally specify a `"texfmt"` property to add configuration:

```jsonc
{
  "texfmt": {
    // tex-fmt's config goes here
  },
  "plugins": [
    "npm:@dprint/texfmt@x.x.x"
  ]
}
```

A `tex-fmt.toml` file isn't read, so put its options in the `"texfmt"` property instead. `useTabs` indents with one tab per level, rather than one tab per `indentWidth`.

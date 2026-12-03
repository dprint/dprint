---
title: INI Plugin
description: Documentation on the INI code formatting plugin for dprint.
layout: layouts/plugin.njk
---

Formats INI files (`.ini` and `.editorconfig`).

INI has no specification, and the programs that read it disagree on the details, so the plugin only changes what they agree doesn't matter: the indentation of section headers, entries and comments, the spaces around the `=` of an entry, trailing whitespace, and blank lines. The text of keys, values and section headers is kept as written, including quotes and anything that looks like an inline comment.

The lines of a value written over multiple lines (ex. in a `setup.cfg` or `tox.ini`) stay indented further than their entry, and the line after one ending in a backslash (ex. in a gitconfig or a systemd unit) is kept exactly as written.

## Install and Setup

In your project's directory with a dprint.json file, run:

```shellsession
dprint add ini
```

This will update your config file to have an entry for the plugin. Then optionally specify an `"ini"` property to add configuration:

```json
{
  "ini": {
    // ini config goes here
  },
  "plugins": [
    "npm:@dprint/ini@x.x.x"
  ]
}
```

To format other files that are written in INI (ex. `.gitconfig` or systemd units), add them to `"associations"`:

```json
{
  "ini": {
    "associations": ["**/.gitconfig", "**/*.service"]
  }
}
```

# dprint

[![npm](https://img.shields.io/npm/v/dprint.svg)](https://www.npmjs.com/package/dprint)
[![crates.io](https://img.shields.io/crates/v/dprint.svg)](https://crates.io/crates/dprint)
[![Homebrew](https://img.shields.io/badge/dynamic/json.svg?url=https://formulae.brew.sh/api/formula/dprint.json&query=$.versions.stable&label=homebrew)](https://formulae.brew.sh/formula/dprint)

One tool to format all your code.

## Links

- [Overview](https://dprint.dev/overview)
- [Getting Started](https://dprint.dev/install)
- [Playground](https://dprint.dev/playground)

## Plugins

See https://dprint.dev/plugins/

Repos:

- [dprint-plugin-typescript](https://github.com/dprint/dprint-plugin-typescript) - TypeScript/JavaScript code formatter.
- [dprint-plugin-json](https://github.com/dprint/dprint-plugin-json) - JSON/JSONC/JSON5 code formatter.
- [dprint-plugin-markdown](https://github.com/dprint/dprint-plugin-markdown) - Markdown code formatter.
- [dprint-plugin-toml](https://github.com/dprint/dprint-plugin-toml) - TOML code formatter.
- [dprint-plugin-jupyter](https://github.com/dprint/dprint-plugin-jupyter) - Jupyter notebook code block formatter.
- [dprint-plugin-dockerfile](https://github.com/dprint/dprint-plugin-dockerfile) - Dockerfile code formatter.
- [dprint-plugin-sql](https://github.com/dprint/dprint-plugin-sql) - SQL code formatter (PostgreSQL, MySQL, SQL Server, SQLite, Oracle, BigQuery and Snowflake).
- [dprint-plugin-ini](https://github.com/dprint/dprint-plugin-ini) - INI code formatter.
- [dprint-plugin-asciidoc](https://github.com/dprint/dprint-plugin-asciidoc) - AsciiDoc code formatter.
- [dprint-plugin-dlang](https://github.com/dprint/dprint-plugin-dlang) - D code formatter.
- [dprint-plugin-prettier](https://github.com/dprint/dprint-plugin-prettier) - Prettier wrapper plugin.
- [dprint-plugin-biome](https://github.com/dprint/dprint-plugin-biome) - Biome (JS/TS/JSON/CSS/GraphQL) wrapper plugin.
- [dprint-plugin-oxc](https://github.com/dprint/dprint-plugin-oxc) - Oxc (JS/TS/JSON/CSS/SCSS/Less/GraphQL/YAML/Markdown/TOML/HTML/Vue) wrapper plugin.
- [dprint-plugin-bun](https://github.com/dprint/dprint-plugin-bun) - Bun (JS/TS/JSON/CSS/SCSS/Less/GraphQL/YAML/Markdown/HTML/Vue/Handlebars/Svelte/TOML) wrapper plugin.
- [dprint-plugin-tidy](https://github.com/dprint/dprint-plugin-tidy) - tidy (HTML/Vue/Handlebars/CSS/SCSS/Less/JSON/YAML/TOML/XML/GraphQL/INI/Dockerfile/Markdown/JS/TS) wrapper plugin.
- [dprint-plugin-roslyn](https://github.com/dprint/dprint-plugin-roslyn) - Roslyn (C#/VB) wrapper plugin.
- [dprint-plugin-csharpier](https://github.com/dprint/dprint-plugin-csharpier) - CSharpier (C#/XML) wrapper plugin.
- [dprint-plugin-fantomas](https://github.com/dprint/dprint-plugin-fantomas) - Fantomas (F#) wrapper plugin.
- [dprint-plugin-mago](https://github.com/dprint/dprint-plugin-mago) - Mago (PHP) wrapper plugin.
- [dprint-plugin-clang-format](https://github.com/dprint/dprint-plugin-clang-format) - clang-format (C/C++/Objective-C/Protobuf) wrapper plugin.
- [dprint-plugin-cedar](https://github.com/dprint/dprint-plugin-cedar) - cedar-policy-formatter (Cedar) wrapper plugin.
- [dprint-plugin-typstyle](https://github.com/dprint/dprint-plugin-typstyle) - Typstyle (Typst) wrapper plugin.
- [dprint-plugin-nix](https://github.com/dprint/dprint-plugin-nix) - nixfmt-rs (Nix) wrapper plugin.
- [dprint-plugin-alejandra](https://github.com/dprint/dprint-plugin-alejandra) - Alejandra (Nix) wrapper plugin.
- [dprint-plugin-kdl](https://github.com/dprint/dprint-plugin-kdl) - kdl-rs (KDL) wrapper plugin.
- [dprint-plugin-shuck](https://github.com/dprint/dprint-plugin-shuck) - shuck-formatter (sh/Bash/Zsh) wrapper plugin.
- [dprint-plugin-shfmt](https://github.com/dprint/dprint-plugin-shfmt) - shfmt (sh/Bash/Zsh) wrapper plugin.
- [dprint-plugin-stylua](https://github.com/dprint/dprint-plugin-stylua) - StyLua (Lua/Luau) wrapper plugin.
- [dprint-plugin-zig](https://github.com/dprint/dprint-plugin-zig) - zig fmt (Zig) wrapper plugin.
- [dprint-plugin-gleam](https://github.com/dprint/dprint-plugin-gleam) - gleam format (Gleam) wrapper plugin.
- [dprint-plugin-rubyfmt](https://github.com/dprint/dprint-plugin-rubyfmt) - rubyfmt (Ruby) wrapper plugin.
- [dprint-plugin-texfmt](https://github.com/dprint/dprint-plugin-texfmt) - tex-fmt (LaTeX/BibTeX) wrapper plugin.
- [dprint-plugin-terraform](https://github.com/dprint/dprint-plugin-terraform) - Terraform, OpenTofu and HCL formatter (tofu fmt and hclfmt).
- [dprint-plugin-buildifier](https://github.com/dprint/dprint-plugin-buildifier) - buildifier (Bazel/Starlark) wrapper plugin.
- [dprint-plugin-wat](https://github.com/dprint/dprint-plugin-wat) - wat_formatter (WebAssembly Text Format) wrapper plugin.
- [dprint-plugin-ruff](https://github.com/dprint/dprint-plugin-ruff) - Ruff (Python) wrapper plugin.
- [dprint-plugin-rustfmt](https://github.com/dprint/dprint-plugin-rustfmt) - rustfmt (Rust) wrapper plugin.
- [dprint-plugin-apfmt](https://github.com/dprint/dprint-plugin-apfmt) - apfmt (Rust) wrapper plugin.
- [dprint-plugin-exec](https://github.com/dprint/dprint-plugin-exec) - Formats code with any CLI executable.
- [Malva](https://github.com/g-plane/malva) - CSS, SCSS, Sass, and Less formatter
- [markup_fmt](https://github.com/g-plane/markup_fmt) - HTML, Vue, Svelte, Astro, Angular, Jinja, Twig, Nunjucks, Vento, Mustache, Handlebars and XML formatter.
- [pretty_graphql](https://github.com/g-plane/pretty_graphql) - GraphQL formatter.
- [pretty_yaml](https://github.com/g-plane/pretty_yaml) - YAML formatter.
- [dprint-plugin-gofumpt](https://github.com/jakebailey/dprint-plugin-gofumpt) - Go (gofumpt) formatter.
- [panache](https://github.com/jolars/dprint-plugin-panache) - Quarto, Pandoc, R Markdown, and Markdown formatter.
- [badness](https://github.com/jolars/dprint-plugin-badness) - LaTeX and BibTeX formatter.
- [arity](https://github.com/jolars/dprint-plugin-arity) - R formatter.
- [fatou](https://github.com/jolars/dprint-plugin-fatou) - Julia formatter.
- [bibtex-tidy](https://github.com/apcamargo/dprint-plugin-bibtex-tidy) - BibTeX (bibtex-tidy) formatter.
- [dprint-plugin-swift](https://github.com/drluckyspin/dprint-plugin-swift) - Swift (SwiftFormat) formatter.
- [lax-css](https://github.com/bartlomieju/lax-css) - CSS, SCSS, and Less formatter.
- [lax-markup](https://github.com/bartlomieju/lax-markup) - HTML, XML, SVG, Vue, Svelte, and Astro formatter.
- [lax-sql](https://github.com/bartlomieju/lax-sql) - SQL formatter.
- [cmakefmt](https://github.com/cmakefmt/cmakefmt) - CMake formatter.
- [cmakefmt (azais-corentin)](https://github.com/azais-corentin/cmakefmt) - CMake formatter.

## Code Signing Policy

Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

### Scope

Official Windows release binaries (`dprint.exe`) and the Windows installer (`dprint-x86_64-pc-windows-msvc-installer.exe`) are signed during automated GitHub Actions release builds from this repository.

### Team roles

- **Committers, reviewers, and approvers:** [@dsherret](https://github.com/dsherret)

### Privacy statement

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

## Notes

I do a lot of this development in my spare time. Please consider [sponsoring](https://dprint.dev/sponsor) if you are a commercial company using this.

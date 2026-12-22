---
title: Setup
description: Documentation on setting up dprint to format a collection of code.
layout: layouts/documentation.njk
---

# Setup dprint

After [installing](/install), the main part of getting setup is to create a _dprint.json_/_dprint.jsonc_, or hidden _.dprint.json_/_.dprint.jsonc_ file in your project.

This file will outline:

1. The plugins to use.
2. The configuration to use for formatting files.
3. Which files to include and exclude from formatting.

## Quick Setup

Using the `dprint init` command is a quick way to get setup formatting your project.

Open a terminal in the root directory of your project and run the following command:

```sh
dprint init
```

This will create a _dprint.json_ file in the current working directory. If you are connected to the internet, it will prompt you to select from the latest plugins, pre-selecting the ones that match the files found in the current directory. Use the spacebar to toggle a plugin, type to filter the list, and press enter when finished. Press the right arrow on a plugin to change which files it formats and its options, and hold shift with the up or down arrow to change the order of the selected plugins.

If the directory already has a configuration file, `dprint init` adds the selected plugins to it instead.

### Init preferences

If you find yourself making the same choices every time you run `dprint init`, you can save them by running:

```sh
dprint init --preferences
```

This opens a prompt that only changes your preferences, without creating a configuration file or looking at the files in the current directory. Press the spacebar on a plugin to cycle it between preferred, avoided, and neither.

- **Preferred** plugins are pre-selected ahead of other plugins that format the same files, in the order you put them. For example, preferring Biome means it's selected instead of the TypeScript plugin in a project with TypeScript files. Press the right arrow on a preferred plugin to choose which files it formats and the options it's initialized with.
- **Avoided** plugins are never pre-selected and are listed last, so the next plugin for their files is selected instead. They can still be selected manually.

Press enter to save or escape to cancel. In the `dprint init` prompt, preferred plugins are marked with ★ and avoided ones with ✗.

The preferences are saved to the `init` property of the [settings file](/global-config#settings-file) and are used by `dprint init` from then on, including with `--yes`.

### Non-interactive init

Pass the `--yes` or `-y` flag to skip the prompt and accept the plugins selected based on the files in the current directory. This is useful in scripts:

```sh
dprint init --yes
```

The prompt is also skipped automatically when there is no interactive terminal.

## Manual Setup

Create a _dprint.json_/_dprint.jsonc_ or hidden _.dprint.json_/_.dprint.jsonc_ file in the root directory of the project and read the [configuration documentation](/config).

## Hidden Config File

The dprint CLI supports a default hidden configuration at _.dprint.json_ or _.dprint.jsonc_.

## `.config` Directory

To keep it out of the root directory of the project, the configuration file may instead be placed in a _.config_ directory at _.config/dprint.json_ or _.config/dprint.jsonc_. The _.config_ directory is treated as part of its parent directory, so the configuration file applies to the parent directory and is found when running dprint from anywhere within it, including from within the _.config_ directory.

## Custom Config File Location

It is recommended to use an auto-discoverable dprint configuration file name (ex. _dprint.json_) as the location of your configuration file because it will be automatically picked up by the CLI and editor plugins. If you place it in another other location then it will need to be manually specified using the `--config <path>` or `-c <path>` flag whenever you run a command.

### `dprint init` with custom config file location

You may specify a custom path for the creation of a configuration file via `dprint init` by specifying it with the `-c` or `--config` flag.

```sh
dprint init --config .dprint.jsonc
dprint init --config path/to/dprint.json
```

## Pre-commit

You can run dprint from [pre-commit](https://pre-commit.com/) with a local hook that uses the `dprint` executable installed in your project environment. Add a `.pre-commit-config.yaml` entry like:

```yaml
repos:
  - repo: local
    hooks:
      - id: dprint
        name: dprint
        entry: dprint fmt --staged
        language: system
        pass_filenames: false
```

`dprint fmt --staged` formats staged files that match your dprint configuration, so dprint's own `includes` and `excludes` rules decide which files it handles. If your configuration only formats certain file types, you can add a pre-commit `files` pattern to skip unrelated commits:

```yaml
      - id: dprint
        name: dprint
        entry: dprint fmt --staged
        language: system
        pass_filenames: false
        files: \.(ts|tsx|js|json|md)$
```

The hook uses the dprint executable available on the machine (`language: system`), so install dprint in your development environment and in CI. On [pre-commit.ci](https://pre-commit.ci/), hooks run without network access; install any Wasm plugins or npm-based process plugins ahead of time (for example as project dependencies in `node_modules`) instead of relying on automatic downloads during the hook.

## Global Config File

See [global configuration](/global-config)

## Custom Cache Directory

By default, dprint stores information in the current system user's cache directory (`~/.cache/dprint` on Linux, `~/Library/Caches/dprint` on Mac, and `%LOCALAPPDATA%/dprint` on Windows) such as cached plugins and incremental formatting information (the incremental formatting information is stored in the nearest `node_modules/.cache/dprint` folder instead when there is one and `DPRINT_NODE_MODULES_CACHE` isn't `0`, see [incremental formatting](/cli#incremental-formatting)). If you would like to store the cache in a custom location, then specify a `DPRINT_CACHE_DIR` environment variable. Note that this directory may be periodically deleted by the CLI, so if you set it please make sure it's set correctly and you're ok with the custom directory being deleted.

## Nix and NixOS

dprint is in nixpkgs (ex. `nix shell nixpkgs#dprint`). Some things to know when using it with Nix:

- **Sandboxed builds**: Nix builds (ex. a `checkPhase` or `nix flake check`) set `HOME` to a directory that doesn't exist and can't be created, so set `DPRINT_CACHE_DIR` to the absolute path of a writable directory (ex. `export DPRINT_CACHE_DIR="$TMPDIR/dprint"`) or use nixpkgs' `writableTmpDirAsHomeHook`. Builds also don't have network access, so reference plugins by their paths in the Nix store instead of by npm specifier or URL.
- **Wasm plugins**: nixpkgs packages many Wasm plugins as `dprint-plugins.<name>`, where the plugin is at `plugin.wasm` in the output (ex. `--plugins ${pkgs.dprint-plugins.dprint-plugin-json}/plugin.wasm`). A Wasm plugin's path needs to end with `.wasm`.
- **Process plugins**: A process plugin's executable can be referenced by its path (ex. one built with Nix). See [Using a Process Plugin Executable](/config#using-a-process-plugin-executable).
- **Downloaded process plugins on NixOS**: Executables linked against glibc can't run on NixOS without [nix-ld](https://github.com/nix-community/nix-ld). When glibc's dynamic loader isn't at its standard path (or it's NixOS's stub), dprint uses a process plugin's statically linked musl build instead, if it has one. For a process plugin from `node_modules`, npm only installs the glibc build's package, so the musl build's package is downloaded from the npm registry when it's set up.

To only use what Nix provides, also set `DPRINT_AUTO_INSTALL=0` (see [Automatic Installation](#automatic-installation)).

## Automatic Installation

By default, dprint downloads and sets up any plugin in the configuration file that isn't in the cache yet and downloads any remote configuration file it extends. Set the `DPRINT_AUTO_INSTALL` environment variable to change this:

- `1` or `true` - Automatically install everything (default).
- A comma-separated list without spaces of what to automatically install (ex. `config,wasm`):
  - `wasm` - Wasm plugins, but not process plugins.
  - `config` - Remote configuration files in `extends` (a url or an `npm:` specifier with a version).
- `0`, `false`, or any other value - Don't automatically install anything.

When something isn't installed and can't be installed automatically, dprint errors. Install it explicitly by running `dprint install` (see [Installing Plugins via CLI](/config#installing-plugins-via-cli)):

```sh
export DPRINT_AUTO_INSTALL=0
dprint install
dprint fmt
```

This also applies to editors when the environment variable is set for them. It doesn't apply to the commands for changing the plugins to use (`dprint init`, `dprint add`, and `dprint config update`) or to a configuration file specified on the command line (ex. `dprint fmt --config https://example.com/dprint.json`), but it does to what that file extends.

Note: A process plugin that's already installed (ex. for another project) is still used, so this doesn't make it safe to run dprint with a configuration file you don't trust.

## Allowed Hosts

By default, the CLI downloads from any host. Set the `DPRINT_ALLOWED_HOSTS` environment variable to a comma-separated list of the only hosts to connect to:

```sh
export DPRINT_ALLOWED_HOSTS=registry.npmjs.org
```

Use a wildcard to allow the subdomains of a domain, which doesn't include the domain itself (ex. `*.example.com`), or any host (`*`).

This applies to every command and only allows `https`. When using a proxy, its host needs to be in the list as well. Editors also still ask before downloading from a domain that isn't an [automatic download domain](#automatic-download-domains-in-editors).

## Automatic Download Domains in Editors

Opening a project in an editor isn't the same as choosing to download what its configuration file says, and a download can send information to the domain it's from (ex. that the project was opened and from where). To limit that, editors only download plugins and the configuration files that a configuration file extends from these domains without asking you first: `registry.npmjs.org`, `plugins.dprint.dev`, `github.com`, and `*.githubusercontent.com`. This includes each redirect, and reading a file on another machine (ex. a UNC path on Windows) is asked about like a download. Editors also ask before downloading through a proxy that an `.npmrc` file other than your own `~/.npmrc` sets (ex. the project's). The CLI downloads from any domain because you ran it.

To automatically download from other domains (ex. a private npm registry), add them to `editor.autoDownloadDomains` in the [settings file](/global-config#settings-file). Use `*.example.com` for the subdomains of a domain:

```json
{
  "editor": {
    "autoDownloadDomains": ["npm.example.com"]
  }
}
```

A running editor uses the change without needing to restart it.

## Proxy

You may specify a proxy for dprint to use when downloading plugins or configuration files by setting the `HTTPS_PROXY`/`https_proxy` and `HTTP_PROXY`/`http_proxy` environment variables. `http://`, `https://`, and `socks` proxies are supported.

Additionally, the `NO_PROXY`/`no_proxy` environment variable can be set, which is a comma-separated list of hosts which should not use the proxy.

Requests to an npm registry for [npm plugins](/config#using-plugins-from-npm) use the proxy npm is configured with instead when there is one. See [Private npm registries](/config#private-npm-registries).

## TLS Certificates

dprint downloads plugins via HTTPS. In some cases you may wish to configure this. This is possible via the following environment variables:

- `DPRINT_CERT` - Load certificate authority from PEM encoded file.
- `DPRINT_TLS_CA_STORE` - Comma-separated list of order dependent certificate stores.
  - Possible values: `mozilla` and `system`
  - Defaults to `mozilla,system`

Requires dprint >= 0.46.0

### Unsafely ignoring certificates

You can unsafely ignore all or some TLS certificates via the `DPRINT_IGNORE_CERTS` environment variable:

- `DPRINT_IGNORE_CERTS=1` - Ignore all TLS certificates.
- `DPRINT_IGNORE_CERTS=dprint.dev,localhost,[::],127.0.0.1` - Ignore certs from the specified hosts.

This is very unsafe to do and not recommended. A warning will be displayed on first download when this is done.

## Hardening dprint

To lock down dprint so that it only downloads from npm and never downloads or sets up anything from a registry without you asking it to, set the following environment variables:

```sh
# only connect to the npm registry
export DPRINT_ALLOWED_HOSTS=registry.npmjs.org
# only download when explicitly asked to (ex. `dprint install`)
export DPRINT_AUTO_INSTALL=0
```

Set them for your whole user or machine rather than only in a shell, so that editors get them as well. When using a private registry, use its host instead of `registry.npmjs.org` (along with the host it serves tarballs from and the host of a [proxy](#proxy), if different). See [Allowed Hosts](#allowed-hosts) and [Automatic Installation](#automatic-installation).

In addition:

1. Only use plugins from npm, in one of these two ways:
   - Pin the version and checksum by adding them with `--checksum`. Plugins then need to be added by npm specifier because looking one up by name uses `plugins.dprint.dev`:

     ```sh
     dprint add --checksum npm:@dprint/typescript
     ```
   - Use specifiers without a version (ex. `npm:@dprint/typescript`), so they're resolved from `node_modules` and your package manager's lockfile is what pins them.
2. Pin remote configuration files in `extends` with a [checksum](/config#extending-with-a-checksum), but review them first because a checksum also trusts them to configure process plugins. Better yet, only extend local files.
3. Set `min-release-age` in your `~/.npmrc` to not add or update to npm versions that were only just published. A project's `.npmrc` takes precedence. See [Minimum Dependency Age](/config#minimum-dependency-age).

   ```
   min-release-age=3
   ```
4. Prefer Wasm plugins, because they run sandboxed and process plugins don't.
5. Leave `editor.allowProcessPlugins` in the [settings file](/global-config#settings-file) as `false` (the default), so editors ask before running process plugins, and don't add to `editor.autoDownloadDomains` unless necessary.
6. Don't set [`DPRINT_IGNORE_CERTS`](#unsafely-ignoring-certificates).

Then install the plugins explicitly:

```sh
dprint install
dprint check
```

Some things these settings don't do:

- They limit what dprint downloads, not what's already on the machine. Plugins in the cache are used regardless of where they were downloaded from, so run `dprint clear-cache` when first setting this up. Plugins that are local files or in `node_modules` can also be used.
- The allowed hosts are only for dprint's own requests. Process plugins and the commands they run (ex. with dprint-plugin-exec) can connect to any host.
- Anyone can publish to the public npm registry, so allowing it doesn't make every package on it safe. Use a private registry to limit which packages are available.
- They don't make it safe to run dprint with a configuration file you don't trust. Review changes to configuration files, `.npmrc` files, and lockfiles like you would code.

## Limiting Parallelism

By default, dprint only runs for a short period of time and so it will try to take advantage of as many CPU cores as it can. This might be an issue in some scenarios, and so you can limit the amount of parallelism by setting the `DPRINT_MAX_THREADS` environment variable in version 0.32 and up (ex. `DPRINT_MAX_THREADS=4`).

Separately, dprint reads directories on several threads when discovering files in order to better saturate the disk. This is I/O bound, so the number of read threads is independent of `DPRINT_MAX_THREADS`. You can override it with the `DPRINT_GLOB_READ_THREADS` environment variable (ex. `DPRINT_GLOB_READ_THREADS=8`), though the default is suitable for most setups.

Next step: [Configuration](/config)

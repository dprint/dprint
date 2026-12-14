# Creating a Process Plugin (Schema Version 5)

Process plugins are created (as opposed to the recommended Wasm plugins), when the language does not have good support for compiling to a single _.wasm_ file.

dprint version: 0.40+

## Rust - Using `dprint-core`

Implementing a Process plugin is easy if you're using Rust as there are several helpers in `dprint-core`.

1. Use the `process` feature from `dprint-core` in _Cargo.toml_:

   ```toml
   dprint-core = { version = "...", features = ["process"] }
   tokio = { version = "1", features = ["rt", "time"] }
   serde = { version = "1.0", features = ["derive"] }
   serde_json = { version = "1.0", features = ["preserve_order"] }
   ```

2. Create a `Configuration` struct somewhere in your project:

   ```rust
   use serde::Deserialize;
   use serde::Serialize;

   #[derive(Clone, Serialize, Deserialize)]
   #[serde(rename_all = "camelCase")]
   pub struct Configuration {
     // add configuration properties here...
     pub line_width: u32, // for example
   }
   ```

3. Implement `AsyncPluginHandler`

   ```rust
   use dprint_core::async_runtime::LocalBoxFuture;
   use dprint_core::async_runtime::async_trait;
   use dprint_core::configuration::ConfigKeyMap;
   use dprint_core::configuration::GlobalConfiguration;
   use dprint_core::configuration::get_unknown_property_diagnostics;
   use dprint_core::configuration::get_value;
   use dprint_core::plugins::AsyncPluginHandler;
   use dprint_core::plugins::FileMatchingInfo;
   use dprint_core::plugins::FormatRequest;
   use dprint_core::plugins::FormatResult;
   use dprint_core::plugins::HostFormatRequest;
   use dprint_core::plugins::PluginInfo;
   use dprint_core::plugins::PluginResolveConfigurationResult;
   use dprint_core::plugins::ProcessPluginInfo;

   use crate::configuration::Configuration; // import the Configuration from above

   pub struct MyPluginHandler;

   #[async_trait(?Send)]
   impl AsyncPluginHandler for MyPluginHandler {
     type Configuration = Configuration;

     fn plugin_info(&self) -> ProcessPluginInfo {
       // for config_schema_url and update_url, see schema.json and latest.json helpers at https://github.com/dprint/plugins
       let repo_name = "your-org/your-repo";
       ProcessPluginInfo {
         info: PluginInfo {
           name: env!("CARGO_PKG_NAME").to_string(),
           version: env!("CARGO_PKG_VERSION").to_string(),
           config_key: "keyGoesHere".to_string(),
           help_url: "".to_string(), // ex. https://dprint.dev/plugins/prettier
           // the schema url for your config file or "".to_string() if no config
           config_schema_url: format!("https://plugins.dprint.dev/{repo_name}/{}/schema.json", env!("CARGO_PKG_VERSION")),
           update_url: Some(format!("https://plugins.dprint.dev/{repo_name}/latest.json")),
           // whether `format` formats the request's range (see `PluginInfo::supports_range_formatting`)
           supports_range_formatting: false,
           // whether formatting your output again never changes it (see `PluginInfo::skip_stable_format`)
           skip_stable_format: false,
         },
         // whether another plugin may change your non-global config when formatting
         // with your plugin (see `ProcessPluginInfo::allow_plugin_override_config`)
         allow_plugin_override_config: false,
       }
     }

     fn license_text(&self) -> String {
       // include your license file somehow
       include_str!("../LICENSE").to_string()
     }

     async fn resolve_config(&self, config: ConfigKeyMap, global_config: GlobalConfiguration) -> PluginResolveConfigurationResult<Configuration> {
       // implement this... for example
       let mut config = config;
       let mut diagnostics = Vec::new();
       let line_width = get_value(&mut config, "lineWidth", global_config.line_width.unwrap_or(120), &mut diagnostics);

       diagnostics.extend(get_unknown_property_diagnostics(config));

       PluginResolveConfigurationResult {
         file_matching: FileMatchingInfo {
           file_extensions: vec!["txt_ps".to_string()],
           file_names: vec![],
           // set to true to format a matched file in addition to the plugin
           // that claims it, rather than claiming the file
           additive: false,
         },
         config: Configuration { line_width },
         diagnostics,
       }
     }

     async fn format(
       &self,
       request: FormatRequest<Self::Configuration>,
       mut format_with_host: impl FnMut(HostFormatRequest) -> LocalBoxFuture<'static, FormatResult> + 'static,
     ) -> FormatResult {
       // format here
       //
       // - make sure to check the range of the request!! If you can't handle
       //   range formatting, then return `Ok(None)` to signify no change.
       // - use `format_with_host(HostFormatRequest { .. }).await` to format with another plugin
       // - if you are doing a lot of synchronous work, you should format with
       //   a blocking task like so or else you will block the main thread:
       //
       //   dprint_core::async_runtime::spawn_blocking(move || {
       //     // format in here
       //   }).await.unwrap()
       //
       // return `Ok(Some(formatted_bytes))` when changed or `Ok(None)` when not
       Ok(None)
     }
   }
   ```

4. In your plugin's `main` function, parse out the `--parent-pid` argument and using that argument, start a thread that periodically checks for the existence of that process. When the process no longer exists, then it should exit the current process. This helps prevent a process from running without ever closing. Implementing this is easy with `dprint-core` as you just need to run the `start_parent_process_checker_task` function:

   <!-- dprint-ignore -->
   ```rust
   use dprint_core::plugins::FormatError;
   use dprint_core::plugins::process::get_parent_process_id_from_cli_args;
   use dprint_core::plugins::process::handle_process_stdio_messages;
   use dprint_core::plugins::process::start_parent_process_checker_task;

   fn main() -> Result<(), FormatError> {
     // NOTE: You MUST use a current thread runtime or else this will not work
     let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
     rt.block_on(async move {
       if let Some(parent_process_id) = get_parent_process_id_from_cli_args() {
         start_parent_process_checker_task(parent_process_id);
       }

       handle_process_stdio_messages(MyPluginHandler).await
     })
   }
   ```

   `handle_process_stdio_messages` then uses your plugin handler to read and write messages over stdin and stdout.

## Schema Version 5 Overview

Process plugins are expected to read and respond to messages on a single thread, then spawn formatting threads/tasks for doing concurrent formatting.

### Schema Version Establishment

To maintain compatibility with past dprint clients, an initial schema version establishment phase occurs that is the same as past schema versions.

1. An initial `0` (4 bytes) is sent asking for the schema version.
2. The plugin responds with `0` (4 bytes) for success, then `5` (4 bytes) for the schema version.

These are raw u32 values and not messages.

### Executing

The CLI starts the plugin with `--parent-pid <pid>`. The plugin should exit when that process no longer exists (see `start_parent_process_checker_task` above). When the CLI is setting up the plugin for the first time, it also provides `--init` and then only asks for the plugin info before shutting it down.

Anything the plugin writes to stderr is shown by the CLI as a warning. Stdout is reserved for messages.

### Messages

Messages are sent in both directions (CLI to plugin and plugin to CLI) in the following format:

```
<ID><KIND>[<BODY>]<SUCCESS_BYTES>
```

- `ID` - u32 - Identifier of the message. This should be an independently incrementing value on both the CLI and in the plugin.
- `KIND` - u32 - Kind of request
- `BODY` - Depends on the kind and may be optional
- `SUCCESS_BYTES` - 4 bytes (255, 255, 255, 255)

Notes:

- All u32 values are big-endian.
- A "content length" is a u32 byte length followed by that many bytes.
- Responses have their own new `ID`. The message id being responded to is the first u32 in the response body.

### Message Kinds

If a plugin encounters an unknown message kind, it should exit the process since the rest of the message can't be parsed.

#### `0` - Success Response (Plugin to CLI, CLI to Plugin)

Message body:

- u32 - Message id that succeeded.

Response: No response

#### `1` - Data Response (Plugin to CLI)

Message body:

- u32 - Message id that succeeded.
- u32 - Content length
- Content bytes

Response: No response

#### `2` - Error Response (Plugin to CLI, CLI to Plugin)

Message body:

- u32 - Message id of the message that failed.
- u32 - Error message byte length
- X bytes - Error message

Response: No response

#### `3` - Shut down the process (CLI to Plugin)

Causes the process to shut down gracefully.

Message body: None

Response: Success response, then shut down

#### `4` - Active (CLI to Plugin, Plugin to CLI)

Used to tell if the other is healthy and can respond to messages.

Response: Success message

#### `5` - Get Plugin Info (CLI to Plugin)

Message body: None

Response: Data message - JSON serialized plugin info (see `ProcessPluginInfo` in dprint-core for its properties)

#### `6` - Get License Text (CLI to Plugin)

Message body: None

Response: Data message

#### `7` - Register Configuration (CLI to Plugin)

Stores configuration in memory in the process plugin. The configuration is identified by the config id in the message body.

Message body:

- u32 - Config id
- u32 - Content length
- JSON serialized global configuration
- u32 - Content length
- JSON serialized plugin configuration

Response: Success message

#### `8` - Release Configuration (CLI to Plugin)

Releases configuration from memory in the process plugin.

Message body:

- u32 - Config id

Response: Success message

#### `9` - Get Configuration Diagnostics (CLI to Plugin)

Message body:

- u32 - Config id

Response: Data message - JSON serialized diagnostics

#### `10` - Get File Matching Information (CLI to Plugin)

Message body:

- u32 - Config id

Response: Data message - JSON serialized file extensions and file names supported by the plugin and configuration.

```json
{
  "fileExtensions": ["txt"],
  "fileNames": ["some_file_name"],
  "additive": false
}
```

File extensions should not have a leading period. Set `additive` to `true` to format a matched file in addition to the plugin that claims it, rather than claiming the file.

#### `11` - Get Resolved Configuration (CLI to Plugin)

Message body:

- u32 - Config id

Response: Data message - JSON serialized resolved config

#### `12` - Check Configuration Updates (CLI to Plugin)

Message body:

- u32 - Content length
- JSON serialized object with the plugin's configuration and the plugin version being upgraded from (`oldVersion` is not set by dprint < 0.47):

```json
{
  "oldVersion": "0.1.0",
  "config": {
    "lineWidth": 80
  }
}
```

Response: Data message - JSON serialized object with a `changes` property that contains an array of changes. Path items are property names or array indexes.

Example:

```json
{
  "changes": [{
    "path": ["oldSetting"],
    "kind": "Remove"
  }, {
    "path": ["lineWidth"],
    "kind": "Set",
    "value": 120
  }, {
    "path": ["values"],
    "kind": "Add",
    "value": "new value"
  }, {
    "path": ["values"],
    "kind": "Add",
    "value": [
      "some",
      "array",
      {
        "with a": "nested object"
      }
    ]
  }]
}
```

The CLI will automatically update the appropriate dprint.json file with the new configuration based on these changes.

#### `13` - Format Text (CLI to Plugin)

Message body:

- u32 - File path content length
- File path
- u32 - Start byte index to format
- u32 - End byte index to format
- u32 - Configuration identifier
- u32 - Override configuration length
- JSON override configuration
- u32 - File text content length
- File text

A start of `0` and an end of the file text length means to format the whole file.

Response: Format text response or Error response

#### `14` - Format Text Response (Plugin to CLI, CLI to Plugin)

Message body:

- u32 - Message id being responded to.
- u32 - Response Kind
  - `0` - No Change
  - `1` - Change
    - u32 - Content length of the changed text
    - Formatted file text

Response: None

#### `15` - Cancel Format (CLI to Plugin or Plugin to CLI)

Message body:

- u32 - Message id of the format to cancel

Response: No response should be given. Cancellation is not guaranteed to happen and
the CLI or plugin may still respond with a given request.

#### `16` - Host Format (Plugin to CLI)

Message body:

- u32 - Message id of the original format request
- u32 - Size of the file path
- File path
- u32 - Start byte index to format
- u32 - End byte index to format
- u32 - Size of the override configuration
- JSON serialized override configuration
- u32 - Size of the file text
- File text.

Response: Format Text Response or Error response

### Creating a `plugin.json` file

See https://github.com/dprint/automation#creating-a-process-plugin-file

Process plugins must be referenced with a checksum in the configuration file (ex. `https://example.com/plugin.json@<sha256-checksum>`).

#### Platform-independent plugins

A plugin that runs the same way on every platform (ex. a script run by an interpreter that's already installed) can provide a single `any` entry instead of one for each platform. It's used when no other entry matches the current platform, including dprint's fallbacks (ex. the x86_64 entry on aarch64).

By default, dprint runs the executable with the plugin's name in the zip file (`<name>` or `<name>.exe` on Windows). To run something else, provide a `command`:

```json
{
  "schemaVersion": 2,
  "kind": "process",
  "name": "my-plugin",
  "version": "0.1.0",
  "any": {
    "reference": "https://example.com/my-plugin-0.1.0.zip",
    "checksum": "<sha256-checksum>",
    "command": ["node", "./main.mjs"]
  }
}
```

The first item in the command is the executable to run and the rest are its arguments, which go before the arguments dprint provides (ex. `--parent-pid <pid>`). Items that start with `./` are paths in the extracted zip file, which must exist and can't be outside of it. The executable is either one of those or a name that's looked up on the path (ex. `node`). On Windows, that needs to be an `.exe` (ex. `node` works, but not `npx`, which is `npx.cmd`). A `command` may be provided in any entry, but only for a zip file.

The plugin is started in the directory of the extracted zip file rather than where dprint runs, so relative paths in the arguments are in the zip file (ex. `["node", "dist/main.mjs"]`) and what it runs doesn't depend on the files where dprint runs (ex. an interpreter's configuration file). The file paths it gets are usually absolute, but may be relative to where dprint runs (ex. `dprint fmt --stdin file.ts`), so don't read files with them unless absolute. Note that an executable on the path, like an interpreter, isn't covered by the checksums of the plugin.

#### Wasm plugin fallback

An entry may reference a Wasm plugin (a `.wasm` file) instead of a zip file, which dprint then sets up and runs as a Wasm plugin. This lets a plugin provide native executables for the platforms it's built for and a Wasm build for every other one:

```json
{
  "schemaVersion": 2,
  "kind": "process",
  "name": "my-plugin",
  "version": "0.1.0",
  "linux-x86_64": {
    "reference": "https://example.com/my-plugin-linux-x86_64.zip",
    "checksum": "<sha256-checksum>"
  },
  "windows-x86_64": {
    "reference": "https://example.com/my-plugin-windows-x86_64.zip",
    "checksum": "<sha256-checksum>"
  },
  "any": {
    "reference": "https://example.com/my-plugin.wasm",
    "checksum": "<sha256-checksum>"
  }
}
```

In a `plugin.json` that's published in an npm package, the Wasm file may be in the package (ex. `"./plugin.wasm"`) or in another npm package like the per-platform executables (ex. `"npm:@example/plugin-wasm@0.1.0/plugin.wasm"`, where the checksum is the one of that package's tarball). A Wasm fallback is optional.

The Wasm file needs a checksum like a zip file and its entry can't have a `command`. The plugin is still referenced in the configuration file as a process plugin (with a checksum), since what it runs depends on the platform.

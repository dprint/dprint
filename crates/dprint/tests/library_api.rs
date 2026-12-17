#![allow(clippy::disallowed_methods)]

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use dprint::AsyncDprint;
use dprint::CheckOptions;
use dprint::ConfigDiscovery;
use dprint::CustomPlugin;
use dprint::DiffFormat;
use dprint::Dprint;
use dprint::DprintErrorKind;
use dprint::FilePatterns;
use dprint::FormatOptions;
use dprint::FormatTextOptions;
use dprint::FormatTextResult;
use dprint::InstallPluginsOptions;
use dprint::LineRange;
use dprint::LogLevel;
use dprint::OutputFilePathsOptions;
use dprint::OutputFormatTimesOptions;
use dprint::OutputResolvedConfigOptions;
use dprint::OutputSink;
use dprint::dprint_core::async_runtime::LocalBoxFuture;
use dprint::dprint_core::async_runtime::async_trait;
use dprint::dprint_core::configuration::ConfigKeyMap;
use dprint::dprint_core::configuration::ConfigKeyValue;
use dprint::dprint_core::configuration::GlobalConfiguration;
use dprint::dprint_core::plugins::AsyncPluginHandler;
use dprint::dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint::dprint_core::plugins::ConfigChange;
use dprint::dprint_core::plugins::FileMatchingInfo;
use dprint::dprint_core::plugins::FormatError;
use dprint::dprint_core::plugins::FormatRequest;
use dprint::dprint_core::plugins::FormatResult;
use dprint::dprint_core::plugins::HostFormatRequest;
use dprint::dprint_core::plugins::PluginInfo;
use dprint::dprint_core::plugins::PluginResolveConfigurationResult;
use dprint::dprint_core::plugins::ProcessPluginInfo;
use dprint::dprint_core::plugins::SyncFormatRequest;
use dprint::dprint_core::plugins::SyncHostFormatRequest;
use dprint::dprint_core::plugins::SyncPluginHandler;
use parking_lot::Mutex;
use serde::Serialize;

fn test_wasm_bytes() -> Vec<u8> {
  let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-plugin/test_plugin.wasm");
  std::fs::read(path).unwrap()
}

#[derive(Clone, Serialize)]
struct UpperConfig {
  suffix: String,
}

#[derive(Default)]
struct UpperSyncHandler;

impl SyncPluginHandler<UpperConfig> for UpperSyncHandler {
  fn resolve_config(&mut self, config: ConfigKeyMap, _global_config: &GlobalConfiguration) -> PluginResolveConfigurationResult<UpperConfig> {
    let suffix = config
      .get("suffix")
      .and_then(|v| match v {
        ConfigKeyValue::String(s) => Some(s.clone()),
        _ => None,
      })
      .unwrap_or_default();
    PluginResolveConfigurationResult {
      file_matching: FileMatchingInfo {
        file_extensions: vec!["upper".to_string()],
        file_names: Vec::new(),
        additive: false,
      },
      diagnostics: Vec::new(),
      config: UpperConfig { suffix },
    }
  }

  fn plugin_info(&mut self) -> PluginInfo {
    PluginInfo {
      name: "upper-sync".to_string(),
      version: "1.0.0".to_string(),
      config_key: "upper".to_string(),
      help_url: "https://example.com/upper".to_string(),
      config_schema_url: "".to_string(),
      update_url: None,
      supports_range_formatting: true,
      skip_stable_format: true,
    }
  }

  fn license_text(&mut self) -> String {
    "MIT License (upper-sync)".to_string()
  }

  fn check_config_updates(&self, _message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, FormatError> {
    Ok(Vec::new())
  }

  fn format(&mut self, request: SyncFormatRequest<UpperConfig>, mut format_with_host: impl FnMut(SyncHostFormatRequest) -> FormatResult) -> FormatResult {
    let text = String::from_utf8(request.file_bytes)?;
    if let Some(embedded) = text.strip_prefix("embed:") {
      let formatted = format_with_host(SyncHostFormatRequest {
        file_path: Path::new("embedded.txt"),
        file_bytes: embedded.as_bytes(),
        range: None,
        override_config: &ConfigKeyMap::new(),
      })?;
      let body = match formatted {
        Some(bytes) => String::from_utf8(bytes)?,
        None => embedded.to_string(),
      };
      let out = format!("embed:{}", body);
      return Ok((out != text).then(|| out.into_bytes()));
    }
    let mut out = text.to_ascii_uppercase();
    if !request.config.suffix.is_empty() && !out.ends_with(&request.config.suffix) {
      out.push_str(&request.config.suffix);
    }
    Ok((out != text).then(|| out.into_bytes()))
  }
}

#[derive(Clone, Serialize)]
struct TrimAsyncConfig {
  newline: bool,
}

struct TrimAsyncHandler;

#[async_trait(?Send)]
impl AsyncPluginHandler for TrimAsyncHandler {
  type Configuration = TrimAsyncConfig;

  fn plugin_info(&self) -> ProcessPluginInfo {
    ProcessPluginInfo {
      info: PluginInfo {
        name: "trim-async".to_string(),
        version: "0.2.0".to_string(),
        config_key: "trim".to_string(),
        help_url: "https://example.com/trim".to_string(),
        config_schema_url: "".to_string(),
        update_url: None,
        supports_range_formatting: false,
        skip_stable_format: true,
      },
      allow_plugin_override_config: true,
    }
  }

  fn license_text(&self) -> String {
    "MIT License (trim-async)".to_string()
  }

  async fn resolve_config(&self, config: ConfigKeyMap, _global_config: GlobalConfiguration) -> PluginResolveConfigurationResult<Self::Configuration> {
    let newline = config
      .get("newline")
      .and_then(|v| match v {
        ConfigKeyValue::Bool(b) => Some(*b),
        _ => None,
      })
      .unwrap_or(true);
    PluginResolveConfigurationResult {
      file_matching: FileMatchingInfo {
        file_extensions: vec!["trim".to_string()],
        file_names: Vec::new(),
        additive: false,
      },
      diagnostics: Vec::new(),
      config: TrimAsyncConfig { newline },
    }
  }

  async fn format(
    &self,
    request: FormatRequest<Self::Configuration>,
    mut format_with_host: impl FnMut(HostFormatRequest) -> LocalBoxFuture<'static, FormatResult> + 'static,
  ) -> FormatResult {
    let text = String::from_utf8(request.file_bytes)?;
    if let Some(embedded) = text.strip_prefix("host:") {
      let formatted = format_with_host(HostFormatRequest {
        file_path: PathBuf::from("inner.upper"),
        file_bytes: embedded.as_bytes().to_vec(),
        range: None,
        override_config: ConfigKeyMap::new(),
        token: request.token.clone(),
      })
      .await?;
      let body = match formatted {
        Some(bytes) => String::from_utf8(bytes)?,
        None => embedded.to_string(),
      };
      let out = format!("host:{}", body);
      return Ok((out != text).then(|| out.into_bytes()));
    }
    let mut out = text.trim().to_string();
    if request.config.newline {
      out.push('\n');
    }
    Ok((out != text).then(|| out.into_bytes()))
  }
}

#[test]
fn formats_checks_and_inspects_with_local_wasm_plugin() {
  let temp_dir = tempfile::tempdir().unwrap();
  let cwd = temp_dir.path().join("project");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd).unwrap();
  std::fs::write(cwd.join("plugin.wasm"), test_wasm_bytes()).unwrap();
  std::fs::write(
    cwd.join("dprint.json"),
    r#"{ "plugins": ["./plugin.wasm"], "test-plugin": { "ending": "formatted_custom" }, "incremental": false }"#,
  )
  .unwrap();
  std::fs::write(cwd.join("a.txt"), "hello").unwrap();
  std::fs::write(cwd.join("b.txt"), "world_formatted_custom").unwrap();

  let dprint = Dprint::builder().cwd(&cwd).cache_dir(&cache_dir).build().unwrap();

  // output_file_paths
  let paths = dprint.output_file_paths(OutputFilePathsOptions::default()).unwrap();
  assert_eq!(paths.len(), 2);

  // output_resolved_config
  let resolved = dprint.output_resolved_config(OutputResolvedConfigOptions::default()).unwrap();
  let values = resolved.to_json_values().unwrap();
  assert_eq!(values["test-plugin"]["ending"], "formatted_custom");

  // incremental_state
  let state = dprint.incremental_state().unwrap();
  assert_eq!(state.configs.len(), 1);
  assert_eq!(state.configs[0].plugins[0].name, "test-plugin");

  // licenses
  let licenses = dprint.licenses().unwrap();
  assert!(!licenses.dprint_license.is_empty());
  assert_eq!(licenses.plugins.len(), 1);
  assert_eq!(licenses.plugins[0].name, "test-plugin");

  // editor_info
  let editor_info = dprint.editor_info().unwrap();
  assert_eq!(editor_info.schema_version, 5);
  assert_eq!(editor_info.plugins.len(), 1);
  assert_eq!(editor_info.plugins[0].name, "test-plugin");

  // install_plugins
  let install_summary = dprint.install_plugins(InstallPluginsOptions::default()).unwrap();
  assert_eq!(install_summary.plugins.len(), 1);
  assert_eq!(install_summary.plugins[0].name, "test-plugin");

  // output_format_times
  let times = dprint.output_format_times(OutputFormatTimesOptions::default()).unwrap();
  assert_eq!(times.len(), 2);

  // check before formatting
  let callback_count = Arc::new(AtomicUsize::new(0));
  let check_summary = dprint
    .check(CheckOptions {
      on_file: Some({
        let callback_count = callback_count.clone();
        Arc::new(move |_| {
          callback_count.fetch_add(1, Ordering::Relaxed);
        })
      }),
      ..Default::default()
    })
    .unwrap();
  assert!(!check_summary.is_formatted());
  assert_eq!(check_summary.unformatted_count, 1);
  assert_eq!(callback_count.load(Ordering::Relaxed), 1);
  let diff = check_summary.unformatted_files[0].diff(DiffFormat::Unified, Some(&cwd)).unwrap();
  assert!(diff.contains("a/a.txt"));
  assert!(diff.contains("hello_formatted_custom"));

  // format on disk
  let fmt_summary = dprint
    .format(FormatOptions {
      collect_diffs: true,
      ..Default::default()
    })
    .unwrap();
  assert_eq!(fmt_summary.formatted_count, 1);
  assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "hello_formatted_custom");
  assert!(fmt_summary.formatted_files[0].diff(DiffFormat::Pretty, None).is_some());

  // check after formatting
  let check_after = dprint.check(CheckOptions::default()).unwrap();
  assert!(check_after.is_formatted());

  // format_text
  let text_res = dprint.format_text(FormatTextOptions::from_str("inline.txt", "abc")).unwrap();
  assert_eq!(text_res.into_string("abc".to_string()).unwrap(), "abc_formatted_custom");

  // format_text unchanged
  let unchanged = dprint.format_text(FormatTextOptions::from_str("inline.txt", "abc_formatted_custom")).unwrap();
  assert_eq!(unchanged, FormatTextResult::Unchanged);

  // clear_cache
  let expected_cache = dunce::canonicalize(&cache_dir).unwrap();
  let deleted_cache = dprint.clear_cache().unwrap();
  assert_eq!(deleted_cache, expected_cache);
  assert!(!cache_dir.exists());
}

#[test]
fn bundles_wasm_bytes_registered_for_remote_url_without_network() {
  let temp_dir = tempfile::tempdir().unwrap();
  let cwd = temp_dir.path().join("project");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd).unwrap();
  // points to an unreachable URL that would fail if the network were ever touched
  std::fs::write(
    cwd.join("dprint.json"),
    r#"{ "plugins": ["https://nonexistent.invalid/bundled-test-plugin.wasm"], "test-plugin": { "ending": "offline" }, "incremental": false }"#,
  )
  .unwrap();
  std::fs::write(cwd.join("sample.txt"), "data").unwrap();

  let dprint = Dprint::builder()
    .cwd(&cwd)
    .cache_dir(&cache_dir)
    .register_plugin(
      "https://nonexistent.invalid/bundled-test-plugin.wasm",
      CustomPlugin::from_wasm_bytes(test_wasm_bytes()),
    )
    .build()
    .unwrap();

  let summary = dprint.format(FormatOptions::default()).unwrap();
  assert_eq!(summary.formatted_count, 1);
  assert_eq!(std::fs::read_to_string(cwd.join("sample.txt")).unwrap(), "data_offline");
}

#[test]
fn overrides_config_plugins_with_bundled_wasm_and_keeps_config_settings() {
  let temp_dir = tempfile::tempdir().unwrap();
  let cwd = temp_dir.path().join("project");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd).unwrap();
  std::fs::write(
    cwd.join("dprint.json"),
    r#"{
      "plugins": ["https://nonexistent.invalid/any-version.wasm"],
      "test-plugin": { "ending": "from_config" },
      "excludes": ["ignored.txt"],
      "incremental": false
    }"#,
  )
  .unwrap();
  std::fs::write(cwd.join("keep.txt"), "one").unwrap();
  std::fs::write(cwd.join("ignored.txt"), "two").unwrap();

  let dprint = Dprint::builder()
    .cwd(&cwd)
    .cache_dir(&cache_dir)
    .override_plugins([CustomPlugin::from_wasm_bytes(test_wasm_bytes())])
    .build()
    .unwrap();

  let summary = dprint.format(FormatOptions::default()).unwrap();
  assert_eq!(summary.formatted_count, 1);
  assert_eq!(std::fs::read_to_string(cwd.join("keep.txt")).unwrap(), "one_from_config");
  assert_eq!(std::fs::read_to_string(cwd.join("ignored.txt")).unwrap(), "two");

  // absolute path respects exclusion rules in format_text
  let ignored_res = dprint.format_text(FormatTextOptions::from_str(cwd.join("ignored.txt"), "two")).unwrap();
  assert_eq!(ignored_res, FormatTextResult::Ignored);
}

#[test]
fn runs_in_process_sync_and_async_rust_plugins_with_host_formatting() {
  let temp_dir = tempfile::tempdir().unwrap();
  let cwd = temp_dir.path().join("project");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd).unwrap();
  std::fs::write(
    cwd.join("dprint.json"),
    r#"{ "upper": { "suffix": "!" }, "trim": { "newline": true }, "incremental": false }"#,
  )
  .unwrap();
  std::fs::write(cwd.join("a.upper"), "hello").unwrap();
  std::fs::write(cwd.join("b.upper"), "embed:snippet").unwrap();
  std::fs::write(cwd.join("c.trim"), "  spaced  ").unwrap();
  std::fs::write(cwd.join("d.trim"), "host:nested").unwrap();

  let dprint = Dprint::builder()
    .cwd(&cwd)
    .cache_dir(&cache_dir)
    .add_plugin(CustomPlugin::from_sync_handler_factory(UpperSyncHandler::default))
    .add_plugin(CustomPlugin::from_async_handler(TrimAsyncHandler))
    .add_plugin(CustomPlugin::from_wasm_bytes(test_wasm_bytes()))
    .build()
    .unwrap();

  let resolved = dprint.output_resolved_config(OutputResolvedConfigOptions::default()).unwrap();
  let values = resolved.to_json_values().unwrap();
  assert_eq!(values["upper"]["suffix"], "!");
  assert_eq!(values["trim"]["newline"], true);

  let summary = dprint.format(FormatOptions::default()).unwrap();
  assert_eq!(summary.formatted_count, 4);
  assert_eq!(std::fs::read_to_string(cwd.join("a.upper")).unwrap(), "HELLO!");
  // SyncPluginHandler -> host format -> bundled WASM plugin
  assert_eq!(std::fs::read_to_string(cwd.join("b.upper")).unwrap(), "embed:snippet_formatted");
  assert_eq!(std::fs::read_to_string(cwd.join("c.trim")).unwrap(), "spaced\n");
  // AsyncPluginHandler -> host format -> SyncPluginHandler
  assert_eq!(std::fs::read_to_string(cwd.join("d.trim")).unwrap(), "host:NESTED!");

  // shutdown and verify client stays usable afterwards
  dprint.shutdown();
  let res = dprint.format_text(FormatTextOptions::from_str("test.upper", "again")).unwrap();
  assert_eq!(res.into_string("again".to_string()).unwrap(), "AGAIN!");
}

#[test]
fn formats_without_any_config_file_using_direct_sync_handler() {
  let temp_dir = tempfile::tempdir().unwrap();
  let cwd = temp_dir.path().join("empty_project");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd).unwrap();

  let dprint = Dprint::builder()
    .cwd(&cwd)
    .cache_dir(&cache_dir)
    .config_discovery(ConfigDiscovery::Disabled)
    .add_plugin(CustomPlugin::from_sync_handler(UpperSyncHandler))
    .build()
    .unwrap();

  let mut opts = FormatTextOptions::from_str("example.upper", "hello");
  opts.override_config.insert("suffix".to_string(), ConfigKeyValue::from_str("?"));
  let res = dprint.format_text(opts).unwrap();
  assert_eq!(res.into_string("hello".to_string()).unwrap(), "HELLO?");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_dprint_is_send_and_supports_concurrent_tasks_and_multiple_cwds() {
  let temp_dir = tempfile::tempdir().unwrap();
  let cwd1 = temp_dir.path().join("repo1");
  let cwd2 = temp_dir.path().join("repo2");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd1).unwrap();
  std::fs::create_dir_all(&cwd2).unwrap();
  std::fs::write(cwd1.join("dprint.json"), r#"{ "upper": { "suffix": "_1" }, "incremental": false }"#).unwrap();
  std::fs::write(cwd2.join("dprint.json"), r#"{ "upper": { "suffix": "_2" }, "incremental": false }"#).unwrap();

  let client1 = AsyncDprint::builder()
    .cwd(&cwd1)
    .cache_dir(&cache_dir)
    .add_plugin(CustomPlugin::from_sync_handler_factory(UpperSyncHandler::default))
    .build_async()
    .unwrap();
  let client2 = AsyncDprint::builder()
    .cwd(&cwd2)
    .cache_dir(&cache_dir)
    .add_plugin(CustomPlugin::from_sync_handler_factory(UpperSyncHandler::default))
    .build_async()
    .unwrap();

  // spawning onto tokio's multi-threaded runtime verifies Send + 'static
  let h1 = tokio::spawn({
    let client1 = client1.clone();
    async move { client1.format_text(FormatTextOptions::from_str("x.upper", "alpha")).await.unwrap() }
  });
  let h2 = tokio::spawn({
    let client2 = client2.clone();
    async move { client2.format_text(FormatTextOptions::from_str("y.upper", "beta")).await.unwrap() }
  });

  let (r1, r2) = tokio::join!(h1, h2);
  assert_eq!(r1.unwrap().into_string(String::new()).unwrap(), "ALPHA_1");
  assert_eq!(r2.unwrap().into_string(String::new()).unwrap(), "BETA_2");

  client1.shutdown().await;
  client2.shutdown().await;
}

#[test]
fn reports_structured_error_kinds_and_routes_logs_to_output_sink() {
  struct CaptureSink(Mutex<Vec<(LogLevel, String)>>);
  impl OutputSink for CaptureSink {
    fn log(&self, level: LogLevel, text: &str) {
      self.0.lock().push((level, text.to_string()));
    }
    fn start_progress(&self, _id: usize, _title: &str, _total_size: usize) {}
    fn update_progress(&self, _id: usize, _position: usize, _total_size: usize) {}
    fn finish_progress(&self, _id: usize) {}
  }

  let temp_dir = tempfile::tempdir().unwrap();
  let cwd = temp_dir.path().join("project");
  let cache_dir = temp_dir.path().join("cache");
  std::fs::create_dir_all(&cwd).unwrap();

  let sink = Arc::new(CaptureSink(Mutex::new(Vec::new())));
  let dprint = Dprint::builder()
    .cwd(&cwd)
    .cache_dir(&cache_dir)
    .config_discovery(ConfigDiscovery::Disabled)
    .log_level(LogLevel::Debug)
    .output_sink(sink.clone())
    .add_plugin(CustomPlugin::from_sync_handler(UpperSyncHandler))
    .build()
    .unwrap();

  // no matching files -> NoFilesFound (exit code 14)
  let err = dprint
    .check(CheckOptions {
      patterns: FilePatterns {
        include_patterns: Some(vec!["*.upper".to_string()]),
        ..Default::default()
      },
      ..Default::default()
    })
    .unwrap_err();
  assert_eq!(err.kind(), DprintErrorKind::NoFilesFound);
  assert_eq!(err.exit_code(), 14);
  assert!(!sink.0.lock().is_empty());

  // line_ranges option validation on format_text
  let mut text_opts = FormatTextOptions::from_str("range.upper", "one\ntwo\n");
  text_opts.line_ranges = vec![LineRange::new(1, 1).unwrap()];
  let range_res = dprint.format_text(text_opts).unwrap();
  assert!(range_res.is_changed());
}

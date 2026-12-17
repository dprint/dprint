use std::ffi::OsString;

use thiserror::Error;

use crate::env_settings::EnvSetting;
use crate::plugins::PluginSourceReference;
use crate::utils::PluginKind;

pub const AUTO_INSTALL_ENV_VAR_NAME: &str = "DPRINT_AUTO_INSTALL";

/// What may be installed without the user explicitly choosing to (ex. running
/// `dprint install`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoInstall {
  pub plugins: AutoInstallPlugins,
  /// Whether remote configuration files may be downloaded (ex. in `extends`).
  pub config_files: bool,
}

impl AutoInstall {
  pub const ALL: AutoInstall = AutoInstall {
    plugins: AutoInstallPlugins::Always,
    config_files: true,
  };
  pub const NONE: AutoInstall = AutoInstall {
    plugins: AutoInstallPlugins::Never,
    config_files: false,
  };

  /// Parses the value of the `DPRINT_AUTO_INSTALL` environment variable.
  ///
  /// IMPORTANT: What's not known allows nothing (ex. a typo, or a value of a
  /// newer version of dprint) so that it doesn't install what the user was trying
  /// to prevent.
  pub fn parse_env_var(value: Option<OsString>) -> EnvSetting<Self> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
      return EnvSetting::new(AutoInstall::ALL);
    };
    let value = value.to_string_lossy();
    match value.as_ref() {
      "1" | "true" => EnvSetting::new(AutoInstall::ALL),
      "0" | "false" => EnvSetting::new(AutoInstall::NONE),
      list => {
        let mut result = AutoInstall::NONE;
        let mut warnings = Vec::new();
        for item in list.split(',') {
          if item.eq_ignore_ascii_case("wasm") {
            result.plugins = AutoInstallPlugins::Wasm;
          } else if item.eq_ignore_ascii_case("config") {
            result.config_files = true;
          } else {
            warnings.push(format!(
              "Ignoring unknown value \"{}\" in {}. Expected \"1\", \"0\", or a comma-separated list of \"wasm\" and \"config\" without spaces.",
              item, AUTO_INSTALL_ENV_VAR_NAME,
            ));
          }
        }
        EnvSetting::with_warnings(result, warnings)
      }
    }
  }
}

/// The plugins that may be installed automatically (see `AutoInstall`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoInstallPlugins {
  #[default]
  Always,
  /// Only Wasm plugins, which run sandboxed.
  Wasm,
  Never,
}

impl AutoInstallPlugins {
  /// Whether the plugin may be set up when it's not in the cache.
  ///
  /// A Wasm plugin that's a file is always allowed because it only needs to be
  /// compiled. That's not the case for a process plugin, because setting one up
  /// runs it and may download its executable, unless it's resolved from
  /// node_modules, where the user installed it. What it runs might not be in
  /// node_modules, so `allows_download` is checked before downloading that.
  pub fn allows(&self, plugin_reference: &PluginSourceReference) -> bool {
    if plugin_reference.is_from_node_modules() {
      return true;
    }
    match plugin_reference.plugin_kind() {
      Some(kind) => self.allows_download(kind) || (kind == PluginKind::Wasm && !plugin_reference.is_downloaded()),
      None => *self == AutoInstallPlugins::Always,
    }
  }

  /// Whether a plugin of this kind may be downloaded.
  pub fn allows_download(&self, kind: PluginKind) -> bool {
    match self {
      AutoInstallPlugins::Always => true,
      AutoInstallPlugins::Wasm => kind == PluginKind::Wasm,
      AutoInstallPlugins::Never => false,
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AutoInstallError {
  #[error("The plugin is not installed and {AUTO_INSTALL_ENV_VAR_NAME} prevents installing it automatically. Run `dprint install` to install it.")]
  PluginNotInstalled,
  #[error(
    "The configuration file {specifier} is not installed and {AUTO_INSTALL_ENV_VAR_NAME} prevents downloading it automatically. Run `dprint install` to install it."
  )]
  ConfigFileNotInstalled { specifier: String },
  #[error(
    "Cannot reload the configuration file {specifier} because {AUTO_INSTALL_ENV_VAR_NAME} prevents downloading it automatically. Run `dprint install --reload` to reload it."
  )]
  ConfigFileReload { specifier: String },
}

pub fn not_installed_error() -> AutoInstallError {
  AutoInstallError::PluginNotInstalled
}

pub fn config_file_not_installed_error(specifier: &str) -> AutoInstallError {
  AutoInstallError::ConfigFileNotInstalled {
    specifier: specifier.to_string(),
  }
}

pub fn config_file_reload_error(specifier: &str) -> AutoInstallError {
  AutoInstallError::ConfigFileReload {
    specifier: specifier.to_string(),
  }
}

#[cfg(all(test, feature = "cli"))]
mod test {
  use crate::utils::Downloader;
  use std::path::PathBuf;

  use pretty_assertions::assert_eq;
  use sys_traits::FsDirEntry;
  use sys_traits::FsReadDir;

  use super::AUTO_INSTALL_ENV_VAR_NAME as ENV_VAR;
  use super::*;
  use crate::environment::Environment;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::plugins::PluginResolverOptions;
  use crate::test_helpers::TestProcessPluginFile;
  use crate::test_helpers::create_test_npm_tarball;
  use crate::test_helpers::get_singular_formatted_text;
  use crate::test_helpers::run_test_cli;

  const WASM_URL: &str = "https://plugins.dprint.dev/test-plugin.wasm";
  const OLD_WASM_URL: &str = "https://plugins.dprint.dev/test-plugin-0.1.0.wasm";
  const PROCESS_URL: &str = "https://plugins.dprint.dev/test-process.json";
  const PROCESS_ZIP_URL: &str = "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip";
  const LATEST_URL: &str = "https://plugins.dprint.dev/dprint/test-plugin/latest.json";

  #[test]
  fn should_parse_env_var() {
    let environment = TestEnvironment::new();
    let auto_install = |plugins: AutoInstallPlugins, config_files: bool| AutoInstall { plugins, config_files };
    let only_wasm = auto_install(AutoInstallPlugins::Wasm, false);
    let only_config = auto_install(AutoInstallPlugins::Never, true);
    let wasm_and_config = auto_install(AutoInstallPlugins::Wasm, true);
    for (value, expected, unknown_values) in [
      (None, AutoInstall::ALL, vec![]),
      (Some(""), AutoInstall::ALL, vec![]),
      (Some("1"), AutoInstall::ALL, vec![]),
      (Some("true"), AutoInstall::ALL, vec![]),
      (Some("0"), AutoInstall::NONE, vec![]),
      (Some("false"), AutoInstall::NONE, vec![]),
      (Some("wasm"), only_wasm, vec![]),
      (Some("WASM"), only_wasm, vec![]),
      (Some("Wasm"), only_wasm, vec![]),
      (Some("config"), only_config, vec![]),
      (Some("Config"), only_config, vec![]),
      (Some("config,wasm"), wasm_and_config, vec![]),
      (Some("WASM,CONFIG"), wasm_and_config, vec![]),
      (Some("wasm,wasm"), only_wasm, vec![]),
      // strict about what enables it
      (Some("TRUE"), AutoInstall::NONE, vec!["TRUE"]),
      (Some(" 1"), AutoInstall::NONE, vec![" 1"]),
      (Some("wasm "), AutoInstall::NONE, vec!["wasm "]),
      (Some(" "), AutoInstall::NONE, vec![" "]),
      (Some("yes"), AutoInstall::NONE, vec!["yes"]),
      (Some("process"), AutoInstall::NONE, vec!["process"]),
      (Some("a,b"), AutoInstall::NONE, vec!["a", "b"]),
      (Some(","), AutoInstall::NONE, vec!["", ""]),
      // what's known in a list is still used
      (Some("wasm,"), only_wasm, vec![""]),
      (Some("wasm, config"), only_wasm, vec![" config"]),
      (Some("confg,wasm"), only_wasm, vec!["confg"]),
      (Some("wasm,confg,config"), wasm_and_config, vec!["confg"]),
      // these aren't part of a list
      (Some("0,wasm"), only_wasm, vec!["0"]),
      (Some("1,wasm"), only_wasm, vec!["1"]),
      (Some("true,config"), only_config, vec!["true"]),
    ] {
      environment.set_env_var(ENV_VAR, value);
      let setting = &crate::env_settings::EnvSettings::for_testing(&environment).auto_install;
      assert_eq!(setting.value, expected, "{:?}", value);
      setting.log_warnings(&environment);
      assert_eq!(
        environment.take_stderr_messages(),
        unknown_values.into_iter().map(unknown_value_message).collect::<Vec<_>>(),
        "{:?}",
        value
      );
    }
  }

  #[test]
  fn should_warn_once_about_unknown_values() {
    let environment = with_uninstalled_plugin_environment();
    environment.mk_dir_all("/sub").unwrap();
    environment
      .write_file("/sub/dprint.json", &format!(r#"{{ "plugins": ["{}"] }}"#, WASM_URL))
      .unwrap();
    environment.write_file("/sub/file.txt", "text").unwrap();
    environment.set_env_var(ENV_VAR, Some("wasm, config"));
    // not for what doesn't use it
    for args in [vec!["--version"], vec!["completions", "bash"], vec!["clear-cache"], vec!["install"]] {
      run_test_cli(args, &environment).unwrap();
      assert!(!environment.take_stderr_messages().contains(&unknown_value_message(" config")));
      environment.clear_logs();
    }
    for args in [
      vec!["fmt"],
      vec!["check"],
      vec!["resolved-config"],
      vec!["file-paths"],
      vec!["--help"],
      vec!["license"],
      vec!["editor-info"],
    ] {
      run_test_cli(args, &environment).unwrap();
      assert_eq!(environment.take_stderr_messages(), vec![unknown_value_message(" config")]);
      environment.clear_logs();
    }
    // a warning isn't output with a lower log level
    run_test_cli(vec!["check", "--log-level=error"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    environment.clear_logs();
  }

  #[test]
  fn should_only_install_explicitly_when_never() {
    let environment = with_uninstalled_plugin_environment();
    environment.set_env_var(ENV_VAR, Some("0"));
    for args in [vec!["fmt", "/file.txt"], vec!["check", "/file.txt"], vec!["license"], vec!["editor-info"]] {
      let err = run_test_cli(args, &environment).err().unwrap();
      err.assert_exit_code(12);
      assert_eq!(
        err.to_string(),
        format!(
          "Error resolving plugin {}: The plugin is not installed and DPRINT_AUTO_INSTALL prevents installing it automatically. Run `dprint install` to install it.",
          WASM_URL
        )
      );
    }
    // still outputs the help
    run_test_cli(vec!["--help"], &environment).unwrap();
    assert!(environment.take_stdout_messages().join("\n").contains(ENV_VAR));
    let stderr = environment.take_stderr_messages();
    assert_eq!(stderr.len(), 1);
    assert!(stderr[0].starts_with("Failed resolving the plugins. Error resolving plugin"), "{}", stderr[0]);
    assert_eq!(environment.remote_file_request_count(WASM_URL), 0);

    run_test_cli(vec!["install"], &environment).unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.remote_file_request_count(WASM_URL), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_install_wasm_plugin_automatically_unless_never() {
    for value in [None, Some("1"), Some("wasm")] {
      let environment = with_uninstalled_plugin_environment();
      environment.set_env_var(ENV_VAR, value);
      run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
      assert_eq!(environment.remote_file_request_count(WASM_URL), 1, "{:?}", value);

      // also when it needs to be installed again
      environment.write_file_bytes(&cached_file(&environment, "cwasm"), b"corrupt").unwrap();
      run_test_cli(vec!["check", "/file.txt"], &environment).unwrap();
      assert_eq!(environment.remote_file_request_count(WASM_URL), 2, "{:?}", value);
      run_test_cli(vec!["check", "--reload", "/file.txt"], &environment).unwrap();
      assert_eq!(environment.remote_file_request_count(WASM_URL), 3, "{:?}", value);
      environment.clear_logs();
    }
  }

  #[test]
  fn should_not_install_remote_process_plugin_when_wasm() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .add_remote_process_plugin()
      .write_file("/file.txt_ps", "text")
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_remote_process_plugin();
      })
      .build();
    environment.set_env_var(ENV_VAR, Some("wasm"));
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(
      err
        .to_string()
        .contains(&format!("Error resolving plugin {}: The plugin is not installed", PROCESS_URL)),
      "{}",
      err.to_string()
    );
    assert_eq!(environment.remote_file_request_count(PROCESS_URL), 0);
    assert_eq!(environment.remote_file_request_count(PROCESS_ZIP_URL), 0);

    // it's used once it's installed
    run_test_cli(vec!["install"], &environment).unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

    // but may not be reloaded
    let err = run_test_cli(vec!["fmt", "--reload", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(
      err.to_string().contains(&format!("Cannot reload plugin {}", PROCESS_URL)),
      "{}",
      err.to_string()
    );
    assert_eq!(environment.remote_file_request_count(PROCESS_URL), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_not_run_local_process_plugin_that_needs_no_download() {
    let zip: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    let plugin_text = TestProcessPluginFile::default().text().replace(PROCESS_ZIP_URL, "./plugin.zip");
    let plugin = format!("./test-process.json@{}", crate::utils::get_sha256_checksum(plugin_text.as_bytes()));
    for value in ["0", "wasm"] {
      let environment = TestEnvironmentBuilder::new()
        .write_file("/test-process.json", &plugin_text)
        .write_file("/plugin.zip", zip)
        .write_file("/file.txt_ps", "text")
        .with_default_config(|config| {
          config.add_plugin(&plugin);
        })
        .build();
      environment.set_env_var(ENV_VAR, Some(value));
      let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
      err.assert_exit_code(12);
      assert!(err.to_string().contains("The plugin is not installed"), "{}", err.to_string());
      // it wasn't extracted
      assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());

      run_test_cli(vec!["install"], &environment).unwrap();
      environment.clear_logs();
      run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

      // needs to be installed again when it changes
      environment.write_file("/test-process.json", &format!("{}\n", plugin_text)).unwrap();
      let meta = cached_file(&environment, "json");
      let err = run_test_cli(vec!["check", "/file.txt_ps"], &environment).err().unwrap();
      err.assert_exit_code(12);
      assert!(err.to_string().contains("The plugin is not installed"), "{}", err.to_string());
      // what was installed is left as-is
      assert!(environment.path_exists(&meta));
    }
  }

  #[test]
  fn should_install_for_config_sub_command() {
    let environment = with_uninstalled_plugin_environment();
    environment.set_env_var(ENV_VAR, Some("0"));
    run_test_cli(vec!["config", "install"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    environment.clear_logs();
  }

  #[test]
  fn should_use_local_wasm_plugin_without_installing() {
    let environment = TestEnvironmentBuilder::new()
      .add_local_wasm_plugin()
      .write_file("/file.txt", "text")
      .with_default_config(|config| {
        config.add_local_wasm_plugin();
      })
      .build();
    environment.set_env_var(ENV_VAR, Some("0"));
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

    // nothing needs to be downloaded to set it up again
    environment.write_file_bytes(&cached_file(&environment, "cwasm"), b"corrupt").unwrap();
    environment.write_file("/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    environment.clear_logs();
  }

  #[test]
  fn should_not_download_versioned_npm_plugin() {
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    let packument_url = "https://registry.npmjs.org/foo";
    let tarball_url = "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz";
    let packument = serde_json::json!({ "versions": { "1.0.0": { "dist": { "tarball": tarball_url } } } });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes(tarball_url, tarball)
      .add_remote_file(packument_url, &packument.to_string())
      .write_file("/file.txt", "text")
      .with_default_config(|config| {
        config.add_plugin("npm:foo@1.0.0");
      })
      .build();
    environment.set_env_var(ENV_VAR, Some("0"));
    let err = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert_eq!(environment.remote_file_request_count(packument_url), 0);
    assert_eq!(environment.remote_file_request_count(tarball_url), 0);

    run_test_cli(vec!["install"], &environment).unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.remote_file_request_count(tarball_url), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_not_download_when_process_plugin_executable_is_missing() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin().build();
    environment.write_file("/file.txt_ps", "text").unwrap();
    environment.set_env_var(ENV_VAR, Some("0"));
    let meta = cached_file(&environment, "json");
    environment.remove_dir_all(meta.with_extension("")).unwrap();
    let count = environment.remote_file_request_count(PROCESS_ZIP_URL);
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(
      err
        .to_string()
        .contains("The installed plugin can't be used and DPRINT_AUTO_INSTALL prevents installing it again automatically. Run `dprint install` to install it again: Could not find "),
      "{}",
      err.to_string()
    );
    assert_eq!(environment.remote_file_request_count(PROCESS_ZIP_URL), count);
    assert!(environment.path_exists(&meta));

    // installing fixes it
    run_test_cli(vec!["install"], &environment).unwrap();
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    environment.clear_logs();
  }

  #[test]
  fn should_not_ask_in_editor_about_downloads_that_are_denied() {
    let environment = TestEnvironment::new();
    environment.set_download_policy(crate::utils::DownloadPolicy::for_editor(&environment));
    let reference = PluginSourceReference::new_remote_from_str("https://example.com/plugin.wasm");
    let process_reference = PluginSourceReference::new_remote_from_str("https://example.com/plugin.json");
    for (auto_install, asks_wasm, asks_process) in [
      (AutoInstallPlugins::Always, true, true),
      (AutoInstallPlugins::Wasm, true, false),
      (AutoInstallPlugins::Never, false, false),
    ] {
      let options = PluginResolverOptions {
        auto_install,
        ..Default::default()
      };
      let resolver = PluginResolver::new(environment.clone(), PluginCache::new(Downloader::for_testing(&environment)), options);
      assert_eq!(!resolver.get_disallowed_downloads(&reference).is_empty(), asks_wasm, "{:?}", auto_install);
      assert_eq!(
        !resolver.get_disallowed_downloads(&process_reference).is_empty(),
        asks_process,
        "{:?}",
        auto_install
      );
    }
  }

  #[test]
  fn should_install_for_install_with_plugin_argument() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_default_config(|config| {
        config.ensure_plugins_section();
      })
      .build();
    environment.set_env_var(ENV_VAR, Some("0"));
    run_test_cli(vec!["install", WASM_URL], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    environment.clear_logs();
  }

  #[test]
  fn should_not_download_when_cached_artifact_is_unusable() {
    for corrupt in [true, false] {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
      environment.write_file("/file.txt", "text").unwrap();
      environment.set_env_var(ENV_VAR, Some("0"));
      let artifact = cached_file(&environment, "cwasm");
      let meta = cached_file(&environment, "json");
      if corrupt {
        environment.write_file_bytes(&artifact, b"corrupt").unwrap();
      } else {
        environment.remove_file(&artifact).unwrap();
      }
      let count = environment.remote_file_request_count(WASM_URL);
      let err = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
      err.assert_exit_code(12);
      assert_eq!(environment.remote_file_request_count(WASM_URL), count);
      // it's left as-is
      assert!(environment.path_exists(&meta));

      // installing fixes it
      run_test_cli(vec!["install"], &environment).unwrap();
      run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
      environment.clear_logs();
    }
  }

  #[test]
  fn should_not_download_for_local_process_plugin() {
    let plugin_file = TestProcessPluginFile::default();
    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .write_file("/test-process.json", plugin_file.text())
      .write_file("/file.txt_ps", "text")
      .with_default_config(|config| {
        config.add_plugin(&format!("/test-process.json@{}", plugin_file.checksum()));
      })
      .build();
    environment.set_env_var(ENV_VAR, Some("0"));
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert_eq!(environment.remote_file_request_count(PROCESS_ZIP_URL), 0);

    run_test_cli(vec!["install"], &environment).unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.remote_file_request_count(PROCESS_ZIP_URL), 1);
  }

  #[test]
  fn should_use_process_plugin_in_node_modules() {
    let binary: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    let binary_name = crate::test_helpers::process_plugin_binary_filename();
    let zip: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    let plugin_file = TestProcessPluginFile::default();
    for value in ["0", "wasm"] {
      // the executable is in another package or in the plugin's
      for reference in [format!("npm:foo-bin@1.0.0/{}", binary_name), "plugin.zip".to_string()] {
        let environment = TestEnvironmentBuilder::new()
          .write_file("/node_modules/foo/plugin.json", plugin_file.text().replace(PROCESS_ZIP_URL, &reference))
          .write_file("/node_modules/foo/plugin.zip", zip)
          .write_file(format!("/node_modules/foo-bin/{}", binary_name), binary)
          .write_file("/file.txt_ps", "text")
          .with_default_config(|config| {
            config.add_plugin("npm:foo/plugin.json");
          })
          .build();
        environment.set_env_var(ENV_VAR, Some(value));
        run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
        assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
        // nothing was looked up
        assert_eq!(environment.remote_file_request_count("https://registry.npmjs.org/foo-bin"), 0);

        // it's also set up again when what was extracted from the plugin's package is missing
        environment.remove_dir_all(cached_file(&environment, "json").with_extension("")).unwrap();
        environment.write_file("/file.txt_ps", "text").unwrap();
        run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
        assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
        environment.clear_logs();
      }
    }
  }

  #[test]
  fn should_use_local_process_plugin_executable() {
    let binary: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    let executable_path = format!("/bin/{}", crate::test_helpers::process_plugin_binary_filename());
    let create_environment = |plugin: &str| {
      TestEnvironmentBuilder::new()
        .write_file(&executable_path, binary)
        .write_file("/file.txt_ps", "text")
        .with_default_config(|config| {
          config.add_plugin(plugin);
        })
        .build()
    };

    // without a checksum
    let environment = create_environment(&executable_path);
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // it's run in place, so nothing is extracted to the cache, but its checksum is stored for editors
    let meta_path = cached_file(&environment, "json");
    assert!(!environment.path_exists(meta_path.with_extension("")));
    let meta: serde_json::Value = serde_json::from_str(&environment.read_file(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["executableChecksum"], crate::utils::get_sha256_checksum(binary));
    environment.clear_logs();

    // it's set up again when it changes
    environment.write_file("/file.txt_ps", "text").unwrap();
    environment.write_file_bytes(&executable_path, &[binary, b"\n"].concat()).unwrap();
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    environment.clear_logs();

    // with a checksum, which is verified
    let checksum = crate::utils::get_sha256_checksum(binary);
    let environment = create_environment(&format!("{}@{}", executable_path, checksum));
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    let environment = create_environment(&format!("{}@{}", executable_path, "a".repeat(64)));
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(err.to_string().contains("Invalid checksum"), "{}", err.to_string());

    // it isn't run when installing automatically isn't allowed for process plugins
    for value in ["0", "wasm"] {
      let environment = create_environment(&executable_path);
      environment.set_env_var(ENV_VAR, Some(value));
      let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
      err.assert_exit_code(12);
      assert!(err.to_string().contains("The plugin is not installed"), "{}", err.to_string());
      run_test_cli(vec!["install"], &environment).unwrap();
      environment.clear_logs();
      run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    }
  }

  #[test]
  fn should_use_executable_referenced_by_local_manifest() {
    let binary: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    let binary_name = crate::test_helpers::process_plugin_binary_filename();
    let get_manifest_text = |checksum: &str| {
      crate::test_helpers::TestProcessPluginFileBuilder::default()
        .zip_checksum(checksum)
        .build()
        .text()
        .replace(PROCESS_ZIP_URL, &format!("./{}", binary_name))
    };
    let create_environment = |manifest_text: &str| {
      TestEnvironmentBuilder::new()
        .write_file(format!("/plugins/{}", binary_name), binary)
        .write_file("/plugins/plugin.json", manifest_text)
        .write_file("/file.txt_ps", "text")
        .with_default_config(|config| {
          config.add_plugin(&format!(
            "./plugins/plugin.json@{}",
            crate::utils::get_sha256_checksum(manifest_text.as_bytes())
          ));
        })
        .build()
    };

    let environment = create_environment(&get_manifest_text(&crate::utils::get_sha256_checksum(binary)));
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // it's run in place, so nothing is extracted to the cache
    assert!(!environment.path_exists(cached_file(&environment, "json").with_extension("")));
    environment.clear_logs();

    // the manifest's checksum pins it, so it isn't run once it changes
    environment.write_file("/file.txt_ps", "text").unwrap();
    environment
      .write_file_bytes(format!("/plugins/{}", binary_name), &[binary, b"\n"].concat())
      .unwrap();
    let expected_message = "doesn't match its checksum in the process plugin's manifest file";
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(err.to_string().contains(expected_message), "{}", err.to_string());

    let environment = create_environment(&get_manifest_text(&"a".repeat(64)));
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(err.to_string().contains(expected_message), "{}", err.to_string());
  }

  #[test]
  fn should_not_require_checksums_for_local_manifests() {
    let binary: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    let binary_name = crate::test_helpers::process_plugin_binary_filename();
    let zip: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    // a manifest without checksums for what it references
    let get_manifest_text = |reference: &str| {
      crate::test_helpers::TestProcessPluginFileBuilder::default()
        .zip_checksum("none")
        .build()
        .text()
        .replace(",\n      \"checksum\": \"none\"", "")
        .replace(PROCESS_ZIP_URL, reference)
    };
    let create_environment = |manifest_text: &str, plugin: &str| {
      TestEnvironmentBuilder::new()
        .write_file(format!("/plugins/{}", binary_name), binary)
        .write_file("/plugins/plugin.zip", zip)
        .write_file("/plugins/plugin.json", manifest_text)
        .write_file("/file.txt_ps", "text")
        .with_default_config(|config| {
          config.add_plugin(plugin);
        })
        .build()
    };

    // a local zip or executable, and the manifest without a checksum in the config file
    for reference in ["./plugin.zip".to_string(), format!("./{}", binary_name)] {
      let manifest_text = get_manifest_text(&reference);
      assert!(!manifest_text.contains("checksum"));
      let environment = create_environment(&manifest_text, "./plugins/plugin.json");
      run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      environment.clear_logs();
    }

    // pinning the manifest pins what it references, even when it was set up without a checksum before
    let manifest_text = get_manifest_text(&format!("./{}", binary_name));
    let environment = create_environment(&manifest_text, "./plugins/plugin.json");
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    environment.clear_logs();
    let plugin = format!("./plugins/plugin.json@{}", crate::utils::get_sha256_checksum(manifest_text.as_bytes()));
    environment.write_file("/dprint.json", &format!(r#"{{ "plugins": ["{}"] }}"#, plugin)).unwrap();
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(
      err.to_string().contains("because the manifest file has a checksum in the configuration file"),
      "{}",
      err.to_string()
    );

    // what's downloaded still needs one
    let environment = create_environment(&get_manifest_text(PROCESS_ZIP_URL), "./plugins/plugin.json");
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(err.to_string().contains("because it's downloaded or in an npm package"), "{}", err.to_string());

    // and so does what's in an npm package, which the package manager installs
    let environment = TestEnvironmentBuilder::new()
      .write_file("/node_modules/foo/plugin.json", get_manifest_text("./plugin.zip"))
      .write_file("/node_modules/foo/plugin.zip", zip)
      .write_file("/file.txt_ps", "text")
      .with_default_config(|config| {
        config.add_plugin("npm:foo/plugin.json");
      })
      .build();
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(err.to_string().contains("because it's downloaded or in an npm package"), "{}", err.to_string());
  }

  #[test]
  fn should_only_download_executable_missing_from_node_modules_explicitly() {
    let binary: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    let binary_name = crate::test_helpers::process_plugin_binary_filename();
    let tarball = create_test_npm_tarball(&[(&format!("package/{}", binary_name), binary)]);
    let checksum = crate::utils::get_sha256_checksum(&tarball);
    let packument_url = "https://registry.npmjs.org/foo-bin";
    let tarball_url = "https://registry.npmjs.org/foo-bin/-/foo-bin-1.0.0.tgz";
    let packument = serde_json::json!({ "versions": { "1.0.0": { "dist": { "tarball": tarball_url } } } });
    let get_plugin_text = |version: &str| {
      crate::test_helpers::TestProcessPluginFileBuilder::default()
        .zip_checksum(&checksum)
        .build()
        .text()
        .replace(PROCESS_ZIP_URL, &format!("npm:foo-bin@{}/{}", version, binary_name))
    };
    for value in [Some("0"), Some("wasm"), None] {
      let environment = TestEnvironmentBuilder::new()
        .write_file("/node_modules/foo/plugin.json", get_plugin_text("1.0.0"))
        .add_remote_file(packument_url, &packument.to_string())
        .add_remote_file_bytes(tarball_url, tarball.clone())
        .write_file("/file.txt_ps", "text")
        .with_default_config(|config| {
          config.add_plugin("npm:foo/plugin.json");
        })
        .build();
      environment.set_env_var(ENV_VAR, value);
      if value.is_some() {
        let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
        err.assert_exit_code(12);
        assert!(err.to_string().contains("Could not find foo-bin in node_modules"), "{}", err.to_string());
        assert!(err.to_string().ends_with("Run `dprint install` to install it."), "{}", err.to_string());
        assert_eq!(environment.remote_file_request_count(packument_url), 0);
        run_test_cli(vec!["install"], &environment).unwrap();
        environment.clear_logs();
      }
      run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

      // what was installed is kept when it fails
      if value.is_some() {
        environment.write_file("/node_modules/foo/plugin.json", &get_plugin_text("2.0.0")).unwrap();
        let err = run_test_cli(vec!["check", "/file.txt_ps"], &environment).err().unwrap();
        err.assert_exit_code(12);
        environment.write_file("/node_modules/foo/plugin.json", &get_plugin_text("1.0.0")).unwrap();
        run_test_cli(vec!["check", "/file.txt_ps"], &environment).unwrap();
      }
      assert_eq!(environment.remote_file_request_count(tarball_url), 1, "{:?}", value);
      environment.clear_logs();
    }
  }

  #[test]
  fn should_not_look_up_version_of_package_missing_from_node_modules() {
    let packument_url = "https://registry.npmjs.org/foo";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file(packument_url, r#"{ "dist-tags": { "latest": "1.0.0" } }"#)
      .write_file("/file.txt", "text")
      .with_default_config(|config| {
        config.add_plugin("npm:foo");
      })
      .build();
    environment.set_env_var(ENV_VAR, Some("0"));
    let err = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert_eq!(environment.remote_file_request_count(packument_url), 0);
  }

  #[test]
  fn should_apply_config_updates_when_updating() {
    let environment = with_old_plugin_environment(true);
    environment.set_env_var(ENV_VAR, Some("0"));
    run_test_cli(vec!["config", "update"], &environment).unwrap();
    let text = environment.read_file("/dprint.json").unwrap();
    assert!(text.contains(WASM_URL), "{}", text);
    assert!(text.contains(r#""should_set": "new_value_wasm""#), "{}", text);
    environment.clear_logs();
  }

  #[test]
  fn should_replace_existing_plugin_that_is_not_installed_when_adding() {
    let environment = with_old_plugin_environment(false);
    environment.set_env_var(ENV_VAR, Some("0"));
    run_test_cli(vec!["add", "test-plugin"], &environment).unwrap();
    let text = environment.read_file("/dprint.json").unwrap();
    assert!(text.contains(WASM_URL), "{}", text);
    assert!(!text.contains(OLD_WASM_URL), "{}", text);
    environment.clear_logs();
  }

  #[test]
  fn should_say_how_to_reload() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
    environment.write_file("/file.txt", "text").unwrap();
    environment.set_env_var(ENV_VAR, Some("0"));
    let err = run_test_cli(vec!["fmt", "--reload", "/file.txt"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(err.to_string().contains("`dprint install --reload`"), "{}", err.to_string());
    run_test_cli(vec!["install", "--reload"], &environment).unwrap();
    environment.clear_logs();
  }

  const CONFIG_URL: &str = "https://example.com/config.json";
  const OTHER_CONFIG_URL: &str = "https://example.com/other.json";

  #[test]
  fn should_only_download_config_files_explicitly() {
    for value in ["0", "wasm", "unknown"] {
      let environment = with_remote_config_environment(&format!(r#"{{ "extends": "{}" }}"#, CONFIG_URL));
      environment.set_env_var(ENV_VAR, Some(value));
      let warnings = if value == "unknown" { vec![unknown_value_message(value)] } else { Vec::new() };
      for args in [vec!["fmt"], vec!["check"], vec!["resolved-config"], vec!["file-paths"]] {
        let err = run_test_cli(args, &environment).err().unwrap();
        assert_contains_error(&err, &not_installed_message(CONFIG_URL));
        assert_eq!(environment.take_stderr_messages(), warnings);
      }
      // only informational for these
      for args in [vec!["--help"], vec!["license"], vec!["editor-info"]] {
        run_test_cli(args, &environment).unwrap();
        assert_eq!(
          environment.take_stderr_messages(),
          [
            warnings.clone(),
            vec![format!("Failed resolving the configuration. {}", not_installed_message(CONFIG_URL))]
          ]
          .concat()
        );
        environment.clear_logs();
      }
      assert_eq!(environment.remote_file_request_count(CONFIG_URL), 0);
      assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 0);

      // installs what it extends too
      run_test_cli(vec!["install"], &environment).unwrap();
      assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1);
      assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 1);
      environment.clear_logs();

      // now it uses what's cached without checking for a newer one even though it's stale
      run_test_cli(vec!["resolved-config"], &environment).unwrap();
      let text = environment.take_stdout_messages().join("\n");
      assert!(text.contains(r#""ending": "custom""#), "{}", text);
      run_test_cli(vec!["resolved-config", "--reload=plugins"], &environment)
        .map_err(|err| err.assert_exit_code(12))
        .ok();
      assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1);
      assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 1);

      // it can only be reloaded explicitly
      let err = run_test_cli(vec!["check", "--reload=config"], &environment).err().unwrap();
      assert_contains_error(
        &err,
        &format!(
          "Cannot reload the configuration file {CONFIG_URL} because DPRINT_AUTO_INSTALL prevents downloading it automatically. Run `dprint install --reload` to reload it."
        ),
      );
      assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1);
      run_test_cli(vec!["install", "--reload"], &environment).unwrap();
      assert_eq!(environment.remote_file_request_count(CONFIG_URL), 2);
      environment.clear_logs();
    }
  }

  #[test]
  fn should_download_config_files_automatically_when_allowed() {
    for value in [None, Some(""), Some("1"), Some("true"), Some("config"), Some("wasm,CONFIG")] {
      let environment = with_remote_config_environment(&format!(r#"{{ "extends": "{}" }}"#, CONFIG_URL));
      environment.set_env_var(ENV_VAR, value);
      run_test_cli(vec!["file-paths"], &environment)
        .map_err(|err| {
          // the plugins aren't installed
          assert_eq!(value, Some("config"));
          err.assert_exit_code(12);
        })
        .ok();
      assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1, "{:?}", value);
      assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 1, "{:?}", value);
      environment.clear_logs();
    }
  }

  #[test]
  fn should_download_config_file_specified_on_command_line() {
    let environment = with_remote_config_environment("{}");
    environment.set_env_var(ENV_VAR, Some("wasm"));
    // it doesn't extend anything
    run_test_cli(vec!["fmt", "--config", OTHER_CONFIG_URL], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 1);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_custom");
    // and it may be reloaded
    run_test_cli(vec!["check", "--reload=config", "--config", OTHER_CONFIG_URL], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 2);

    environment.clear_logs();

    // what it extends wasn't specified, though
    let environment = with_remote_config_environment("{}");
    environment.set_env_var(ENV_VAR, Some("wasm"));
    let err = run_test_cli(vec!["fmt", "--config", CONFIG_URL], &environment).err().unwrap();
    assert_contains_error(&err, &not_installed_message(OTHER_CONFIG_URL));
    assert_eq!(environment.remote_file_request_count(CONFIG_URL), 1);
    assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 0);
    run_test_cli(vec!["install", "--config", CONFIG_URL], &environment).unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--config", CONFIG_URL], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_only_download_config_files_of_descendant_config_explicitly() {
    let environment = with_remote_config_environment(&format!(r#"{{ "plugins": ["{}"] }}"#, WASM_URL));
    environment.mk_dir_all("/sub").unwrap();
    environment
      .write_file("/sub/dprint.json", &format!(r#"{{ "extends": "{}" }}"#, OTHER_CONFIG_URL))
      .unwrap();
    environment.write_file("/sub/file.txt", "text").unwrap();
    environment.set_env_var(ENV_VAR, Some("wasm"));
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_contains_error(&err, &not_installed_message(OTHER_CONFIG_URL));
    assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 0);
    run_test_cli(vec!["install", "--recursive"], &environment).unwrap();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_custom");
    environment.clear_logs();
  }

  #[test]
  fn should_only_download_npm_config_files_explicitly() {
    let tarball = create_test_npm_tarball(&[
      ("package/config.json", br#"{ "extends": "./base.json" }"#),
      ("package/base.json", br#"{ "test-plugin": { "ending": "custom" } }"#),
    ]);
    let packument_url = "https://registry.npmjs.org/config";
    let tarball_url = "https://registry.npmjs.org/config/-/config-1.0.0.tgz";
    let packument = serde_json::json!({ "versions": { "1.0.0": { "dist": { "tarball": tarball_url } } } });
    let environment = with_remote_config_environment(&format!(r#"{{ "extends": "npm:config@1.0.0/config.json", "plugins": ["{}"] }}"#, WASM_URL));
    environment.add_remote_file_bytes(tarball_url, tarball);
    environment.add_remote_file_bytes(packument_url, packument.to_string().into_bytes());
    environment.set_env_var(ENV_VAR, Some("wasm"));
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_contains_error(&err, &not_installed_message("npm:config@1.0.0"));
    assert_eq!(environment.remote_file_request_count(packument_url), 0);
    assert_eq!(environment.remote_file_request_count(tarball_url), 0);

    run_test_cli(vec!["install"], &environment).unwrap();
    // it's immutable, so there's nothing to reload
    run_test_cli(vec!["fmt", "--reload=config"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_custom");
    assert_eq!(environment.remote_file_request_count(tarball_url), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_use_config_files_in_node_modules() {
    let environment = with_remote_config_environment(&format!(r#"{{ "extends": "npm:config", "plugins": ["{}"] }}"#, WASM_URL));
    environment.mk_dir_all("/node_modules/config").unwrap();
    environment
      .write_file("/node_modules/config/dprint.json", r#"{ "test-plugin": { "ending": "custom" } }"#)
      .unwrap();
    environment.set_env_var(ENV_VAR, Some("wasm"));
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_custom");
    environment.clear_logs();
  }

  #[test]
  fn should_say_to_install_when_cached_config_file_does_not_match_checksum() {
    let new_text = r#"{ "test-plugin": { "ending": "new" } }"#;
    let get_config = |text: &str| {
      let checksum = crate::utils::get_sha256_checksum(text.as_bytes());
      format!(r#"{{ "extends": "{}@{}", "plugins": ["{}"] }}"#, OTHER_CONFIG_URL, checksum, WASM_URL)
    };
    let environment = with_remote_config_environment(&get_config(OTHER_CONFIG_TEXT));
    environment.set_env_var(ENV_VAR, Some("wasm"));
    run_test_cli(vec!["install"], &environment).unwrap();

    // ex. a git pull updated it
    environment.add_remote_file_bytes(OTHER_CONFIG_URL, new_text.as_bytes().to_vec());
    environment.write_file("/dprint.json", &get_config(new_text)).unwrap();
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_contains_error(&err, "Invalid checksum for extended configuration");
    assert_contains_error(&err, "It may be out of date. Run `dprint install` to check for a newer one.");
    assert_eq!(environment.remote_file_request_count(OTHER_CONFIG_URL), 1);

    run_test_cli(vec!["install"], &environment).unwrap();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_new");
    environment.clear_logs();
  }

  const OTHER_CONFIG_TEXT: &str = r#"{ "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"], "test-plugin": { "ending": "custom" } }"#;

  /// An environment with a remote config file that extends another one, whose
  /// responses are always stale.
  fn with_remote_config_environment(config_text: &str) -> TestEnvironment {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file("/dprint.json", config_text)
      .write_file("/file.txt", "text")
      .build();
    let headers = [("cache-control", "no-cache")];
    environment.add_remote_file_with_headers(CONFIG_URL, br#"{ "extends": "./other.json" }"#, &headers);
    environment.add_remote_file_with_headers(OTHER_CONFIG_URL, OTHER_CONFIG_TEXT.as_bytes(), &headers);
    environment
  }

  fn unknown_value_message(value: &str) -> String {
    format!(
      "Ignoring unknown value \"{value}\" in DPRINT_AUTO_INSTALL. Expected \"1\", \"0\", or a comma-separated list of \"wasm\" and \"config\" without spaces."
    )
  }

  fn not_installed_message(specifier: &str) -> String {
    format!(
      "The configuration file {specifier} is not installed and DPRINT_AUTO_INSTALL prevents downloading it automatically. Run `dprint install` to install it."
    )
  }

  #[track_caller]
  fn assert_contains_error(err: &crate::test_helpers::TestAppError, message: &str) {
    err.assert_exit_code(11);
    assert!(err.to_string().contains(message), "{}", err.to_string());
  }

  fn with_uninstalled_plugin_environment() -> TestEnvironment {
    TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build()
  }

  /// An environment with a config file that has an old version of a plugin.
  fn with_old_plugin_environment(is_installed: bool) -> TestEnvironment {
    let mut builder = TestEnvironmentBuilder::new();
    builder
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .add_remote_file(
        LATEST_URL,
        &serde_json::json!({ "schemaVersion": 1, "url": WASM_URL, "version": "0.2.0" }).to_string(),
      )
      .with_default_config(|config| {
        config
          .add_remote_wasm_plugin_0_1_0()
          .add_config_section("test-plugin", r#"{ "should_set": "asdf" }"#);
      });
    if is_installed {
      builder.initialize();
    }
    builder.build()
  }

  fn cached_file(environment: &TestEnvironment, extension: &str) -> PathBuf {
    environment
      .fs_read_dir(environment.get_cache_dir().join("plugins"))
      .unwrap()
      .map(|entry| entry.unwrap().path().to_path_buf())
      .find(|path| path.extension().is_some_and(|value| value == extension))
      .unwrap()
  }
}

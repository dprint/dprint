use anyhow::Error;
use anyhow::anyhow;

use crate::environment::Environment;
use crate::plugins::PluginSourceReference;
use crate::utils::PluginKind;

pub const AUTO_INSTALL_ENV_VAR_NAME: &str = "DPRINT_AUTO_INSTALL";

/// The plugins that may be installed without the user explicitly choosing to
/// (ex. running `dprint install`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoInstall {
  #[default]
  Always,
  /// Only Wasm plugins, which run sandboxed.
  Wasm,
  Never,
}

impl AutoInstall {
  /// Gets the value of the `DPRINT_AUTO_INSTALL` environment variable.
  ///
  /// IMPORTANT: Anything that's not known is `Never` (ex. a typo, or a value of
  /// a newer version of dprint) so that it doesn't install what the user was
  /// trying to prevent.
  pub fn from_env(environment: &impl Environment) -> Self {
    match environment.env_var(AUTO_INSTALL_ENV_VAR_NAME).filter(|value| !value.is_empty()) {
      None => AutoInstall::Always,
      Some(value) => match value.to_str() {
        Some("1" | "true") => AutoInstall::Always,
        Some(value) if value.eq_ignore_ascii_case("wasm") => AutoInstall::Wasm,
        _ => AutoInstall::Never,
      },
    }
  }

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
      None => *self == AutoInstall::Always,
    }
  }

  /// Whether a plugin of this kind may be downloaded.
  pub fn allows_download(&self, kind: PluginKind) -> bool {
    match self {
      AutoInstall::Always => true,
      AutoInstall::Wasm => kind == PluginKind::Wasm,
      AutoInstall::Never => false,
    }
  }
}

pub fn not_installed_error() -> Error {
  anyhow!("The plugin is not installed and {AUTO_INSTALL_ENV_VAR_NAME} prevents installing it automatically. Run `dprint install` to install it.")
}

/// Error for an installed plugin that can't be used (ex. its files in the
/// cache are corrupt) and that may not be installed again automatically.
pub fn unusable_plugin_error(err: Error) -> Error {
  err.context(format!(
    "The installed plugin can't be used and {AUTO_INSTALL_ENV_VAR_NAME} prevents installing it again automatically. Run `dprint install` to install it again"
  ))
}

#[cfg(test)]
mod test {
  use std::path::PathBuf;

  use pretty_assertions::assert_eq;
  use sys_traits::FsDirEntry;
  use sys_traits::FsReadDir;

  use super::AUTO_INSTALL_ENV_VAR_NAME as ENV_VAR;
  use super::*;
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
    for (value, expected) in [
      (None, AutoInstall::Always),
      (Some(""), AutoInstall::Always),
      (Some("1"), AutoInstall::Always),
      (Some("true"), AutoInstall::Always),
      (Some("wasm"), AutoInstall::Wasm),
      (Some("WASM"), AutoInstall::Wasm),
      (Some("Wasm"), AutoInstall::Wasm),
      (Some("0"), AutoInstall::Never),
      (Some("false"), AutoInstall::Never),
      // strict about what enables it
      (Some("TRUE"), AutoInstall::Never),
      (Some(" 1"), AutoInstall::Never),
      (Some("wasm "), AutoInstall::Never),
      (Some(" "), AutoInstall::Never),
      (Some("yes"), AutoInstall::Never),
      (Some("process"), AutoInstall::Never),
    ] {
      environment.set_env_var(ENV_VAR, value);
      assert_eq!(AutoInstall::from_env(&environment), expected, "{:?}", value);
    }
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
      (AutoInstall::Always, true, true),
      (AutoInstall::Wasm, true, false),
      (AutoInstall::Never, false, false),
    ] {
      let options = PluginResolverOptions {
        auto_install,
        ..Default::default()
      };
      let resolver = PluginResolver::new(environment.clone(), PluginCache::new(environment.clone()), options);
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

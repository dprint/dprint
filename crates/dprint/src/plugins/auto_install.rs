use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;

use crate::environment::Environment;

/// Prevents dprint from automatically installing plugins when set to `1` or
/// `true`, so they need to be installed explicitly (ex. `dprint install`).
pub const NO_AUTO_INSTALL_ENV_VAR_NAME: &str = "DPRINT_NO_AUTO_INSTALL";

pub fn no_auto_install_env_var(environment: &impl Environment) -> bool {
  environment.env_var(NO_AUTO_INSTALL_ENV_VAR_NAME).is_some_and(|value| {
    let value = value.to_string_lossy();
    let value = value.trim();
    value == "1" || value.eq_ignore_ascii_case("true")
  })
}

/// Whether a plugin (or what it needs to be set up, like the executable of a
/// process plugin) may be downloaded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PluginDownloads {
  #[default]
  Allow,
  Deny,
}

impl PluginDownloads {
  pub fn is_denied(&self) -> bool {
    *self == PluginDownloads::Deny
  }

  /// Errors when downloading isn't allowed, so call this before downloading.
  pub fn ensure_allowed(&self) -> Result<()> {
    match self {
      PluginDownloads::Allow => Ok(()),
      PluginDownloads::Deny => Err(anyhow!(
        "The plugin is not installed and {} is set. Run `dprint install` to install it.",
        NO_AUTO_INSTALL_ENV_VAR_NAME
      )),
    }
  }
}

/// Error for an installed plugin that can't be used (ex. its files in the
/// cache are corrupt) and can't be installed again because downloads are denied.
pub fn unusable_plugin_error(err: Error) -> Error {
  err.context(format!(
    "The installed plugin can't be used and {} is set. Run `dprint install` to install it again",
    NO_AUTO_INSTALL_ENV_VAR_NAME
  ))
}

#[cfg(test)]
mod test {
  use std::path::PathBuf;

  use pretty_assertions::assert_eq;

  use super::NO_AUTO_INSTALL_ENV_VAR_NAME as ENV_VAR;
  use super::*;
  use crate::environment::DirEntry;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::plugins::PluginResolverOptions;
  use crate::plugins::PluginSourceReference;
  use crate::plugins::npm_resolution::resolve_npm_from_node_modules;
  use crate::test_helpers::TestProcessPluginFile;
  use crate::test_helpers::create_test_npm_tarball;
  use crate::test_helpers::get_singular_formatted_text;
  use crate::test_helpers::run_test_cli;

  const WASM_URL: &str = "https://plugins.dprint.dev/test-plugin.wasm";
  const OLD_WASM_URL: &str = "https://plugins.dprint.dev/test-plugin-0.1.0.wasm";
  const PROCESS_ZIP_URL: &str = "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip";
  const LATEST_URL: &str = "https://plugins.dprint.dev/dprint/test-plugin/latest.json";

  #[test]
  fn should_only_install_explicitly() {
    let environment = with_uninstalled_plugin_environment();
    for value in ["1", "true", "TRUE", " 1\n"] {
      environment.set_env_var(ENV_VAR, Some(value));
      for args in [vec!["fmt", "/file.txt"], vec!["check", "/file.txt"], vec!["license"], vec!["editor-info"]] {
        let err = run_test_cli(args, &environment).err().unwrap();
        err.assert_exit_code(12);
        assert_eq!(
          err.to_string(),
          format!(
            "Error resolving plugin {}: The plugin is not installed and DPRINT_NO_AUTO_INSTALL is set. Run `dprint install` to install it.",
            WASM_URL
          )
        );
      }
      // still outputs the help
      run_test_cli(vec!["--help"], &environment).unwrap();
      assert!(environment.take_stdout_messages().join("\n").contains(ENV_VAR));
    }
    assert_eq!(environment.remote_file_request_count(WASM_URL), 0);

    run_test_cli(vec!["install"], &environment).unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.remote_file_request_count(WASM_URL), 1);
    environment.clear_logs();
  }

  #[test]
  fn should_install_automatically_when_env_var_not_enabled() {
    for value in [None, Some(""), Some("0"), Some("false")] {
      let environment = with_uninstalled_plugin_environment();
      environment.set_env_var(ENV_VAR, value);
      run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
      assert_eq!(environment.remote_file_request_count(WASM_URL), 1, "{:?}", value);
      environment.clear_logs();
    }
  }

  #[test]
  fn should_install_for_config_sub_command() {
    let environment = with_uninstalled_plugin_environment();
    environment.set_env_var(ENV_VAR, Some("1"));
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
    environment.set_env_var(ENV_VAR, Some("1"));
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
    environment.set_env_var(ENV_VAR, Some("1"));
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
    environment.set_env_var(ENV_VAR, Some("1"));
    let meta = cached_file(&environment, "json");
    environment.remove_dir_all(meta.with_extension("")).unwrap();
    let count = environment.remote_file_request_count(PROCESS_ZIP_URL);
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(
      err
        .to_string()
        .contains("The installed plugin can't be used and DPRINT_NO_AUTO_INSTALL is set. Run `dprint install` to install it again: Could not find "),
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
    for (no_auto_install, expected) in [(false, vec!["https://example.com/plugin.wasm".to_string()]), (true, vec![])] {
      let options = PluginResolverOptions {
        no_auto_install,
        ..Default::default()
      };
      let resolver = PluginResolver::new(environment.clone(), PluginCache::new(environment.clone()), options);
      assert_eq!(resolver.get_disallowed_downloads(&reference), expected);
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
    environment.set_env_var(ENV_VAR, Some("1"));
    run_test_cli(vec!["install", WASM_URL], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    environment.clear_logs();
  }

  #[test]
  fn should_not_download_when_cached_artifact_is_unusable() {
    for corrupt in [true, false] {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
      environment.write_file("/file.txt", "text").unwrap();
      environment.set_env_var(ENV_VAR, Some("1"));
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
    environment.set_env_var(ENV_VAR, Some("1"));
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
  fn should_not_download_for_node_modules_process_plugin() {
    let tarball = create_test_npm_tarball(&[("package/foo", b"not an executable")]);
    let checksum = crate::utils::get_sha256_checksum(&tarball);
    let packument_url = "https://registry.npmjs.org/foo-bin";
    let tarball_url = "https://registry.npmjs.org/foo-bin/-/foo-bin-1.0.0.tgz";
    let packument = serde_json::json!({ "versions": { "1.0.0": { "dist": { "tarball": tarball_url } } } });
    let plugin_file = serde_json::json!({
      "schemaVersion": 2,
      "name": "foo",
      "version": "1.0.0",
      "linux-x86_64": { "reference": "npm:foo-bin@1.0.0/foo", "checksum": checksum },
    });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes(tarball_url, tarball)
      .add_remote_file(packument_url, &packument.to_string())
      .write_file("/node_modules/foo/plugin.json", plugin_file.to_string())
      .write_file("/file.txt", "text")
      .with_default_config(|config| {
        config.add_plugin("npm:foo/plugin.json");
      })
      .build();
    environment.set_os("linux");
    environment.set_cpu_arch("x86_64");
    environment.set_env_var(ENV_VAR, Some("1"));
    let err = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert_eq!(environment.remote_file_request_count(packument_url), 0);
    assert_eq!(environment.remote_file_request_count(tarball_url), 0);

    // uses the executable once it's in the npm cache
    let specifier = crate::utils::NpmSpecifier {
      name: "foo".to_string(),
      version: None,
      path: "plugin.json".to_string(),
    };
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        for downloads in [PluginDownloads::Allow, PluginDownloads::Deny] {
          let resolved = resolve_npm_from_node_modules(&specifier, "/".as_ref(), downloads, &environment).await.unwrap();
          assert!(resolved.pre_resolved_executable.is_some());
        }
      }
    });
    assert_eq!(environment.remote_file_request_count(tarball_url), 1);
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
    environment.set_env_var(ENV_VAR, Some("1"));
    let err = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert_eq!(environment.remote_file_request_count(packument_url), 0);
  }

  #[test]
  fn should_apply_config_updates_when_updating() {
    let environment = with_old_plugin_environment(true);
    environment.set_env_var(ENV_VAR, Some("1"));
    run_test_cli(vec!["config", "update"], &environment).unwrap();
    let text = environment.read_file("/dprint.json").unwrap();
    assert!(text.contains(WASM_URL), "{}", text);
    assert!(text.contains(r#""should_set": "new_value_wasm""#), "{}", text);
    environment.clear_logs();
  }

  #[test]
  fn should_replace_existing_plugin_that_is_not_installed_when_adding() {
    let environment = with_old_plugin_environment(false);
    environment.set_env_var(ENV_VAR, Some("1"));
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
    environment.set_env_var(ENV_VAR, Some("1"));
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
      .dir_info(environment.get_cache_dir().join("plugins"))
      .unwrap()
      .into_iter()
      .filter_map(|entry| match entry {
        DirEntry::File { path } => Some(path),
        DirEntry::Directory(_) => None,
      })
      .find(|path| path.extension().is_some_and(|value| value == extension))
      .unwrap()
  }
}

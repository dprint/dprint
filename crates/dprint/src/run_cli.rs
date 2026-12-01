use std::rc::Rc;
use thiserror::Error;

use crate::arg_parser::CliArgs;
use crate::arg_parser::ConfigSubCommand;
use crate::arg_parser::ParseArgsError;
use crate::arg_parser::SubCommand;
use crate::commands;
use crate::commands::CheckError;
use crate::commands::ConfigCommandError;
use crate::commands::EditorInfoError;
use crate::commands::FormattingCommandError;
use crate::commands::IncrementalStateError;
use crate::commands::InitConfigFileOptions;
use crate::commands::OutputLicenseError;
use crate::commands::RunLanguageServerError;
use crate::commands::UpgradeError;
use crate::configuration::ResolveConfigError;
use crate::environment::Environment;
use crate::paths::NoFilesFoundError;
use crate::plugins::PluginResolver;
use crate::resolution::NoPluginsFoundError;
use crate::resolution::ResolvePluginsError;
use crate::resolution::ResolveScopeAndPathsError;
use crate::resolution::ValidateScopeError;

/// Exit code for when files aren't formatted.
pub const CHECK_FAILED_EXIT_CODE: i32 = 20;

#[derive(Debug, Error)]
#[error("{inner}")]
pub struct AppError {
  pub inner: Box<dyn std::error::Error>,
  pub exit_code: i32,
}

impl AppError {
  fn new(inner: impl std::error::Error + 'static, exit_code: i32) -> Self {
    Self {
      inner: Box::new(inner),
      exit_code,
    }
  }

  fn general(inner: impl std::error::Error + 'static) -> Self {
    Self::new(inner, 1)
  }
}

impl From<ParseArgsError> for AppError {
  fn from(inner: ParseArgsError) -> Self {
    Self::new(inner, 10)
  }
}

impl From<ResolveConfigError> for AppError {
  fn from(inner: ResolveConfigError) -> Self {
    Self::new(inner, 11)
  }
}

impl From<ResolvePluginsError> for AppError {
  fn from(inner: ResolvePluginsError) -> Self {
    Self::new(inner, 12)
  }
}

impl From<NoPluginsFoundError> for AppError {
  fn from(inner: NoPluginsFoundError) -> Self {
    Self::new(inner, 13)
  }
}

impl From<NoFilesFoundError> for AppError {
  fn from(inner: NoFilesFoundError) -> Self {
    Self::new(inner, 14)
  }
}

impl From<CheckError> for AppError {
  fn from(inner: CheckError) -> Self {
    Self::new(inner, CHECK_FAILED_EXIT_CODE)
  }
}

impl From<ValidateScopeError> for AppError {
  fn from(err: ValidateScopeError) -> Self {
    match err {
      ValidateScopeError::ResolveConfig(err) => err.into(),
      ValidateScopeError::NoPluginsFound(err) => err.into(),
      ValidateScopeError::NoFilesFound(err) => err.into(),
    }
  }
}

impl From<ResolveScopeAndPathsError> for AppError {
  fn from(err: ResolveScopeAndPathsError) -> Self {
    match err {
      ResolveScopeAndPathsError::ResolveConfig(err) => err.into(),
      ResolveScopeAndPathsError::ResolvePlugins(err) => err.into(),
      err => Self::general(err),
    }
  }
}

impl From<FormattingCommandError> for AppError {
  fn from(err: FormattingCommandError) -> Self {
    match err {
      FormattingCommandError::ResolveConfig(err) => err.into(),
      FormattingCommandError::ResolvePlugins(err) => err.into(),
      FormattingCommandError::NoPluginsFound(err) => err.into(),
      FormattingCommandError::ResolveScopeAndPaths(err) => err.into(),
      FormattingCommandError::ValidateScope(err) => err.into(),
      FormattingCommandError::Check(err) => err.into(),
      err => Self::general(err),
    }
  }
}

impl From<ConfigCommandError> for AppError {
  fn from(err: ConfigCommandError) -> Self {
    fn config_command_exit_code(err: &ConfigCommandError) -> i32 {
      match err {
        ConfigCommandError::ResolveConfig(_) => 11,
        ConfigCommandError::ResolvePlugins(_) => 12,
        ConfigCommandError::ResolveScopeAndPaths(ResolveScopeAndPathsError::ResolveConfig(_)) => 11,
        ConfigCommandError::ResolveScopeAndPaths(ResolveScopeAndPathsError::ResolvePlugins(_)) => 12,
        ConfigCommandError::RunPluginConfigUpdates(inner) => config_command_exit_code(inner),
        _ => 1,
      }
    }
    let exit_code = config_command_exit_code(&err);
    Self::new(err, exit_code)
  }
}

impl From<OutputLicenseError> for AppError {
  fn from(err: OutputLicenseError) -> Self {
    match err {
      OutputLicenseError::ResolvePlugins(err) => err.into(),
      err => Self::general(err),
    }
  }
}

impl From<IncrementalStateError> for AppError {
  fn from(err: IncrementalStateError) -> Self {
    match err {
      IncrementalStateError::ResolveScopeAndPaths(err) => err.into(),
      IncrementalStateError::ValidateScope(err) => err.into(),
      err => Self::general(err),
    }
  }
}

impl From<EditorInfoError> for AppError {
  fn from(err: EditorInfoError) -> Self {
    match err {
      EditorInfoError::ResolveConfig(err) => err.into(),
      EditorInfoError::ResolvePlugins(err) => err.into(),
      err => Self::general(err),
    }
  }
}

impl From<UpgradeError> for AppError {
  fn from(err: UpgradeError) -> Self {
    Self::general(err)
  }
}

impl From<RunLanguageServerError> for AppError {
  fn from(err: RunLanguageServerError) -> Self {
    Self::general(err)
  }
}

impl From<std::io::Error> for AppError {
  fn from(err: std::io::Error) -> Self {
    Self::general(err)
  }
}

pub async fn run_cli<TEnvironment: Environment>(
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), AppError> {
  let env_settings = args.env_settings();
  if args.uses_auto_install() {
    env_settings.auto_install.log_warnings(environment);
  }
  // the others don't send requests
  if !matches!(args.sub_command, SubCommand::Version | SubCommand::Completions(_) | SubCommand::ClearCache) {
    env_settings.allowed_hosts.log_warnings(environment);
  }
  if matches!(args.sub_command, SubCommand::Check(_) | SubCommand::Fmt(_)) {
    env_settings.incremental.log_warnings(environment);
  }
  match &args.sub_command {
    SubCommand::Help(help_text) => {
      commands::output_help(args, environment, plugin_resolver, help_text).await;
      Ok(())
    }
    SubCommand::License => Ok(commands::output_license(args, environment, plugin_resolver).await?),
    SubCommand::EditorInfo => Ok(commands::output_editor_info(args, environment, plugin_resolver).await?),
    SubCommand::EditorService(cmd) => {
      commands::run_editor_service(args, environment, plugin_resolver, cmd).await;
      Ok(())
    }
    SubCommand::Lsp => Ok(commands::run_language_server(args, environment, plugin_resolver).await?),
    SubCommand::ClearCache => Ok(commands::clear_cache(environment)?),
    SubCommand::Config(cmd) => match cmd {
      ConfigSubCommand::Init { preferences: true, .. } => Ok(commands::edit_init_preferences(environment, plugin_resolver).await?),
      ConfigSubCommand::Init {
        global,
        yes,
        preferences: false,
        minimum_dependency_age,
      } => {
        commands::init_config_file(
          environment,
          plugin_resolver,
          InitConfigFileOptions {
            global: *global,
            config_arg: args.config.as_deref(),
            remote_cache_mode: args.remote_cache_mode(),
            non_interactive: *yes,
            minimum_dependency_age: minimum_dependency_age.clone(),
          },
        )
        .await?;
        // the user chose the plugins, which is the same as choosing to run them
        if !*global {
          commands::set_up_and_allow_process_plugins_in_editors(args, environment, plugin_resolver).await;
        }
        Ok(())
      }
      ConfigSubCommand::Add {
        names,
        no_version,
        package_json,
        checksum,
        minimum_dependency_age,
        install,
      } => {
        commands::add_plugin_config_file(
          args,
          commands::AddPluginsOptions {
            plugin_names_or_urls: names,
            no_version: *no_version,
            update_package_json: *package_json,
            checksum: *checksum,
            minimum_dependency_age: minimum_dependency_age.clone(),
          },
          environment,
          plugin_resolver,
        )
        .await?;
        match install {
          Some(cmd) => commands::install_plugins(cmd, args, environment, plugin_resolver).await?,
          // the user chose the plugin, which is the same as choosing to run it
          None => commands::set_up_and_allow_process_plugins_in_editors(args, environment, plugin_resolver).await,
        }
        Ok(())
      }
      ConfigSubCommand::Install(cmd) => Ok(commands::install_plugins(cmd, args, environment, plugin_resolver).await?),
      ConfigSubCommand::Update {
        yes,
        dry_run,
        minimum_dependency_age,
      } => Ok(
        commands::update_plugins_config_file(
          args,
          environment,
          plugin_resolver,
          commands::UpdatePluginsOptions {
            yes_to_prompts: *yes,
            dry_run: *dry_run,
            minimum_dependency_age: minimum_dependency_age.clone(),
          },
        )
        .await?,
      ),
      ConfigSubCommand::Edit => Ok(commands::edit_config_file(args, plugin_resolver.downloader()).await?),
    },
    SubCommand::Version => {
      commands::output_version(environment);
      Ok(())
    }
    SubCommand::StdInFmt(cmd) => Ok(commands::stdin_fmt(cmd, args, environment, plugin_resolver).await?),
    SubCommand::OutputResolvedConfig(cmd) => Ok(commands::output_resolved_config(cmd, args, environment, plugin_resolver).await?),
    SubCommand::IncrementalState => Ok(commands::incremental_state(args, environment, plugin_resolver).await?),
    SubCommand::OutputFilePaths(cmd) => Ok(commands::output_file_paths(cmd, args, environment, plugin_resolver).await?),
    SubCommand::OutputFormatTimes(cmd) => Ok(commands::output_format_times(cmd, args, environment, plugin_resolver).await?),
    SubCommand::Check(cmd) => Ok(commands::check(cmd, args, environment, plugin_resolver).await?),
    SubCommand::Fmt(cmd) => Ok(commands::format(cmd, args, environment, plugin_resolver).await?),
    SubCommand::Completions(shell) => {
      commands::completions(shell.to_owned(), environment);
      Ok(())
    }
    SubCommand::Upgrade(cmd) => Ok(commands::upgrade(cmd, plugin_resolver.downloader()).await?),
    #[cfg(target_os = "windows")]
    SubCommand::Hidden(hidden_command) => match hidden_command {
      crate::arg_parser::HiddenSubCommand::WindowsInstall(install_path) => Ok(commands::handle_windows_install(environment, install_path)?),
      crate::arg_parser::HiddenSubCommand::WindowsUninstall(install_path) => Ok(commands::handle_windows_uninstall(environment, install_path)?),
    },
  }
}

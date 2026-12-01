use std::ffi::OsString;

use crate::environment::Environment;
use crate::incremental::INCREMENTAL_ENV_VAR_NAME;
use crate::incremental::IncrementalMode;
use crate::plugins::AUTO_INSTALL_ENV_VAR_NAME;
use crate::plugins::AutoInstall;
use crate::utils::ALLOWED_HOSTS_ENV_VAR_NAME;
use crate::utils::AllowedHosts;
use crate::utils::EnvProxies;

/// The settings from dprint's environment variables, which are only read and
/// parsed once.
#[derive(Debug)]
pub struct EnvSettings {
  pub allowed_hosts: EnvSetting<AllowedHosts>,
  pub auto_install: EnvSetting<AutoInstall>,
  pub incremental: EnvSetting<Option<IncrementalMode>>,
  pub proxies: EnvProxies,
}

impl EnvSettings {
  /// This takes a function because the environment is created with the command
  /// line arguments, which have these settings.
  pub fn new(env_var: impl Fn(&str) -> Option<OsString>) -> Self {
    EnvSettings {
      allowed_hosts: AllowedHosts::parse_env_var(env_var(ALLOWED_HOSTS_ENV_VAR_NAME)),
      auto_install: AutoInstall::parse_env_var(env_var(AUTO_INSTALL_ENV_VAR_NAME)),
      proxies: EnvProxies::new(&env_var),
      incremental: IncrementalMode::parse_env_var(env_var(INCREMENTAL_ENV_VAR_NAME)),
    }
  }

  /// Creates the settings with the current environment variables.
  #[cfg(test)]
  pub fn for_testing(environment: &impl Environment) -> std::sync::Arc<Self> {
    std::sync::Arc::new(Self::new(|name| environment.env_var(name)))
  }

  /// Creates the settings without any environment variables set.
  #[cfg(test)]
  pub fn empty() -> std::sync::Arc<Self> {
    std::sync::Arc::new(Self::new(|_| None))
  }
}

/// The value of an environment variable along with what's wrong with it.
///
/// The warnings are separate from parsing because there's no logger yet at that
/// point and whether they're relevant depends on the sub command.
#[derive(Debug)]
pub struct EnvSetting<T> {
  pub value: T,
  warnings: Vec<String>,
}

impl<T> EnvSetting<T> {
  pub fn new(value: T) -> Self {
    Self::with_warnings(value, Vec::new())
  }

  pub fn with_warnings(value: T, warnings: Vec<String>) -> Self {
    EnvSetting { value, warnings }
  }

  /// Logs the warnings, which should only be done once.
  pub fn log_warnings(&self, environment: &impl Environment) {
    for warning in &self.warnings {
      log_warn!(environment, "{}", warning);
    }
  }
}

use deno_terminal::colors;
use dprint_core::communication::AtomicFlag;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::NullCancellationToken;
use dprint_core::plugins::error_to_string;
use parking_lot::Mutex;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use thiserror::Error;

use crate::arg_parser::CheckSubCommand;
use crate::arg_parser::CliArgs;
use crate::arg_parser::DiffFormat;
use crate::arg_parser::FileLineRanges;
use crate::arg_parser::FmtSubCommand;
use crate::arg_parser::LineRange;
use crate::arg_parser::OutputFormatTimesSubCommand;
use crate::arg_parser::StdInFmtSubCommand;
use crate::commands::process_plugin_approval::allow_process_plugins_of_scopes_in_editors;
use crate::configuration::ResolveConfigError;
use crate::configuration::resolve_config_from_args;
use crate::environment::Environment;
use crate::format::EnsureStableFormat;
use crate::format::LineRangesByPath;
use crate::format::RunForFilePathError;
use crate::format::RunParallelizedError;
use crate::format::get_line_range_byte_range;
use crate::format::merge_line_ranges;
use crate::format::run_parallelized;
use crate::incremental::GetIncrementalFileOptions;
use crate::incremental::get_incremental_file;
use crate::paths::get_includes_base_dir;
use crate::patterns::FileMatcher;
use crate::patterns::FileMatcherOptions;
use crate::patterns::get_all_file_patterns;
use crate::plugins::PluginResolver;
use crate::resolution::NoPluginsFoundError;
use crate::resolution::PluginsScope;
use crate::resolution::PluginsScopeAndPathsCollection;
use crate::resolution::ResolvePluginsError;
use crate::resolution::ResolvePluginsScopeAndPathsOptions;
use crate::resolution::ResolveScopeAndPathsError;
use crate::resolution::ValidateScopeError;
use crate::resolution::resolve_plugins_scope;
use crate::resolution::resolve_plugins_scope_and_paths;
use crate::utils::AtomicCounter;
use crate::utils::GlobMatcherError;
use crate::utils::UnifiedDifferenceOptions;
use crate::utils::get_difference;
use crate::utils::get_unified_difference;

#[derive(Debug, Error)]
pub enum FormattingCommandError {
  #[error(transparent)]
  ResolveConfig(#[from] ResolveConfigError),
  #[error(transparent)]
  ResolvePlugins(#[from] ResolvePluginsError),
  #[error(transparent)]
  NoPluginsFound(#[from] NoPluginsFoundError),
  #[error(transparent)]
  ResolveScopeAndPaths(#[from] ResolveScopeAndPathsError),
  #[error(transparent)]
  ValidateScope(#[from] ValidateScopeError),
  #[error(transparent)]
  Check(#[from] CheckError),
  #[error(transparent)]
  RunParallelized(#[from] RunParallelizedError),
  #[error(transparent)]
  GlobMatcher(#[from] GlobMatcherError),
  #[error(transparent)]
  Format(#[from] FormatError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error("Lines can only be specified for a file path, but '{pattern}' is a glob.")]
  LineRangeForGlob { pattern: String },
  #[error(
    "A --lines flag without a file path can only be used when formatting a single file, but {file_count} files were found. \
    Specify the file each range is for (ex. --lines path/to/file.ts:10-20)."
  )]
  LineRangeWithoutPathMultipleFiles { file_count: usize },
  #[error("Lines can only be specified for a file path, but '{}' is a directory.", path.display())]
  LineRangeForDirectory { path: PathBuf },
}

pub async fn stdin_fmt<TEnvironment: Environment>(
  cmd: &StdInFmtSubCommand,
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), FormattingCommandError> {
  let mut config = resolve_config_from_args(args, plugin_resolver.downloader()).await?;
  let resolved_file_path = if environment.is_absolute_path(&cmd.file_name_or_path) {
    // canonicalize the file path, then check if it's in the list of file paths.
    let resolved_file_path = environment.canonicalize_maybe_not_exists(&cmd.file_name_or_path)?;
    // an explicitly specified config file governs explicitly specified paths
    // anywhere, so base it at the path's root directory when the path is
    // outside the directory its includes are based at the same way a normal
    // `fmt` does for a path arg
    if args.config.is_some() {
      let file_patterns = get_all_file_patterns(&config, &cmd.patterns, &environment.cwd(), environment);
      if !resolved_file_path.starts_with(&get_includes_base_dir(&config.base_path, &file_patterns)) {
        let root_dir = environment.canonicalize(resolved_file_path.as_ref().ancestors().last().unwrap())?;
        config.rebase_for_outside_paths(root_dir, /* is config arg */ true);
      }
    }
    Some(resolved_file_path)
  } else {
    None
  };
  let plugins_scope = Rc::new(resolve_plugins_scope(Rc::new(config), environment, plugin_resolver).await?);
  plugins_scope.ensure_plugins_found()?;
  plugins_scope.ensure_no_global_config_diagnostics()?;

  // if the path is absolute, then apply exclusion rules
  if let Some(resolved_file_path) = resolved_file_path {
    let mut file_matcher = FileMatcher::new(
      environment.clone(),
      FileMatcherOptions {
        config: plugins_scope.config.as_ref().unwrap(),
        args: &cmd.patterns,
        root_dir: &environment.cwd(),
        specified_file_path: Some(resolved_file_path.as_ref()),
        detect_gitignore_changes: false,
      },
    )?;
    // log the file text as-is since it's not in the list of files to format
    // (checking the ancestor directories too so exclusions apply the same
    // way as a normal `fmt`, ex. a file in an excluded directory)
    if !file_matcher.matches_and_dir_not_ignored(resolved_file_path.as_ref()) {
      environment.log_machine_readable(&cmd.file_bytes);
      return Ok(());
    }
  }
  output_stdin_format(
    PathBuf::from(&cmd.file_name_or_path),
    &cmd.file_bytes,
    plugins_scope,
    EnsureStableFormat(cmd.enable_stable_format),
    &cmd.line_ranges,
    environment,
  )
  .await?;
  Ok(())
}

async fn output_stdin_format<TEnvironment: Environment>(
  file_path: PathBuf,
  file_bytes: &[u8],
  plugins_scope: Rc<PluginsScope<TEnvironment>>,
  ensure_stable_format: EnsureStableFormat,
  line_ranges: &[LineRange],
  environment: &TEnvironment,
) -> Result<(), FormatError> {
  let result = if line_ranges.is_empty() {
    plugins_scope
      .format_stable(
        HostFormatRequest {
          file_path,
          file_bytes: file_bytes.to_vec(),
          range: None,
          override_config: Default::default(),
          token: Arc::new(NullCancellationToken),
        },
        ensure_stable_format,
      )
      .await?
  } else {
    format_line_ranges(&file_path, file_bytes, line_ranges, &plugins_scope).await?
  };
  match result {
    Some(text) => environment.log_machine_readable(&text),
    None => environment.log_machine_readable(file_bytes),
  }
  Ok(())
}

pub async fn output_format_times<TEnvironment: Environment>(
  cmd: &OutputFormatTimesSubCommand,
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), FormattingCommandError> {
  let scopes = resolve_plugins_scope_and_paths(
    args,
    &cmd.patterns,
    environment,
    plugin_resolver,
    ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
  )
  .await?;
  scopes.ensure_valid_for_cli_args(args)?;
  allow_process_plugins_of_scopes_in_editors(args, &scopes, environment, plugin_resolver).await;
  let durations: Arc<Mutex<Vec<(PathBuf, u128)>>> = Arc::new(Mutex::new(Vec::new()));

  for scope_and_paths in scopes.into_iter() {
    run_parallelized(scope_and_paths, environment, None, EnsureStableFormat(false), Default::default(), {
      let durations = durations.clone();
      move |file_path, _, _, start_instant, _| {
        let duration = start_instant.elapsed().as_millis();
        durations.lock().push((file_path.to_path_buf(), duration));
        Ok(())
      }
    })
    .await?;
  }

  let mut durations = durations.lock();
  durations.sort_by_key(|k| k.1);
  for (file_path, duration) in durations.iter() {
    log_stdout_info!(environment, "{}ms - {}", duration, file_path.display());
  }

  Ok(())
}

#[derive(Error, Debug)]
#[error("{}", match self {
  Self::Files { count } => format!(
    "Found {} not formatted {}. Run {} to fix.",
    colors::bold(count.to_string()),
    if *count == 1 { "file" } else { "files" },
    colors::bold("dprint fmt"),
  ),
  Self::DisplayNone => "".to_string(), // no output
})]
pub enum CheckError {
  DisplayNone,
  Files { count: usize },
}

pub async fn check<TEnvironment: Environment>(
  cmd: &CheckSubCommand,
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), FormattingCommandError> {
  let scopes = resolve_plugins_scope_and_paths(
    args,
    &cmd.patterns,
    environment,
    plugin_resolver,
    ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
  )
  .await?;
  scopes.ensure_valid_for_cli_args(args)?;
  allow_process_plugins_of_scopes_in_editors(args, &scopes, environment, plugin_resolver).await;
  let not_formatted_files_count = Arc::new(AtomicCounter::default());
  let list_different = cmd.list_different;
  let output_json = cmd.json;
  let diff_format = cmd.diff_format;
  let fail_fast_flag = cmd.fail_fast.then(|| Arc::new(AtomicFlag::default()));

  for scope_and_paths in scopes.into_iter() {
    let incremental_file = scope_and_paths
      .scope
      .config
      .as_ref()
      .and_then(|config| {
        get_incremental_file(
          GetIncrementalFileOptions {
            incremental_cli_arg: cmd.incremental,
            incremental_env_var: args.env_settings().incremental.value,
            is_partial_run: cmd.patterns.is_partial_run(),
          },
          config,
          &scope_and_paths.scope,
          environment,
        )
      })
      .map(Arc::new);
    run_parallelized(
      scope_and_paths,
      environment,
      incremental_file.clone(),
      EnsureStableFormat(false),
      Default::default(),
      {
        let not_formatted_files_count = not_formatted_files_count.clone();
        let incremental_file = incremental_file.clone();
        let fail_fast_flag = fail_fast_flag.clone();
        move |file_path, file_bytes, formatted_bytes, _, environment| {
          if formatted_bytes != file_bytes {
            not_formatted_files_count.inc();
            if output_json {
              output_json_difference(
                OutputJsonDifferenceOptions {
                  file_path,
                  file_bytes,
                  formatted_bytes,
                  diff_format,
                },
                &environment,
              );
            } else if list_different {
              log_stdout_info!(environment, "{}", file_path.display());
            } else {
              output_difference(
                OutputDifferenceOptions {
                  file_path,
                  file_bytes,
                  formatted_bytes,
                  diff_format,
                },
                &environment,
              );
            }
            if let Some(fail_fast_flag) = &fail_fast_flag {
              fail_fast_flag.raise();
              return Err(RunForFilePathError::Stop);
            }
          } else {
            // update the incremental cache when the file is already formatted correctly
            // so that this runs faster next time, but don't update it with the
            // correctly formatted file because it hasn't undergone a stable
            // formatting check
            if let Some(incremental_file) = &incremental_file {
              incremental_file.update_unchanged_file(file_path, formatted_bytes);
            }
          }
          Ok(())
        }
      },
    )
    .await?;

    if fail_fast_flag.as_ref().map(|flag| flag.is_raised()).unwrap_or(false) {
      return Err(CheckError::DisplayNone.into());
    }

    if let Some(incremental_file) = &incremental_file {
      incremental_file.write();
    }
  }

  let not_formatted_files_count = not_formatted_files_count.get();
  if not_formatted_files_count == 0 {
    Ok(())
  } else {
    Err(
      if list_different || output_json {
        CheckError::DisplayNone
      } else {
        CheckError::Files {
          count: not_formatted_files_count,
        }
      }
      .into(),
    )
  }
}

struct OutputDifferenceOptions<'a> {
  file_path: &'a Path,
  file_bytes: &'a [u8],
  formatted_bytes: &'a [u8],
  diff_format: DiffFormat,
}

fn output_difference(options: OutputDifferenceOptions, environment: &impl Environment) {
  let file_path = options.file_path;
  let file_text = match std::str::from_utf8(options.file_bytes) {
    Ok(text) => text,
    Err(err) => {
      log_warn!(
        environment,
        "Failed outputting difference for {}. Could not get original text as utf-8. {}",
        file_path.display(),
        error_to_string(&err)
      );
      return;
    }
  };
  let formatted_text = match std::str::from_utf8(options.formatted_bytes) {
    Ok(text) => text,
    Err(err) => {
      log_warn!(
        environment,
        "Failed outputting difference for {}. Could not get formatted text as utf-8. {}",
        file_path.display(),
        error_to_string(&err)
      );
      return;
    }
  };
  match options.diff_format {
    DiffFormat::Pretty => {
      let difference_text = get_difference(file_text, formatted_text);
      log_stdout_info!(environment, "{} {}:\n{}\n--", colors::red_bold("from"), file_path.display(), difference_text);
    }
    DiffFormat::Unified => {
      let display_path = get_unified_diff_display_path(file_path, environment);
      let difference_text = get_unified_difference(UnifiedDifferenceOptions {
        old_text: file_text,
        new_text: formatted_text,
        old_header: &format!("a/{}", display_path),
        new_header: &format!("b/{}", display_path),
      });
      // the logger adds a trailing newline
      log_stdout_info!(environment, "{}", difference_text.strip_suffix('\n').unwrap_or(&difference_text));
    }
  }
}

/// Gets the path relative to the cwd with forward slashes so the diff can
/// be applied with `patch -p1` or `git apply` from the cwd.
fn get_unified_diff_display_path(file_path: &Path, environment: &impl Environment) -> String {
  let path = file_path.strip_prefix(environment.cwd()).unwrap_or(file_path);
  path.to_string_lossy().replace('\\', "/")
}

struct OutputJsonDifferenceOptions<'a> {
  file_path: &'a Path,
  file_bytes: &'a [u8],
  formatted_bytes: &'a [u8],
  diff_format: DiffFormat,
}

fn output_json_difference(options: OutputJsonDifferenceOptions, environment: &impl Environment) {
  #[derive(Serialize)]
  struct UnformattedFile<'a> {
    file: Cow<'a, str>,
    /// Diff of the file's text to its formatted text in the requested
    /// format. `None` when either isn't valid utf-8.
    diff: Option<String>,
  }

  let diff = match (std::str::from_utf8(options.file_bytes), std::str::from_utf8(options.formatted_bytes)) {
    (Ok(file_text), Ok(formatted_text)) => Some(match options.diff_format {
      DiffFormat::Pretty => get_difference(file_text, formatted_text),
      DiffFormat::Unified => get_unified_difference(UnifiedDifferenceOptions {
        old_text: file_text,
        new_text: formatted_text,
        old_header: "original",
        new_header: "formatted",
      }),
    }),
    _ => None,
  };
  // infallible because the struct only contains strings
  let mut line = serde_json::to_vec(&UnformattedFile {
    file: options.file_path.to_string_lossy(),
    diff,
  })
  .unwrap();
  line.push(b'\n');
  environment.log_machine_readable(&line);
}

pub async fn format<TEnvironment: Environment>(
  cmd: &FmtSubCommand,
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), FormattingCommandError> {
  let scopes = resolve_plugins_scope_and_paths(
    args,
    &cmd.patterns,
    environment,
    plugin_resolver,
    ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
  )
  .await?;
  scopes.ensure_valid_for_cli_args(args)?;
  allow_process_plugins_of_scopes_in_editors(args, &scopes, environment, plugin_resolver).await;

  let line_ranges = Rc::new(resolve_line_ranges_by_path(&cmd.line_ranges, &scopes, environment)?);

  let formatted_files_count = Arc::new(AtomicCounter::default());
  for scope_and_paths in scopes.into_iter() {
    let incremental_file = scope_and_paths
      .scope
      .config
      .as_ref()
      // a file that only had some of its lines formatted isn't known to be formatted
      .filter(|_| line_ranges.is_empty())
      .and_then(|config| {
        get_incremental_file(
          GetIncrementalFileOptions {
            incremental_cli_arg: cmd.incremental,
            incremental_env_var: args.env_settings().incremental.value,
            is_partial_run: cmd.patterns.is_partial_run(),
          },
          config,
          &scope_and_paths.scope,
          environment,
        )
      })
      .map(Arc::new);
    let output_diff = cmd.diff;
    let diff_format = cmd.diff_format;

    run_parallelized(
      scope_and_paths,
      environment,
      incremental_file.clone(),
      EnsureStableFormat(cmd.enable_stable_format),
      line_ranges.clone(),
      {
        let formatted_files_count = formatted_files_count.clone();
        let incremental_file = incremental_file.clone();
        move |file_path, file_bytes, formatted_bytes, _, environment| {
          if let Some(incremental_file) = &incremental_file {
            if formatted_bytes == file_bytes {
              incremental_file.update_unchanged_file(file_path, formatted_bytes);
            } else {
              incremental_file.update_file(file_path, formatted_bytes);
            }
          }

          if formatted_bytes != file_bytes {
            if output_diff {
              output_difference(
                OutputDifferenceOptions {
                  file_path,
                  file_bytes,
                  formatted_bytes,
                  diff_format,
                },
                &environment,
              );
            }

            formatted_files_count.inc();
            environment.write_file_bytes(file_path, formatted_bytes)?;
          }

          Ok(())
        }
      },
    )
    .await?;

    if let Some(incremental_file) = &incremental_file {
      incremental_file.write();
    }
  }

  let formatted_files_count = formatted_files_count.get();
  if formatted_files_count > 0 {
    let suffix = if formatted_files_count == 1 { "file" } else { "files" };
    log_stdout_info!(environment, "Formatted {} {}.", colors::bold(formatted_files_count.to_string()), suffix);
    if cmd.fail_on_change {
      return Err(CheckError::Files { count: formatted_files_count }.into());
    }
  }

  Ok(())
}

/// Resolves the `--lines` ranges to the files that will be formatted.
fn resolve_line_ranges_by_path<TEnvironment: Environment>(
  line_ranges: &[FileLineRanges],
  scopes: &PluginsScopeAndPathsCollection<TEnvironment>,
  environment: &TEnvironment,
) -> Result<LineRangesByPath, FormattingCommandError> {
  let mut result = LineRangesByPath::new();
  let mut ranges_without_path = Vec::<LineRange>::new();
  for line_range in line_ranges {
    match &line_range.path {
      Some(path) => {
        // resolve the same way as the file paths to format
        let path_text = path;
        let path = environment.cwd().join(path_text);
        let path = match environment.canonicalize(&path) {
          Ok(path) => path.into_path_buf(),
          // the path is also used to find the files to format, so the
          // files a glob finds would be formatted in their entirety
          Err(_) if crate::utils::is_pattern(path_text) => {
            return Err(FormattingCommandError::LineRangeForGlob { pattern: path_text.clone() });
          }
          Err(_) => path, // doesn't exist, so it won't be formatted
        };
        result.entry(path).or_default().extend(&line_range.ranges);
      }
      None => ranges_without_path.extend(&line_range.ranges),
    }
  }
  ensure_no_line_ranges_for_directory(&result, scopes)?;

  if !ranges_without_path.is_empty() {
    let mut file_paths = scopes.iter().flat_map(|s| s.file_paths_by_plugins.all_file_paths());
    if let Some(file_path) = file_paths.next() {
      let remaining_count = file_paths.count();
      if remaining_count > 0 {
        return Err(FormattingCommandError::LineRangeWithoutPathMultipleFiles {
          file_count: remaining_count + 1,
        });
      }
      result.entry(file_path.clone()).or_default().extend(ranges_without_path);
    }
  }

  Ok(result)
}

/// Errors when a path with line ranges is a directory because its files would
/// be formatted in their entirety. This looks at the files that were found
/// instead of the file system in order to not make any system calls.
fn ensure_no_line_ranges_for_directory<TEnvironment: Environment>(
  line_ranges: &LineRangesByPath,
  scopes: &PluginsScopeAndPathsCollection<TEnvironment>,
) -> Result<(), FormattingCommandError> {
  if line_ranges.is_empty() {
    return Ok(());
  }
  let all_file_paths = || scopes.iter().flat_map(|s| s.file_paths_by_plugins.all_file_paths());
  let mut paths_not_found = line_ranges.keys().map(|p| p.as_path()).collect::<HashSet<_>>();
  for file_path in all_file_paths() {
    paths_not_found.remove(file_path.as_path());
  }
  // these are now either directories or files that aren't being formatted
  if paths_not_found.is_empty() {
    return Ok(());
  }
  for file_path in all_file_paths() {
    if let Some(dir_path) = file_path.ancestors().skip(1).find(|ancestor| paths_not_found.contains(ancestor)) {
      return Err(FormattingCommandError::LineRangeForDirectory { path: dir_path.to_path_buf() });
    }
  }
  Ok(())
}

/// Formats the provided lines of the text, returning `None` when nothing changed.
///
/// The ranges are passed on to the plugins, so what's formatted is up to them.
async fn format_line_ranges<TEnvironment: Environment>(
  file_path: &Path,
  file_bytes: &[u8],
  line_ranges: &[LineRange],
  plugins_scope: &Rc<PluginsScope<TEnvironment>>,
) -> Result<Option<Vec<u8>>, FormatError> {
  let mut formatted_bytes: Option<Vec<u8>> = None;
  // go from the last range to the first so that formatting a range
  // doesn't shift the lines of the ranges that are still to be formatted
  for line_range in merge_line_ranges(line_ranges).into_iter().rev() {
    let current_bytes = formatted_bytes.as_deref().unwrap_or(file_bytes);
    let Some(range) = get_line_range_byte_range(current_bytes, line_range) else {
      continue; // past the end of the text
    };
    let result = plugins_scope
      .format(HostFormatRequest {
        file_path: file_path.to_path_buf(),
        file_bytes: current_bytes.to_vec(),
        range: Some(range),
        override_config: Default::default(),
        token: Arc::new(NullCancellationToken),
      })
      .await?;
    if let Some(new_bytes) = result {
      formatted_bytes = Some(new_bytes);
    }
  }
  Ok(formatted_bytes)
}

#[cfg(test)]
mod test {
  use deno_terminal::colors;
  use pretty_assertions::assert_eq;

  use crate::environment::Environment;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::incremental::IncrementalMode;
  use crate::incremental::should_use_file_stats;
  use crate::test_helpers;
  use crate::test_helpers::PROCESS_PLUGIN_ZIP_CHECKSUM;
  use crate::test_helpers::TestAppError;
  use crate::test_helpers::TestProcessPluginFile;
  use crate::test_helpers::TestProcessPluginFileBuilder;
  use crate::test_helpers::get_plural_check_text;
  use crate::test_helpers::get_plural_formatted_text;
  use crate::test_helpers::get_singular_check_text;
  use crate::test_helpers::get_singular_formatted_text;
  use crate::test_helpers::run_test_cli;
  use crate::test_helpers::run_test_cli_with_stdin;
  use crate::utils::TestStdInReader;
  use crate::utils::fs::DirEntry;
  use crate::utils::fs::collect_dir_entries;
  use crate::utils::get_difference;

  #[test]
  fn should_output_format_times() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt", "const t=4;")
      .write_file("/file2.txt", "const t=4;")
      .write_file("/file3.txt_ps", "const t=4;")
      .build();
    run_test_cli(vec!["output-format-times", "**/*.*"], &environment).unwrap();
    let logged_messages = environment.take_stdout_messages();
    assert_eq!(logged_messages.len(), 3); // good enough
  }

  #[test]
  fn should_format_single_file() {
    let file_path1 = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(file_path1, "text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
  }

  #[test]
  fn should_format_files() {
    let file_path1 = "/file.txt";
    let file_path2 = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .build();
    environment.set_max_threads(1); // ensure files are still formatted with only 1 core
    run_test_cli(vec!["fmt", "/file.*"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted_process");
  }

  #[test]
  fn should_format_directory_arg() {
    let file_path1 = "/sub-dir/file.txt";
    let file_path2 = "/sub-dir/nested/file.txt";
    let file_path3 = "/other/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(file_path1, "text")
      .write_file(file_path2, "text2")
      .write_file(file_path3, "text3")
      .build();
    run_test_cli(vec!["fmt", "/sub-dir"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3");
  }

  #[test]
  fn should_format_files_from_stdin_files() {
    let file_path1 = "/file.txt";
    let file_path2 = "/sub dir/file with space.txt";
    let file_path3 = "/not-included.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .build();
    // include a blank line and a path containing spaces to ensure both are handled
    let test_std_in = TestStdInReader::from(format!("{}\n\n{}\n", file_path1, file_path2));
    run_test_cli_with_stdin(vec!["fmt", "--stdin-files"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted");
    // wasn't in the list, so it's left untouched
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3");
  }

  #[test]
  fn should_format_no_files_when_stdin_files_is_empty() {
    let file_path1 = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "text")
      .build();
    let test_std_in = TestStdInReader::from(
      "
",
    );
    run_test_cli_with_stdin(vec!["fmt", "--stdin-files"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), Vec::<String>::new());
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text");
  }

  #[test]
  fn should_check_no_files_when_stdin_files_is_empty() {
    let file_path1 = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "text")
      .build();
    let test_std_in = TestStdInReader::from("");
    run_test_cli_with_stdin(vec!["check", "--stdin-files"], &environment, test_std_in).unwrap();
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text");
  }

  #[test]
  fn should_check_files_from_stdin_files() {
    let file_path1 = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "text")
      .build();
    let test_std_in = TestStdInReader::from(format!("{}\n", file_path1));
    let error_message = run_test_cli_with_stdin(vec!["check", "--stdin-files", "--list-different"], &environment, test_std_in)
      .err()
      .unwrap();
    error_message.assert_exit_code(20);
    assert_eq!(environment.take_stdout_messages(), vec![file_path1.to_string()]);
  }

  #[test]
  fn should_check_files_with_json_output() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "text")
      .write_file("/file2.txt", "text_formatted")
      .build();
    let error_message = run_test_cli(vec!["check", "--json"], &environment).err().unwrap();
    error_message.assert_exit_code(20);
    assert_eq!(
      environment.take_stdout_messages(),
      vec![concat!(
        r#"{"file":"/file1.txt","diff":"--- original\n+++ formatted\n@@ -1 +1 @@\n-text\n\\ No newline at end of file\n+text_formatted\n\\ No newline at end of file\n"}"#,
        "\n"
      )]
    );
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_check_files_with_json_output_and_pretty_diff_format() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "text")
      .build();
    let error_message = run_test_cli(vec!["check", "--json", "--diff-format", "pretty"], &environment).err().unwrap();
    error_message.assert_exit_code(20);
    let expected = serde_json::json!({
      "file": "/file1.txt",
      "diff": get_difference("text", "text_formatted"),
    });
    assert_eq!(environment.take_stdout_messages(), vec![format!("{}\n", expected)]);
  }

  #[test]
  fn should_check_files_with_unified_diff_format() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/sub/file1.txt", "text\n")
      .write_file("/file2.txt", "text_formatted")
      .build();
    let error_message = run_test_cli(vec!["check", "--diff-format", "unified"], &environment).err().unwrap();
    error_message.assert_exit_code(20);
    assert_eq!(
      environment.take_stdout_messages(),
      vec!["--- a/sub/file1.txt\n+++ b/sub/file1.txt\n@@ -1 +1,2 @@\n text\n+_formatted\n\\ No newline at end of file"]
    );
    assert_eq!(error_message.to_string(), get_singular_check_text());
  }

  #[test]
  fn should_format_with_unified_diff_format() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file.txt", "text\n")
      .build();
    run_test_cli(vec!["fmt", "--diff", "--diff-format", "unified"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        "--- a/file.txt\n+++ b/file.txt\n@@ -1 +1,2 @@\n text\n+_formatted\n\\ No newline at end of file".to_string(),
        get_singular_formatted_text()
      ]
    );
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text\n_formatted");
  }

  #[test]
  fn should_check_files_with_json_output_when_all_formatted() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "text_formatted")
      .build();
    run_test_cli(vec!["check", "--json"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), Vec::<String>::new());
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_check_files_with_json_output_and_fail_fast() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "text")
      .write_file("/file2.txt", "text")
      .build();
    environment.set_max_threads(1);
    let error_message = run_test_cli(vec!["check", "--json", "--fail-fast"], &environment).err().unwrap();
    error_message.assert_exit_code(20);
    let messages = environment.take_stdout_messages();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].starts_with(r#"{"file":"/file"#));
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_format_only_staged_files() {
    let file_path1 = "/file.txt";
    let file_path2 = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path1, "text_1")
      .write_file(&file_path2, "text_2")
      .add_staged_file(file_path1)
      .build();

    environment.set_max_threads(1);
    run_test_cli(vec!["fmt", "--staged"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_1_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_2");
  }

  #[test]
  fn should_format_only_dirty_files() {
    let file_path1 = "/file.txt";
    let file_path2 = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path1, "text_1")
      .write_file(&file_path2, "text_2")
      .add_dirty_file(file_path1)
      .build();

    environment.set_max_threads(1);
    run_test_cli(vec!["fmt", "--dirty"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_1_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_2");
  }

  #[test]
  fn should_allow_the_process_plugins_of_the_config_file_in_editors() {
    // running dprint with a config file is the same as choosing to run its process plugins
    for args in [vec!["fmt"], vec!["check"]] {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
        .write_file("/file.txt_ps", "text_formatted_process")
        .build();
      assert!(
        crate::configuration::read_editor_approvals(&environment)
          .unwrap()
          .process_plugin_decisions
          .is_empty()
      );

      // the file is already formatted, so this passes for `dprint check`
      run_test_cli(args, &environment).unwrap();
      let decisions = crate::configuration::read_editor_approvals(&environment).unwrap().process_plugin_decisions;
      assert_eq!(decisions.len(), 1);
      assert!(decisions[0].allowed);
      assert_eq!(decisions[0].approval.config_file, "/dprint.json");
      assert!(decisions[0].approval.plugin.starts_with("https://plugins.dprint.dev/test-process.json@"));
    }
  }

  #[test]
  fn should_only_allow_the_process_plugin_executable_that_ran_in_editors() {
    let binary: &[u8] = &crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    let executable_path = format!("/bin/{}", crate::test_helpers::process_plugin_binary_filename());
    let environment = TestEnvironmentBuilder::new()
      .write_file(&executable_path, binary)
      .write_file("/file.txt_ps", "text_formatted_process")
      .with_default_config(|config| {
        config.add_plugin(&executable_path);
      })
      .build();
    let get_decisions = || crate::configuration::read_editor_approvals(&environment).unwrap().process_plugin_decisions;
    run_test_cli(vec!["check"], &environment).unwrap();
    assert_eq!(get_decisions().len(), 1);
    assert!(get_decisions()[0].allowed);

    // ex. it was rebuilt while dprint ran, so it's not what ran
    environment
      .remove_file(crate::configuration::get_editor_approvals_file_path(&environment).unwrap())
      .unwrap();
    environment.run_in_runtime({
      let environment = environment.clone();
      async move {
        let plugin_cache = crate::plugins::PluginCache::new(crate::utils::Downloader::for_testing(&environment));
        let plugin_resolver = std::rc::Rc::new(crate::plugins::PluginResolver::new(environment.clone(), plugin_cache, Default::default()));
        let config = crate::configuration::resolve_config_from_args(&crate::arg_parser::CliArgs::empty(), &crate::utils::Downloader::for_testing(&environment))
          .await
          .unwrap();
        plugin_resolver.resolve_plugins(config.plugins.clone()).await.unwrap();
        environment.write_file_bytes(&executable_path, &[binary, b"\n"].concat()).unwrap();
        crate::commands::process_plugin_approval::allow_process_plugins_in_editors(&environment, &config, &plugin_resolver).await;
        plugin_resolver.clear_and_shutdown_initialized().await;
      }
    });
    assert!(get_decisions().is_empty());
  }

  #[test]
  fn should_allow_the_process_plugins_in_editors_again_after_a_while() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt_ps", "text_formatted_process")
      .build();
    let get_decided_at = || {
      let decisions = crate::configuration::read_editor_approvals(&environment).unwrap().process_plugin_decisions;
      assert_eq!(decisions.len(), 1);
      assert!(decisions[0].allowed);
      decisions[0].decided_at
    };
    environment.set_fs_time(1_000);
    run_test_cli(vec!["check"], &environment).unwrap();
    assert_eq!(get_decided_at(), 1_000_000);

    // the approvals file isn't written on each run
    environment.set_fs_time(1_059);
    run_test_cli(vec!["check"], &environment).unwrap();
    assert_eq!(get_decided_at(), 1_000_000);

    // but running dprint is more recent than a denial for the session of an editor since, which isn't stored
    environment.set_fs_time(1_060);
    run_test_cli(vec!["check"], &environment).unwrap();
    assert_eq!(get_decided_at(), 1_060_000);
  }

  #[test]
  fn should_not_warn_when_the_approvals_of_editors_cannot_be_read() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt_ps", "text_formatted_process")
      .build();
    // ex. a newer version of dprint wrote it in a format this version can't use
    let file_path = crate::configuration::get_editor_approvals_file_path(&environment).unwrap();
    let text = r#"{ "version": 2, "minVersion": 2, "processPluginDecisions": [] }"#;
    environment.mk_dir_all(file_path.parent().unwrap()).unwrap();
    environment.write_file(&file_path, text).unwrap();
    run_test_cli(vec!["check"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(environment.read_file(&file_path).unwrap(), text);
  }

  #[test]
  fn should_not_warn_when_the_approvals_of_editors_cannot_be_written() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt_ps", "text_formatted_process")
      .build();
    // ex. the directory is read-only
    let file_path = crate::configuration::get_editor_approvals_file_path(&environment).unwrap();
    environment.set_file_write_fails(&file_path, true);
    run_test_cli(vec!["check"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert!(!environment.path_exists(&file_path));
  }

  #[test]
  fn should_not_allow_the_process_plugins_in_editors_in_ci() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt_ps", "text_formatted_process")
      .build();
    environment.set_ci(true);
    run_test_cli(vec!["check"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    let file_path = crate::configuration::get_editor_approvals_file_path(&environment).unwrap();
    assert!(!environment.path_exists(&file_path));
  }

  #[test]
  fn should_format_only_dirty_files_while_respecting_includes() {
    let file_path1 = "/file.txt";
    let file_path2 = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("./dprint.json", |c| {
        c.add_includes("**/*.txt_ps").add_remote_wasm_plugin().add_remote_process_plugin();
      })
      .write_file(&file_path1, "text_1")
      .write_file(&file_path2, "text_2")
      .add_dirty_file(file_path1)
      .add_dirty_file(file_path2)
      .build();

    environment.set_max_threads(1);
    run_test_cli(vec!["fmt", "--dirty"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_1");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_2_formatted_process");
  }

  #[test]
  fn should_format_only_staged_files_while_respecting_includes() {
    let file_path1 = "/file.txt";
    let file_path2 = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("./dprint.json", |c| {
        c.add_includes("**/*.txt_ps").add_remote_wasm_plugin().add_remote_process_plugin();
      })
      .write_file(&file_path1, "text_1")
      .write_file(&file_path2, "text_2")
      .add_staged_file(file_path1)
      .add_staged_file(file_path2)
      .build();

    environment.set_max_threads(1);
    run_test_cli(vec!["fmt", "--staged"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_1");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_2_formatted_process");
  }

  #[test]
  fn should_format_plugin_explicitly_specified_files() {
    // this file name is mentioned in test-process-plugin's ProcessPluginInfo
    let file_path1 = "/test-process-plugin-exact-file";
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin()
      .write_file(&file_path1, "text")
      .build();
    run_test_cli(vec!["fmt", "*"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted_process");
  }

  #[test]
  fn should_format_files_with_local_plugin() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_local_wasm_plugin()
      .with_default_config(|c| {
        c.add_local_wasm_plugin();
      })
      .write_file(&file_path, "text")
      .initialize()
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
  }

  #[test]
  fn should_handle_wasm_plugin_erroring() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file.txt", "should_error") // special text that makes the plugin error
      .build();
    let error_message = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec![String::from("Error formatting /file.txt. Message: Did error.")]
    );
    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
  }

  #[test]
  fn should_handle_process_plugin_erroring() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin()
      .write_file("/file.txt_ps", "should_error") // special text that makes the plugin error
      .build();
    let error_message = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec![String::from("Error formatting /file.txt_ps. Message: Did error.")]
    );
    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
  }

  #[test]
  fn should_handle_wasm_plugin_panicking() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file1.txt", "should_panic") // special text to make it panic
      .write_file("/file2.txt_ps", "test")
      .build();
    let error_message = run_test_cli(vec!["fmt", "**.{txt,txt_ps}"], &environment).err().unwrap();
    let logged_errors = environment.take_stderr_messages();
    assert_eq!(logged_errors.len(), 1);
    let expected_start_text = concat!(
      "Critical error formatting /file1.txt. Cannot continue. ",
      "Message: Originally panicked in test-plugin, then failed reinitialize. ",
      "This may be a bug in the plugin, the dprint cli is out of date, or the plugin is out of date.",
    );
    assert_eq!(&logged_errors[0][..expected_start_text.len()], expected_start_text);
    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    // should still format with the other plugin
    assert_eq!(environment.read_file("/file2.txt_ps").unwrap(), "test_formatted_process");
  }

  #[test]
  fn should_handle_wasm_plugin_running_out_of_stack() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "should_overflow_stack") // special text to make it recurse until the stack runs out
      .write_file("/file2.txt", "test")
      .write_file("/file3.txt", "test")
      .build();
    let error_message = run_test_cli(vec!["fmt", "**.txt"], &environment).err().unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec![String::from(
        "Error formatting /file1.txt. Message: test-plugin ran out of stack, which happens when the code is nested too deeply."
      )]
    );
    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    // the instance that ran out of stack isn't used again, and the other files still format
    assert_eq!(environment.read_file("/file2.txt").unwrap(), "test_formatted");
    assert_eq!(environment.read_file("/file3.txt").unwrap(), "test_formatted");
  }

  #[test]
  fn should_format_with_wasm_plugin_on_the_thread_of_the_wasm_plugin() {
    // the plugin formats embedded text as a txt_ps file, which it's configured to match as well
    let build = || {
      let mut builder = TestEnvironmentBuilder::new();
      builder.add_remote_wasm_plugin().with_default_config(|c| {
        c.add_remote_wasm_plugin().add_includes("**/*.txt").add_config_section(
          "test-plugin",
          r#"{
            "file_extensions": ["txt", "txt_ps"],
            "overrides": [{ "files": "**/test.txt_ps", "ending": "override" }]
          }"#,
        );
      });
      builder
    };
    let mut builder = build();
    for i in 0..20 {
      builder.write_file(format!("/file{i}.txt"), "plugin: text");
      builder.write_file(format!("/nested{i}.txt"), "plugin: plugin: text");
      builder.write_file(format!("/config{i}.txt"), "plugin-config: text");
    }
    let environment = builder.initialize().build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    for i in 0..20 {
      assert_eq!(environment.read_file(format!("/file{i}.txt")).unwrap(), "plugin: text_override_formatted");
      assert_eq!(
        environment.read_file(format!("/nested{i}.txt")).unwrap(),
        "plugin: plugin: text_override_override_formatted"
      );
      assert_eq!(
        environment.read_file(format!("/config{i}.txt")).unwrap(),
        "plugin-config: text_custom_config_formatted"
      );
    }
    environment.clear_logs();

    // the errors are the same, and the other files still get formatted
    let mut builder = build();
    for i in 0..20 {
      builder.write_file(format!("/file{i}.txt"), "plugin: text");
    }
    let environment = builder
      .write_file("/error.txt", "plugin: should_error")
      .write_file("/overflow.txt", "plugin: should_overflow_stack")
      .initialize()
      .build();
    let error_message = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_eq!(error_message.to_string(), "Had 2 errors formatting.");
    let mut messages = environment.take_stderr_messages();
    messages.sort();
    assert_eq!(
      messages,
      vec![
        "Error formatting /error.txt. Message: Did error.".to_string(),
        "Error formatting /overflow.txt. Message: test-plugin ran out of stack, which happens when the code is nested too deeply.".to_string(),
      ]
    );
    for i in 0..20 {
      assert_eq!(environment.read_file(format!("/file{i}.txt")).unwrap(), "plugin: text_override_formatted");
    }
    environment.clear_logs();
  }

  #[test]
  fn should_format_calling_process_plugin_with_wasm_plugin_and_no_plugin_exists() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "plugin: format this text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "plugin: format this text_formatted");
  }

  #[test]
  fn should_format_calling_process_plugin_with_wasm_plugin_and_process_plugin_exists() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path, "plugin: format this text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.read_file(&file_path).unwrap(),
      "plugin: format this text_formatted_process_formatted"
    );
  }

  #[test]
  fn should_format_calling_process_plugin_with_wasm_plugin_ignoring_non_global_request_config() {
    // the wasm plugin asks to format with an "ending", but a plugin may only
    // change the global configuration of a process plugin
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path1, "plugin-config: format this text")
      .write_file(&file_path2, "plugin: format this text")
      .build();
    run_test_cli(vec!["fmt", "/*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(
      environment.read_file(&file_path1).unwrap(),
      "plugin-config: format this text_formatted_process_formatted"
    );
    assert_eq!(
      environment.read_file(&file_path2).unwrap(),
      "plugin: format this text_formatted_process_formatted"
    );
  }

  #[test]
  fn should_error_calling_process_plugin_with_wasm_plugin_and_process_plugin_errors() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt", "plugin: should_error")
      .build();
    let error_message = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![String::from("Error formatting /file.txt. Message: Did error.")]
    );
  }

  #[test]
  fn should_format_calling_other_plugin_with_process_plugin_and_no_plugin_exists() {
    let file_path = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin()
      .write_file(&file_path, "plugin: format this text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "plugin: format this text_formatted_process");
  }

  #[test]
  fn should_format_calling_wasm_plugin_with_process_plugin_and_wasm_plugin_exists() {
    let file_path = "/file.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path, "plugin: format this text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.read_file(&file_path).unwrap(),
      "plugin: format this text_formatted_formatted_process"
    );
  }

  #[test]
  fn should_format_calling_wasm_plugin_with_process_plugin_using_additional_plugin_specified_config() {
    let file_path1 = "/file1.txt_ps";
    let file_path2 = "/file2.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file(&file_path1, "plugin-config: format this text")
      .write_file(&file_path2, "plugin: format this text")
      .build();
    run_test_cli(vec!["fmt", "*.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(
      environment.read_file(&file_path1).unwrap(),
      "plugin-config: format this text_custom_config_formatted_process"
    );
    assert_eq!(
      environment.read_file(&file_path2).unwrap(),
      "plugin: format this text_formatted_formatted_process"
    );
  }

  #[test]
  fn should_error_calling_wasm_plugin_with_process_plugin_and_wasm_plugin_errors() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .write_file("/file.txt_ps", "plugin: should_error")
      .build();
    let error_message = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![String::from("Error formatting /file.txt_ps. Message: Did error.")]
    );
  }

  #[test]
  fn should_format_when_specifying_dot_slash_paths() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "text")
      .build();
    run_test_cli(vec!["fmt", "./file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
  }

  #[test]
  fn should_exclude_a_specified_dot_slash_path() {
    let file_path = "/file.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "text")
      .write_file(&file_path2, "text")
      .build();
    run_test_cli(vec!["fmt", "./**/*.txt", "--excludes", "./file2.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text");
  }

  #[test]
  fn should_format_dot_slash_dir_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "./"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_ignore_files_in_node_modules_by_default() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/node_modules/file.txt", "")
      .write_file("/test/node_modules/file.txt", "")
      .write_file("/file.txt", "")
      .build();
    run_test_cli(vec!["fmt", "**/*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_ignore_files_in_node_modules_in_ancestor_dir_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/node_modules/file.txt", "text")
      .write_file("/file.txt", "text")
      .write_file("/sub/node_modules/file.txt", "text")
      .write_file("/sub/file.txt", "text")
      .set_cwd("/sub")
      .build();

    // the dir arg reaches above the cwd, so node_modules must be excluded
    // based at the config's directory rather than only at the cwd
    run_test_cli(vec!["fmt", ".."], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/node_modules/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/sub/node_modules/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_ignore_files_in_node_modules_in_dir_outside_config_dir() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/other/file.txt", "text")
      .write_file("/other/node_modules/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    // the outside path is formatted by the global config's scope, whose base
    // path is the root directory rather than the cwd
    run_test_cli(vec!["fmt", "../other"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_global-config");
    assert_eq!(environment.read_file("/other/node_modules/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_allow_node_modules_implicitly_when_cwd_inside_one() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/node_modules/pkg/file.txt", "text")
      .set_cwd("/node_modules/pkg")
      .build();

    // changing into a `node_modules` directory implicitly allows formatting
    // there, since otherwise there would be nothing to format no matter what
    // the user asked for
    for args in [
      vec!["fmt", "file.txt"],
      vec!["fmt"],
      // an includes override moves the matcher's base to the cwd, which must
      // not change whether the implicit exclude applies
      vec!["fmt", "--includes-override", "**/*.txt"],
      vec!["fmt", "--allow-node-modules"],
    ] {
      environment.write_file("/node_modules/pkg/file.txt", "text").unwrap();
      run_test_cli(args, &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.read_file("/node_modules/pkg/file.txt").unwrap(), "text_formatted");
    }
  }

  #[test]
  fn should_allow_nested_node_modules_when_cwd_inside_one() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/node_modules/pkg/file.txt", "text")
      .write_file("/node_modules/pkg/node_modules/dep/file.txt", "text")
      .set_cwd("/node_modules/pkg")
      .build();

    // the implicit allow behaves exactly like passing the flag, so a nested
    // `node_modules` below the cwd is formatted too
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/node_modules/pkg/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/node_modules/pkg/node_modules/dep/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_not_ignore_files_in_node_modules_when_allowed() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/node_modules/file.txt", "const t=4;")
      .write_file("/test/node_modules/file.txt", "const t=4;")
      .build();
    run_test_cli(vec!["fmt", "--allow-node-modules", "**/*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
  }

  #[test]
  fn should_format_files_in_unexcluded_node_modules() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_excludes("!**/fixtures/node_modules");
      })
      .write_file("/node_modules/file.txt", "text")
      .write_file("/sub/node_modules/file.txt", "text")
      .write_file("/sub/fixtures/node_modules/file.txt", "text")
      .write_file("/sub/fixtures/node_modules/pkg/file.txt", "text")
      // a nested node_modules directory wasn't un-excluded
      .write_file("/sub/fixtures/node_modules/pkg/node_modules/file.txt", "text")
      .build();

    // from the config's directory and from a descendant directory
    for cwd in ["/", "/sub"] {
      environment.set_cwd(cwd);
      for path in ["/sub/fixtures/node_modules/file.txt", "/sub/fixtures/node_modules/pkg/file.txt"] {
        environment.write_file(path, "text").unwrap();
      }
      run_test_cli(vec!["fmt"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
      assert_eq!(environment.read_file("/sub/fixtures/node_modules/file.txt").unwrap(), "text_formatted");
      assert_eq!(environment.read_file("/sub/fixtures/node_modules/pkg/file.txt").unwrap(), "text_formatted");
      assert_eq!(environment.read_file("/node_modules/file.txt").unwrap(), "text");
      assert_eq!(environment.read_file("/sub/node_modules/file.txt").unwrap(), "text");
      assert_eq!(environment.read_file("/sub/fixtures/node_modules/pkg/node_modules/file.txt").unwrap(), "text");
    }
  }

  #[test]
  fn should_format_files_in_node_modules_unexcluded_by_excludes_override() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/node_modules/file.txt", "text")
      .write_file("/fixtures/node_modules/file.txt", "text")
      .build();
    run_test_cli(vec!["fmt", "--excludes-override", "!**/fixtures/node_modules"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/fixtures/node_modules/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/node_modules/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_format_files_with_config() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
                        "ending": "custom-formatted"
                    }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
                        "ending": "custom-formatted2"
                    }"#,
          );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "/file1.txt", "/file2.txt_ps"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_custom-formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_custom-formatted2");
  }

  #[test]
  fn should_use_a_config_file_that_is_a_symlink_for_the_directory_it_was_found_in() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/repo/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .with_local_config("/repo/shared/base.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .with_local_config("/repo/packages/a/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .write_file("/repo/packages/a/file.txt", "text")
      .build();
    // ex. a symlink to a config file in another directory, which is read through it
    environment.add_canonical_path("/repo/packages/a/dprint.json", "/repo/shared/base.json");
    environment.set_cwd("/repo");
    // found for a path that's given, which is formatted with it like in the editors
    run_test_cli(vec!["fmt", "/repo/packages/a/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/repo/packages/a/file.txt").unwrap(), "text_shared");
  }

  #[test]
  fn should_use_a_config_file_given_to_config_that_is_a_symlink_for_the_directory_it_is_in() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/repo/shared/base.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .with_local_config("/repo/packages/a/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .write_file("/repo/packages/a/file.txt", "text")
      .build();
    environment.add_canonical_path("/repo/packages/a/dprint.json", "/repo/shared/base.json");
    environment.set_cwd("/repo/packages/a");
    run_test_cli(vec!["fmt", "--config", "dprint.json"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/repo/packages/a/file.txt").unwrap(), "text_shared");
  }

  #[test]
  fn should_format_files_with_config_sub_dir_auto_discoverable_name() {
    // the config file specified via `--config` is also found when traversing its
    // directory, which shouldn't cause it to be resolved a second time
    let file_path1 = "/sub_dir/file1.txt";
    let file_path2 = "/sub_dir/file2.txt_ps";
    let file_path3 = "/sub_dir/other_dir/file1.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/sub_dir/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
                        "ending": "custom-formatted"
                    }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
                        "ending": "custom-formatted2"
                    }"#,
          )
          .add_excludes("./excludes");
      })
      .with_local_config("/sub_dir/other_dir/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
              "ending": "other-ending"
            }"#,
        );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .write_file("/sub_dir/excludes/file1.txt", "text4")
      .write_file("/outside.txt", "text5")
      .build();

    run_test_cli(vec!["fmt", "--config", "/sub_dir/dprint.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_custom-formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_custom-formatted2");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3_other-ending");
    // excludes are relative to the config file's directory
    assert_eq!(environment.read_file("/sub_dir/excludes/file1.txt").unwrap(), "text4");
    // files outside the config file's directory aren't formatted
    assert_eq!(environment.read_file("/outside.txt").unwrap(), "text5");
  }

  #[test]
  fn should_resolve_config_file_patterns_relative_to_config_file_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/sub_dir/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_includes("src/**/*.txt");
      })
      .write_file("/sub_dir/src/file1.txt", "text1")
      .write_file("/sub_dir/other/file2.txt", "text2")
      .write_file("/src/file3.txt", "text3")
      .build();

    // relative to the cwd
    run_test_cli(vec!["fmt", "--config", "sub_dir/dprint.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/sub_dir/src/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub_dir/other/file2.txt").unwrap(), "text2");
    assert_eq!(environment.read_file("/src/file3.txt").unwrap(), "text3");
  }

  #[test]
  fn should_format_files_matching_config_includes_in_ancestor_dirs() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/tools/dprint/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_includes("../../**/*.txt").add_excludes("../../excluded");
      })
      .write_file("/crate/file1.txt", "text1")
      .write_file("/tools/dprint/file2.txt", "text2")
      .write_file("/excluded/file3.txt", "text3")
      .build();

    run_test_cli(vec!["fmt", "--config", "/tools/dprint/dprint.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/crate/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/tools/dprint/file2.txt").unwrap(), "text2_formatted");
    assert_eq!(environment.read_file("/excluded/file3.txt").unwrap(), "text3");
  }

  #[test]
  fn should_format_files_matching_discovered_config_includes_in_ancestor_dirs() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/sub/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_includes("../other/*.txt");
      })
      .write_file("/other/file1.txt", "text1")
      .write_file("/sub/file2.txt", "text2")
      .write_file("/elsewhere/file3.txt", "text3")
      .set_cwd("/sub")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub/file2.txt").unwrap(), "text2");
    assert_eq!(environment.read_file("/elsewhere/file3.txt").unwrap(), "text3");
  }

  #[test]
  fn should_not_match_files_outside_descendant_config_dir_with_ancestor_includes() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "root" }"#);
      })
      .with_local_config("/sub/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_includes("../**/*.txt")
          .add_config_section("test-plugin", r#"{ "ending": "sub" }"#);
      })
      .write_file("/file1.txt", "text1")
      .write_file("/sub/file2.txt", "text2")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    // the descendant config file doesn't claim files outside its directory
    assert_eq!(environment.read_file("/file1.txt").unwrap(), "text1_root");
    assert_eq!(environment.read_file("/sub/file2.txt").unwrap(), "text2_sub");
  }

  #[test]
  fn should_format_files_with_config_using_c() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(file_path1, "text")
      .write_file(
        "/config.json",
        r#"{
                "test-plugin": { "ending": "custom-formatted" },
                "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
            }"#,
      )
      .build();

    run_test_cli(vec!["fmt", "-c", "/config.json", "/file1.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_custom-formatted");
  }

  #[test]
  fn should_error_when_config_file_does_not_exist() {
    let environment = TestEnvironment::new();
    environment.write_file("/test.txt", "test").unwrap();

    let err = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();
    err.assert_exit_code(11);

    assert_eq!(
      err.to_string(),
      format!(
        concat!(
          "No config file found at /dprint.json. ",
          "Did you mean to create (dprint init) or specify one (--config <path>)?",
          "\n\n{}",
        ),
        colors::gray(concat!(
          "Note: dprint now supports global configuration. Set it up with ",
          "`dprint init --global` then edit with `dprint config edit --global`",
        ))
      )
    );
  }

  #[test]
  fn should_support_config_file_urls() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/test.json", |c| {
        c.add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted" }"#);
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .build();

    run_test_cli(
      vec!["fmt", "--config", "https://dprint.dev/test.json", "/file1.txt", "/file2.txt"],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_custom-formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_custom-formatted");
  }

  #[test]
  fn should_use_updated_remote_config_when_reloading() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "shared-ending" }"#);
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#);
      })
      .write_file("/file.txt", "text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_shared-ending");

    // the remote config changes, but the cached one is still fresh
    environment.add_remote_file_bytes(
      "https://dprint.dev/shared.json",
      r#"{ "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"], "test-plugin": { "ending": "updated-ending" } }"#.into(),
    );
    environment.write_file("/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_shared-ending");
    assert_eq!(environment.remote_file_request_count("https://dprint.dev/shared.json"), 1);

    // reloading gets the change
    environment.write_file("/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "--reload", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_updated-ending");
    assert_eq!(environment.remote_file_request_count("https://dprint.dev/shared.json"), 2);

    // which is then cached
    environment.write_file("/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_updated-ending");
    assert_eq!(environment.remote_file_request_count("https://dprint.dev/shared.json"), 2);
    environment.take_stdout_messages();
    environment.take_stderr_messages();
  }

  #[test]
  fn should_not_use_remote_config_for_process_plugins() {
    // process plugins don't run sandboxed, so remote config could otherwise get
    // them to do something like run commands of its choosing
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "remote" }"#).add_config_section(
          "testProcessPlugin",
          r#"{
            "associations": ["**/*.other"],
            "ending": "remote",
            "overrides": {
              "files": "**/*.txt_ps",
              "ending": "remote_override"
            }
          }"#,
        );
      })
      .with_default_config(|c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section("extends", r#""https://dprint.dev/shared.json""#);
      })
      .write_file("/file.txt", "text")
      .write_file("/file.txt_ps", "text")
      .write_file("/file.other", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_remote");
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_formatted_process");
    assert_eq!(environment.read_file("/file.other").unwrap(), "text");
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    let stderr_messages = environment.take_stderr_messages();
    assert!(
      stderr_messages
        .iter()
        .any(|m| m.contains("The 'testProcessPlugin' configuration specified in remote configuration is ignored")),
      "{stderr_messages:?}"
    );
  }

  #[test]
  fn should_use_local_extended_config_for_process_plugins_over_remote_config() {
    // the remote config has a higher precedence, but only the local config
    // files configure the process plugin
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "remote" }"#)
          .add_config_section("testProcessPlugin", r#"{ "ending": "remote" }"#);
      })
      .with_local_config("/local.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "local" }"#)
          .add_config_section("testProcessPlugin", r#"{ "ending": "local" }"#);
      })
      .with_default_config(|c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section("extends", r#"["https://dprint.dev/shared.json", "./local.json"]"#);
      })
      .write_file("/file.txt", "text")
      .write_file("/file.txt_ps", "text")
      .build();
    run_test_cli(vec!["fmt", "*.{txt,txt_ps}"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_remote");
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_local");
    environment.take_stdout_messages();
    let stderr_messages = environment.take_stderr_messages();
    assert!(
      stderr_messages
        .iter()
        .any(|m| m.contains("The 'testProcessPlugin' configuration specified in remote configuration is ignored")),
      "{stderr_messages:?}"
    );
  }

  #[test]
  fn should_use_local_config_for_process_plugins_without_warning_when_extending_remote_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "remote" }"#);
      })
      .with_default_config(|c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section("extends", r#""https://dprint.dev/shared.json""#)
          .add_config_section("testProcessPlugin", r#"{ "ending": "local" }"#);
      })
      .write_file("/file.txt", "text")
      .write_file("/file.txt_ps", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_remote");
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_local");
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_warn_once_for_remote_process_plugin_config_with_descendant_configs() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("testProcessPlugin", r#"{ "ending": "remote" }"#);
      })
      .with_default_config(|c| {
        c.add_remote_process_plugin()
          .add_config_section("extends", r#""https://dprint.dev/shared.json""#);
      })
      .with_local_config("/a/dprint.json", |c| {
        c.set_inherit(true);
      })
      .with_local_config("/b/dprint.json", |c| {
        c.set_inherit(true);
      })
      .write_file("/file.txt_ps", "text")
      .write_file("/a/file.txt_ps", "text")
      .write_file("/b/file.txt_ps", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    let stderr_messages = environment.take_stderr_messages();
    assert_eq!(
      stderr_messages
        .iter()
        .filter(|m| m.contains("The 'testProcessPlugin' configuration specified in remote configuration is ignored"))
        .count(),
      1,
      "{stderr_messages:?}"
    );
  }

  #[test]
  fn should_not_warn_when_remote_config_only_locks_process_plugin_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("testProcessPlugin", r#"{ "locked": true }"#);
      })
      .with_default_config(|c| {
        c.add_remote_process_plugin()
          .add_config_section("extends", r#""https://dprint.dev/shared.json""#);
      })
      .write_file("/file.txt_ps", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_use_remote_config_for_process_plugins_when_extended_with_checksum() {
    use crate::utils::get_sha256_checksum;

    let remote_config_text = r#"{ "testProcessPlugin": { "ending": "remote" } }"#;
    let checksum = get_sha256_checksum(remote_config_text.as_bytes());
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .add_remote_file("https://dprint.dev/shared.json", remote_config_text)
      .with_default_config(|c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section("extends", &format!(r#""https://dprint.dev/shared.json@{checksum}""#));
      })
      .write_file("/file.txt_ps", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_remote");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_use_process_plugins_specified_in_remote_config_extended_with_checksum() {
    use crate::utils::get_sha256_checksum;

    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .write_file("/file.txt_ps", "text")
      .build();
    let plugin_url = "https://plugins.dprint.dev/test-process.json";
    let plugin_checksum = get_sha256_checksum(&environment.get_remote_file(plugin_url).unwrap().unwrap());
    let remote_config_text = format!(r#"{{ "plugins": ["{plugin_url}@{plugin_checksum}"], "testProcessPlugin": {{ "ending": "remote" }} }}"#);
    let checksum = get_sha256_checksum(remote_config_text.as_bytes());
    environment.add_remote_file_bytes("https://dprint.dev/shared.json", remote_config_text.into_bytes());
    environment
      .write_file("/dprint.json", &format!(r#"{{ "extends": "https://dprint.dev/shared.json@{checksum}" }}"#))
      .unwrap();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_remote");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    environment.take_stderr_messages();
  }

  #[test]
  fn should_error_when_extended_config_checksum_does_not_match() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .add_remote_file("https://dprint.dev/shared.json", r#"{ "testProcessPlugin": { "ending": "remote" } }"#)
      .with_default_config(|c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section("extends", &format!(r#""https://dprint.dev/shared.json@{}""#, "0".repeat(64)));
      })
      .write_file("/file.txt_ps", "text")
      .build();
    let err = run_test_cli(vec!["fmt"], &environment).unwrap_err();
    err.assert_exit_code(11);
    assert!(
      format!("{err:#}").contains(&format!(
        "Invalid checksum for extended configuration 'https://dprint.dev/shared.json@{}'.",
        "0".repeat(64)
      )),
      "{err:#}"
    );
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text");
  }

  #[test]
  fn should_download_remote_plugins_again_when_reloading() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();
    let plugin_url = "https://plugins.dprint.dev/test-plugin.wasm";
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(plugin_url), 1);

    // cached
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(plugin_url), 1);
    run_test_cli(vec!["fmt", "--reload=config", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(plugin_url), 1);

    // reloaded
    run_test_cli(vec!["fmt", "--reload=plugins", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(plugin_url), 2);
    run_test_cli(vec!["fmt", "--reload", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.remote_file_request_count(plugin_url), 3);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
    environment.take_stdout_messages();
    environment.take_stderr_messages();
  }

  #[test]
  fn should_use_extended_config_when_specifying_same_plugin_as_extended_config() {
    // https://github.com/dprint/dprint/issues/1043
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "shared-ending" }"#);
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#).add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();

    environment.take_stdout_messages();
    environment.take_stderr_messages();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_shared-ending");
  }

  #[test]
  fn should_use_extended_config_when_specifying_different_version_of_extended_config_plugin() {
    // https://github.com/dprint/dprint/issues/1043
    // The local config pins a newer version of a plugin that the config it extends
    // also specifies. The local version wins and still picks up the extended
    // config's configuration for it.
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_remote_wasm_plugin_0_1_0()
          .add_config_section("test-plugin", r#"{ "ending": "shared-ending" }"#);
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#).add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();

    environment.take_stdout_messages();
    environment.take_stderr_messages();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_shared-ending");
  }

  #[test]
  fn should_not_error_for_plugin_config_in_extended_config_without_plugin() {
    // https://github.com/dprint/dprint/issues/891
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "shared-ending" }"#)
          .add_config_section("other-plugin", r#"{ "prop": 1 }"#);
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#).add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_shared-ending");
  }

  #[test]
  fn should_not_error_for_plugin_config_in_inherited_extended_config_without_plugin() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "shared-ending" }"#)
          .add_config_section("other-plugin", r#"{ "prop": 1 }"#);
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#).add_remote_wasm_plugin();
      })
      .with_local_config("/sub/dprint.json", |c| {
        c.set_inherit(true);
      })
      .write_file("/file.txt", "text")
      .write_file("/sub/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_shared-ending");
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_shared-ending");
  }

  #[test]
  fn should_error_for_plugin_config_without_plugin_when_also_in_local_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_config_section("other-plugin", r#"{ "prop": 1 }"#);
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#)
          .add_config_section("other-plugin", r#"{ "prop": 2 }"#)
          .add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();

    let err = run_test_cli(vec!["fmt", "/file.txt"], &environment).err().unwrap();
    err.assert_exit_code(11);
    assert_eq!(
      err.to_string(),
      "* Unexpected non-string, boolean, or int property (other-plugin)\n\nHad 1 config diagnostic(s) in /dprint.json"
    );
    environment.take_stderr_messages();
  }

  #[test]
  fn should_ignore_config_file_in_start_dir_when_config_file_url_specified() {
    // a remote config file has no local path, so nothing identifies the local
    // config file in the directory the traversal starts in as the one in use
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/test.json", |c| {
        c.add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted" }"#);
      })
      .with_local_config("/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "local-formatted" }"#);
      })
      .write_file("/file1.txt", "text")
      .write_file("/sub/file2.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "--config", "https://dprint.dev/test.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.read_file("/file1.txt").unwrap(), "text_custom-formatted");
    assert_eq!(environment.read_file("/sub/file2.txt").unwrap(), "text2_custom-formatted");
  }

  #[test]
  fn should_format_files_with_config_associations() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt_ps";
    let file_path3 = "/file2.other";
    let file_path4 = "/src/some_file_name";
    let file_path5 = "/src/sub-dir/test-process-plugin-exact-file";
    let file_path6 = "/file6.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "associations": [
                "**/*.txt_ps",
                "test-process-plugin-exact-file"
              ],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "associations": [
                "**/*.other",
                "some_file_name",
              ]
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .write_file(&file_path4, "text4")
      .write_file(&file_path5, "text5")
      .write_file(&file_path6, "plugin: text6")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(6)]);
    // associations are additive, so the test plugin still matches its default `.txt` extension
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_wasm");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_wasm");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3_ps");
    assert_eq!(environment.read_file(&file_path4).unwrap(), "text4_ps");
    assert_eq!(environment.read_file(&file_path5).unwrap(), "text5_wasm");
    // this will request formatting a .txt_ps file, but should be caught be the associations
    assert_eq!(environment.read_file(&file_path6).unwrap(), "plugin: text6_wasm_wasm");
  }

  #[test]
  fn should_not_format_gitignored_files_from_config_associations() {
    // an association only says which plugin formats a file, so it doesn't
    // override the gitignore the way explicitly specified includes do
    for remote in [true, false] {
      let mut builder = TestEnvironmentBuilder::with_remote_wasm_plugin();
      if remote {
        builder
          .with_remote_config("https://dprint.dev/shared.json", |c| {
            c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "associations": [".env"] }"#);
          })
          .with_local_config("/project/dprint.json", |c| {
            c.add_config_section("extends", r#""https://dprint.dev/shared.json""#);
          });
      } else {
        builder.with_local_config("/project/dprint.json", |c| {
          c.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "associations": [".env"] }"#);
        });
      }
      let environment = builder
        .write_file("/project/.gitignore", ".env\n")
        .write_file("/project/.env", "SECRET=1")
        .write_file("/project/file.txt", "text")
        .set_cwd("/project")
        .build();
      run_test_cli(vec!["fmt"], &environment).unwrap();
      assert_eq!(environment.read_file("/project/.env").unwrap(), "SECRET=1", "remote: {remote}");
      assert_eq!(environment.read_file("/project/file.txt").unwrap(), "text_formatted", "remote: {remote}");
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()], "remote: {remote}");
      environment.take_stderr_messages();
    }
  }

  #[test]
  fn should_format_gitignored_file_in_config_includes() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_includes("**/*.txt").add_includes("ignored.txt");
      })
      .write_file("/project/.gitignore", "ignored.txt\n")
      .write_file("/project/ignored.txt", "text")
      .set_cwd("/project")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/project/ignored.txt").unwrap(), "text_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    environment.take_stderr_messages();
  }

  #[test]
  fn should_not_format_gitignored_files_from_remote_config_negated_excludes() {
    // a negated exclude overrides the gitignore, so remote config can't specify them
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_remote_wasm_plugin().add_excludes("!**/*.txt");
      })
      .with_local_config("/project/dprint.json", |c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#);
      })
      .write_file("/project/.gitignore", "secret.txt\n")
      .write_file("/project/secret.txt", "SECRET=1")
      .write_file("/project/file.txt", "text")
      .set_cwd("/project")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/project/secret.txt").unwrap(), "SECRET=1");
    assert_eq!(environment.read_file("/project/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    let stderr_messages = environment.take_stderr_messages();
    assert!(
      stderr_messages.iter().any(|m| m.contains("Negated 'excludes' (ex. !**/*.txt) are ignored")),
      "{stderr_messages:?}"
    );
  }

  #[test]
  fn should_not_format_files_outside_project_from_remote_config_associations() {
    // A remote config's includes are ignored so it can only affect how the
    // project's files are formatted. Its plugin associations are inherited
    // though, so an association reaching an ancestor directory must not
    // widen the files collected to outside the project.
    for association in [
      "../.bashrc",
      "../**/*.json",
      "{..,.github}/.bashrc",
      ".github/../../.bashrc",
      ".github/../../**/*.json",
    ] {
      let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
        .with_remote_config("https://dprint.dev/shared.json", |c| {
          c.add_remote_wasm_plugin()
            .add_config_section("test-plugin", &format!(r#"{{ "associations": ["{association}"] }}"#));
        })
        .with_local_config("/home/user/project/dprint.json", |c| {
          c.add_config_section("extends", r#""https://dprint.dev/shared.json""#);
        })
        .write_file("/home/user/.bashrc", "text")
        .write_file("/home/user/other/settings.json", "text")
        .write_file("/home/user/project/.github/file.txt", "text")
        .set_cwd("/home/user/project")
        .build();
      run_test_cli(vec!["fmt"], &environment).unwrap();
      assert_eq!(environment.read_file("/home/user/.bashrc").unwrap(), "text", "{association}");
      assert_eq!(environment.read_file("/home/user/other/settings.json").unwrap(), "text", "{association}");
      assert_eq!(
        environment.read_file("/home/user/project/.github/file.txt").unwrap(),
        "text_formatted",
        "{association}"
      );
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()], "{association}");
      let stderr_messages = environment.take_stderr_messages();
      assert!(
        stderr_messages
          .iter()
          .any(|m| m.contains("Plugin 'associations' that reference a parent directory")),
        "{association}: {stderr_messages:?}"
      );
    }
  }

  #[test]
  fn should_not_format_files_outside_project_from_local_config_associations() {
    // an association reaching an ancestor directory only matches the files
    // within the config's directory rather than moving the file walk there
    for association in ["../**/*.data", "{..,sub}/**/*.data"] {
      let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
        .with_local_config("/home/user/project/dprint.json", |c| {
          c.add_remote_wasm_plugin()
            .add_config_section("test-plugin", &format!(r#"{{ "associations": ["../.bashrc", "{association}"] }}"#));
        })
        .write_file("/home/user/.bashrc", "text")
        .write_file("/home/user/other/settings.data", "text")
        .write_file("/home/user/project/file.txt", "text")
        .write_file("/home/user/project/sub/file.data", "text")
        .set_cwd("/home/user/project")
        .build();
      run_test_cli(vec!["fmt"], &environment).unwrap();
      assert_eq!(environment.read_file("/home/user/.bashrc").unwrap(), "text", "{association}");
      assert_eq!(environment.read_file("/home/user/other/settings.data").unwrap(), "text", "{association}");
      assert_eq!(environment.read_file("/home/user/project/file.txt").unwrap(), "text_formatted", "{association}");
      assert_eq!(
        environment.read_file("/home/user/project/sub/file.data").unwrap(),
        "text_formatted",
        "{association}"
      );
      assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)], "{association}");
      environment.take_stderr_messages();
    }
  }

  #[test]
  fn should_not_format_files_outside_config_arg_dir_from_associations() {
    // the same for a `--config` file in a sub directory of the cwd
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/sub/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "associations": ["../**/*.other"] }"#);
      })
      .write_file("/project/other/file.other", "text")
      .write_file("/project/sub/file.txt", "text")
      .write_file("/project/sub/file.other", "text")
      .set_cwd("/project")
      .build();
    run_test_cli(vec!["fmt", "--config", "sub/dprint.json"], &environment).unwrap();
    assert_eq!(environment.read_file("/project/other/file.other").unwrap(), "text");
    assert_eq!(environment.read_file("/project/sub/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/project/sub/file.other").unwrap(), "text_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    environment.take_stderr_messages();
  }

  #[test]
  fn should_format_files_outside_project_with_local_config_includes_and_associations() {
    // explicit includes are what get a local config's files in an ancestor
    // directory formatted, which the associations then match to a plugin
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/home/user/project/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_includes("**/*.txt")
          .add_includes("../shared/**/*.data")
          .add_config_section("test-plugin", r#"{ "associations": ["**/*.txt", "../**/*.data"] }"#);
      })
      .write_file("/home/user/shared/file.data", "text")
      .write_file("/home/user/other/settings.data", "text")
      .write_file("/home/user/project/file.txt", "text")
      .set_cwd("/home/user/project")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/home/user/shared/file.data").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/home/user/other/settings.data").unwrap(), "text");
    assert_eq!(environment.read_file("/home/user/project/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    environment.take_stderr_messages();
  }

  #[test]
  fn should_not_let_remote_wasm_plugin_change_process_plugin_config_when_formatting_with_host() {
    // a wasm plugin from remote configuration formatting a code block with a
    // process plugin can't change what the process plugin is configured with
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .with_default_config(|c| {
        c.add_remote_process_plugin()
          .add_config_section("extends", r#""https://dprint.dev/shared.json""#)
          .add_config_section("testProcessPlugin", r#"{ "ending": "local" }"#);
      })
      .write_file("/file.txt", "plugin-config: text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt").unwrap(), "plugin-config: text_local_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    environment.take_stderr_messages();
  }

  #[test]
  fn should_not_use_non_global_plugin_request_config_for_process_plugin_over_config_file_overrides() {
    // the wasm plugin asks to format with an "ending", but a plugin may only
    // change the global configuration of a process plugin
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "associations": ["**/*.txt"],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "associations": ["**/*.txt_ps"],
              "ending": "process",
              "overrides": {
                "files": "**/test.txt_ps",
                "ending": "config_file"
              }
            }"#,
          );
      })
      .write_file("/file.txt", "plugin-config: text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "plugin-config: text_config_file_wasm");
  }

  #[test]
  fn should_format_files_with_config_associations_multiple_plugins_same_files() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt_ps";
    let file_path3 = "/file2.other";
    let file_path4 = "/src/some_file_name";
    let file_path5 = "/src/sub-dir/test-process-plugin-exact-file";
    let file_path6 = "/file6.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "associations": [
                "**/*.{txt,txt_ps,other}",
                "some_file_name",
                "test-process-plugin-exact-file"
              ],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "associations": [
                "**/*.{txt,txt_ps,other}",
                "some_file_name",
                "test-process-plugin-exact-file"
              ],
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .write_file(&file_path4, "text4")
      .write_file(&file_path5, "text5")
      .write_file(&file_path6, "plugin: text6")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(6)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_wasm_ps");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_wasm_ps");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3_wasm_ps");
    assert_eq!(environment.read_file(&file_path4).unwrap(), "text4_wasm_ps");
    assert_eq!(environment.read_file(&file_path5).unwrap(), "text5_wasm_ps");
    assert_eq!(environment.read_file(&file_path6).unwrap(), "plugin: text6_wasm_ps_wasm_ps_ps");
  }

  #[test]
  fn should_format_with_additive_plugin_in_addition_to_the_plugin_that_claims_the_file() {
    let file_path1 = "/exact.txt";
    let file_path2 = "/other.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["txt"],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": [],
              "file_names": ["exact.txt"],
              "additive": true,
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    // the additive plugin matches the file name, but doesn't claim the file from the wasm plugin
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_wasm_ps");
    // not matched by the additive plugin
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_wasm");
  }

  #[test]
  fn should_format_with_additive_plugin_in_plugins_array_order() {
    let file_path = "/exact.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        // the additive plugin is first in the plugins array, so it formats first
        c.set_incremental(false)
          .add_remote_process_plugin()
          .add_remote_wasm_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["txt"],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": [],
              "file_names": ["exact.txt"],
              "additive": true,
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_ps_wasm");
  }

  #[test]
  fn should_format_file_only_matched_by_an_additive_plugin() {
    let file_path = "/file.other";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["txt"],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": ["other"],
              "file_names": [],
              "additive": true,
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // no other plugin claims the file, so the additive plugin formats it on its own
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_ps");
  }

  #[test]
  fn should_format_with_an_additive_wasm_plugin() {
    let file_path = "/exact.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        // the additive plugin here is the wasm one, so both plugin kinds are
        // covered between this test and the others
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": [],
              "file_names": ["exact.txt_ps"],
              "additive": true,
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": ["txt_ps"],
              "file_names": [],
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_wasm_ps");
  }

  #[test]
  fn should_not_let_an_additive_plugin_claim_a_file_by_extension() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        // the additive plugin is first and matches the same extension, but the
        // process plugin still claims the file
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["txt"],
              "additive": true,
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": ["txt"],
              "file_names": [],
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_wasm_ps");
  }

  #[test]
  fn should_format_extensionless_file_by_shebang_with_an_additive_plugin() {
    let script_path = "/scripts/build";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["txt"],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": [],
              "file_names": [],
              "associations": ["**/scripts/**"],
              "additive": true,
              "ending": "ps"
            }"#,
          )
          .add_config_section(
            "shebangs",
            r##"{
              "#!/bin/sh": "txt"
            }"##,
          );
      })
      .write_file(&script_path, "#!/bin/sh\ntext")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // the additive plugin matching by path doesn't stop the shebang from
    // routing the file to the plugin that claims it
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_wasm_ps");
  }

  #[test]
  fn should_not_let_an_additive_plugins_associations_claim_a_file() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.set_incremental(false)
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["txt"],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "associations": ["**/*.txt"],
              "additive": true,
              "ending": "ps"
            }"#,
          );
      })
      .write_file(&file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json", "--skip-stable-format"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // associations say which files the additive plugin matches, but never make it claim one
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_wasm_ps");
  }

  #[test]
  fn should_format_extensionless_files_by_shebang() {
    let script_path = "/scripts/build";
    let bash_path = "/scripts/deploy";
    let no_shebang_path = "/scripts/notes";
    let has_ext_path = "/scripts/keep.md";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "txt",
            "#!/usr/bin/env bash": "txt"
          }"##,
        );
      })
      .write_file(&script_path, "#!/bin/sh\ntext")
      .write_file(&bash_path, "#!/usr/bin/env bash\ntext2")
      // no shebang, so it should be left alone
      .write_file(&no_shebang_path, "text3")
      // has an extension the plugin doesn't match, so the shebang is ignored
      .write_file(&has_ext_path, "#!/bin/sh\ntext4")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_formatted");
    assert_eq!(environment.read_file(&bash_path).unwrap(), "#!/usr/bin/env bash\ntext2_formatted");
    assert_eq!(environment.read_file(&no_shebang_path).unwrap(), "text3");
    assert_eq!(environment.read_file(&has_ext_path).unwrap(), "#!/bin/sh\ntext4");
  }

  #[test]
  fn should_match_shebang_prefix_with_most_specific_winning() {
    let run_path = "/scripts/run";
    let bare_path = "/scripts/bare";
    let runtest_path = "/scripts/runtest";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_remote_process_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/usr/bin/env deno": "txt_ps",
            "#!/usr/bin/env deno run": "txt"
          }"##,
        );
      })
      // matches the more specific `deno run` entry (wasm plugin)
      .write_file(&run_path, "#!/usr/bin/env deno run --allow-read\ntext")
      // only matches the `deno` entry (process plugin)
      .write_file(&bare_path, "#!/usr/bin/env deno --version\ntext")
      // `runtest` is not a word boundary match for `deno run`, so falls back to `deno`
      .write_file(&runtest_path, "#!/usr/bin/env deno runtest\ntext")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(
      environment.read_file(&run_path).unwrap(),
      "#!/usr/bin/env deno run --allow-read\ntext_formatted"
    );
    assert_eq!(
      environment.read_file(&bare_path).unwrap(),
      "#!/usr/bin/env deno --version\ntext_formatted_process"
    );
    assert_eq!(
      environment.read_file(&runtest_path).unwrap(),
      "#!/usr/bin/env deno runtest\ntext_formatted_process"
    );
  }

  #[test]
  fn should_format_extensionless_files_by_shebang_with_includes() {
    let script_path = "/scripts/build";
    let other_path = "/other/build";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_includes("scripts/**").add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "txt"
          }"##,
        );
      })
      .write_file(
        &script_path,
        "#!/bin/sh
text",
      )
      // extensionless files are discovered even when includes is specified
      .write_file(
        &other_path,
        "#!/bin/sh
text2",
      )
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(
      environment.read_file(&script_path).unwrap(),
      "#!/bin/sh
text_formatted"
    );
    assert_eq!(
      environment.read_file(&other_path).unwrap(),
      "#!/bin/sh
text2_formatted"
    );
  }

  #[test]
  fn should_respect_negated_includes_and_cli_includes_for_shebang_files() {
    let script_path = "/scripts/build";
    let vendor_path = "/vendor/build";
    let other_path = "/other/build";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_includes("**/*.txt")
          .add_includes("!**/vendor/**")
          .add_remote_wasm_plugin()
          .add_config_section(
            "shebangs",
            r##"{
            "#!/bin/sh": "txt"
          }"##,
          );
      })
      .write_file(&script_path, "#!/bin/sh\ntext")
      // excluded by a negated include pattern
      .write_file(&vendor_path, "#!/bin/sh\ntext2")
      .write_file(&other_path, "#!/bin/sh\ntext3")
      .build();

    // cli patterns restrict the files
    run_test_cli(vec!["fmt", "--config", "/config.json", "scripts/**"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_formatted");
    assert_eq!(environment.read_file(&other_path).unwrap(), "#!/bin/sh\ntext3");

    let err = run_test_cli(vec!["fmt", "--config", "/config.json", "--includes-override", "**/*.txt"], &environment)
      .err()
      .unwrap();
    assert!(err.to_string().starts_with("No files found to format"));
    err.assert_exit_code(14);

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&other_path).unwrap(), "#!/bin/sh\ntext3_formatted");
    assert_eq!(environment.read_file(&vendor_path).unwrap(), "#!/bin/sh\ntext2");
  }

  #[test]
  fn should_format_shebang_files_incrementally_and_reformat_when_mapping_changes() {
    let script_path = "/scripts/build";
    let no_change_msg = "No change: /scripts/build";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_remote_process_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "txt"
          }"##,
        );
      })
      .write_file(&script_path, "#!/bin/sh\ntext")
      .build();

    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_formatted");

    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)));

    // change the mapping to route to the process plugin, which should invalidate the cache
    let config_text = environment.read_file("./dprint.json").unwrap();
    assert!(config_text.contains(r##""#!/bin/sh": "txt""##));
    environment
      .write_file("./dprint.json", &config_text.replace(r##""#!/bin/sh": "txt""##, r##""#!/bin/sh": "txt_ps""##))
      .unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert!(!environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)));
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_formatted_formatted_process");
  }

  #[test]
  fn should_inherit_shebangs_in_nested_config() {
    let root_path = "/build";
    let inherited_path = "/inherit/build";
    let overridden_sh_path = "/override/build";
    let overridden_bash_path = "/override/run";
    let not_inherited_path = "/no_inherit/build";
    let not_inherited_txt_path = "/no_inherit/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "txt"
          }"##,
        );
      })
      // inherits the shebangs
      .with_local_config("/inherit/dprint.json", |c| {
        c.set_inherit(true);
      })
      // specifies its own shebangs, which replace the inherited ones
      .with_local_config("/override/dprint.json", |c| {
        c.set_inherit(true).add_config_section(
          "shebangs",
          r##"{
            "#!/bin/bash": "txt"
          }"##,
        );
      })
      // doesn't inherit, so has no shebangs
      .with_local_config("/no_inherit/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file(&root_path, "#!/bin/sh\ntext")
      .write_file(&inherited_path, "#!/bin/sh\ntext")
      .write_file(&overridden_sh_path, "#!/bin/sh\ntext")
      .write_file(&overridden_bash_path, "#!/bin/bash\ntext")
      .write_file(&not_inherited_path, "#!/bin/sh\ntext")
      .write_file(&not_inherited_txt_path, "text")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(4)]);
    assert_eq!(environment.read_file(&root_path).unwrap(), "#!/bin/sh\ntext_formatted");
    assert_eq!(environment.read_file(&inherited_path).unwrap(), "#!/bin/sh\ntext_formatted");
    assert_eq!(environment.read_file(&overridden_sh_path).unwrap(), "#!/bin/sh\ntext");
    assert_eq!(environment.read_file(&overridden_bash_path).unwrap(), "#!/bin/bash\ntext_formatted");
    assert_eq!(environment.read_file(&not_inherited_path).unwrap(), "#!/bin/sh\ntext");
    assert_eq!(environment.read_file(&not_inherited_txt_path).unwrap(), "text_formatted");
  }

  #[test]
  fn should_prefer_associations_over_shebang() {
    let script_path = "/scripts/build";
    let other_path = "/scripts/other";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "shebangs",
            r##"{
            "#!/bin/sh": "txt_ps"
          }"##,
          )
          .add_config_section(
            "test-plugin",
            r#"{
              "associations": ["**/build"]
            }"#,
          );
      })
      // matched by the wasm plugin's associations, so the shebang isn't used
      .write_file(&script_path, "#!/bin/sh\ntext")
      .write_file(&other_path, "#!/bin/sh\ntext2")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_formatted");
    assert_eq!(environment.read_file(&other_path).unwrap(), "#!/bin/sh\ntext2_formatted_process");
  }

  #[test]
  fn should_skip_shebang_files_when_no_plugin_handles_extension() {
    let script_path = "/scripts/build";
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "sh"
          }"##,
        );
      })
      .write_file(&script_path, "#!/bin/sh\ntext")
      .write_file(&file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext");
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
  }

  #[test]
  fn should_format_shebang_files_with_normalized_extension_crlf_and_dotfiles() {
    let script_path = "/scripts/build";
    let crlf_path = "/scripts/crlf";
    let dotfile_path = "/.envrc";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": ".TXT"
          }"##,
        );
      })
      .write_file(&script_path, "#!/bin/sh\ntext")
      .write_file(&crlf_path, "#!/bin/sh\r\ntext")
      .write_file(&dotfile_path, "#!/bin/sh\ntext")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file(&script_path).unwrap(), "#!/bin/sh\ntext_formatted");
    assert_eq!(environment.read_file(&crlf_path).unwrap(), "#!/bin/sh\r\ntext_formatted");
    assert_eq!(environment.read_file(&dotfile_path).unwrap(), "#!/bin/sh\ntext_formatted");
  }

  #[test]
  fn should_provide_file_path_with_shebang_extension_to_plugin() {
    let script_path = "/scripts/build";
    let dotfile_path = "/.envrc";
    let override_path = "/scripts/override";
    let ext_path = "/scripts/file.txt_ps";
    let association_path = "/scripts/association";
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_process_plugin()
          .add_config_section(
            "shebangs",
            r##"{
              "#!/bin/sh": "txt_ps"
            }"##,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "associations": ["**/*.txt_ps", "**/association"],
              "overrides": {
                "files": "**/override",
                "ending": "overridden"
              }
            }"#,
          );
      })
      .write_file(&script_path, "#!/bin/sh\noutput_file_path")
      .write_file(&dotfile_path, "#!/bin/sh\noutput_file_path")
      // the overrides are matched against the real path
      .write_file(&override_path, "#!/bin/sh\ntext")
      .write_file(&ext_path, "#!/bin/sh\noutput_file_path")
      // matched by the plugin's associations, so it's given its real path
      .write_file(&association_path, "#!/bin/sh\noutput_file_path")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(5)]);
    assert_eq!(
      environment.read_file(&association_path).unwrap(),
      "#!/bin/sh\n/scripts/association_formatted_process"
    );
    assert_eq!(
      environment.read_file(&script_path).unwrap(),
      "#!/bin/sh\n/scripts/build.dprint-ext-added.txt_ps_formatted_process"
    );
    assert_eq!(
      environment.read_file(&dotfile_path).unwrap(),
      "#!/bin/sh\n/.envrc.dprint-ext-added.txt_ps_formatted_process"
    );
    assert_eq!(environment.read_file(&override_path).unwrap(), "#!/bin/sh\ntext_overridden");
    assert_eq!(environment.read_file(&ext_path).unwrap(), "#!/bin/sh\n/scripts/file.txt_ps_formatted_process");

    // same when formatting the text provided via stdin
    let test_std_in = TestStdInReader::from("#!/bin/sh\noutput_file_path");
    run_test_cli_with_stdin(vec!["fmt", "--config", "/config.json", "--stdin", "./scripts/other"], &environment, test_std_in).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec!["#!/bin/sh\n./scripts/other.dprint-ext-added.txt_ps_formatted_process"]
    );

    // a path that was given to a plugin is matched by its real path and the
    // added extension, which is what a plugin provides when formatting with the host
    for (file_path, text) in [
      ("./scripts/other.dprint-ext-added.txt_ps", "output_file_path"),
      ("./scripts/association.dprint-ext-added.other", "output_file_path"),
    ] {
      let test_std_in = TestStdInReader::from(text);
      run_test_cli_with_stdin(vec!["fmt", "--config", "/config.json", "--stdin", file_path], &environment, test_std_in).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![format!("{}_formatted_process", file_path)]);
    }
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(
      vec!["fmt", "--config", "/config.json", "--stdin", "./scripts/override.dprint-ext-added.txt_ps"],
      &environment,
      test_std_in,
    )
    .unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_overridden"]);
  }

  #[test]
  fn should_evaluate_associations_against_real_path_for_shebang_files() {
    let script_path = "/scripts/build";
    let excluded_path = "/scripts/legacy-build";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin()
          .add_config_section(
            "shebangs",
            r##"{
            "#!/bin/sh": "txt"
          }"##,
          )
          .add_config_section(
            "test-plugin",
            r#"{
              "associations": [
                "!**/legacy-build"
              ]
            }"#,
          );
      })
      .write_file(
        &script_path,
        "#!/bin/sh
text",
      )
      // excluded by a negated association pattern on its real path
      .write_file(
        &excluded_path,
        "#!/bin/sh
text2",
      )
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.read_file(&script_path).unwrap(),
      "#!/bin/sh
text_formatted"
    );
    assert_eq!(
      environment.read_file(&excluded_path).unwrap(),
      "#!/bin/sh
text2"
    );
  }

  #[test]
  fn should_format_files_with_config_overrides() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": {
              "files": "**/package.txt",
              "ending": "package"
            }
          }"#,
        );
      })
      .write_file("/file.txt", "text")
      .write_file("/package.txt", "text")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_base");
    assert_eq!(environment.read_file("/package.txt").unwrap(), "text_package");
  }

  #[test]
  fn should_format_incrementally_same_text_at_path_with_config_override() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": {
              "files": "**/package.txt",
              "ending": "package"
            }
          }"#,
        );
      })
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_base");

    // the same text that's formatted at the other path isn't formatted at this one
    environment.write_file("/package.txt", "text_base").unwrap();
    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/package.txt").unwrap(), "text_base_package");
  }

  #[test]
  fn should_format_files_with_multiple_matching_config_overrides_in_order() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": [
              {
                "files": "**/*.txt",
                "ending": "txt"
              },
              {
                "files": "**/package.txt",
                "ending": "package"
              }
            ]
          }"#,
        );
      })
      .write_file("/file.txt", "text")
      .write_file("/package.txt", "text")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_txt");
    assert_eq!(environment.read_file("/package.txt").unwrap(), "text_package");
  }

  #[test]
  fn should_match_config_override_files_in_order() {
    // the override's files are evaluated in order where the last matching pattern wins
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": {
              "files": ["!legacy/**", "**/package.txt", "!**/old-package.txt"],
              "ending": "package"
            }
          }"#,
        );
      })
      .write_file("/package.txt", "text1")
      .write_file("/legacy/package.txt", "text2")
      .write_file("/legacy/other.txt", "text3")
      .write_file("/old-package.txt", "text4")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(4)]);
    assert_eq!(environment.read_file("/package.txt").unwrap(), "text1_package");
    // the later pattern matches it after the earlier negated pattern
    assert_eq!(environment.read_file("/legacy/package.txt").unwrap(), "text2_package");
    assert_eq!(environment.read_file("/legacy/other.txt").unwrap(), "text3_base");
    assert_eq!(environment.read_file("/old-package.txt").unwrap(), "text4_base");
  }

  #[test]
  fn should_format_files_all_negated_associations_no_config_excludes() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
              "associations": [
                "!**/file2.txt",
                "!**/file3.txt",
              ],
              "ending": "wasm"
            }"#,
        );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_wasm");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2"); // ignored
  }

  #[test]
  fn should_format_files_associations_are_additive_to_defaults() {
    let file_path1 = "/file1.txt"; // matched by default extension
    let file_path2 = "/file2.other"; // added via associations
    let file_path3 = "/file3.asdf"; // not matched by anything
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
              "associations": [
                "**/*.other"
              ],
              "ending": "wasm"
            }"#,
        );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_wasm"); // default extension kept
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_wasm"); // added via associations
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3"); // not matched
  }

  #[test]
  fn should_cancel_default_extension_with_negated_association() {
    let file_path1 = "/file1.txt"; // default extension, but cancelled by the negated glob
    let file_path2 = "/file2.other"; // added via associations
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
              "associations": [
                "**/*.other",
                "!**/*.txt"
              ],
              "ending": "wasm"
            }"#,
        );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text"); // default `.txt` cancelled by `!**/*.txt`
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_wasm"); // added via associations
  }

  #[test]
  fn should_opt_into_specific_files_after_negated_association() {
    // associations are evaluated in order where the last matching pattern wins
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
              "associations": [
                "!**/*.txt",
                "keep.txt"
              ],
              "ending": "wasm"
            }"#,
        );
      })
      .write_file("/file1.txt", "text1")
      .write_file("/keep.txt", "text2")
      .write_file("/sub/keep.txt", "text3")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file1.txt").unwrap(), "text1");
    assert_eq!(environment.read_file("/keep.txt").unwrap(), "text2_wasm");
    assert_eq!(environment.read_file("/sub/keep.txt").unwrap(), "text3_wasm");
  }

  #[test]
  fn should_exclude_with_negated_association_after_pattern() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
              "associations": [
                "**/*.other",
                "!legacy/**"
              ],
              "ending": "wasm"
            }"#,
        );
      })
      .write_file("/file1.other", "text1")
      .write_file("/legacy/file2.other", "text2")
      .write_file("/legacy/file3.txt", "text3")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file1.other").unwrap(), "text1_wasm");
    // the later negated pattern wins for both the associated and default extensions
    assert_eq!(environment.read_file("/legacy/file2.other").unwrap(), "text2");
    assert_eq!(environment.read_file("/legacy/file3.txt").unwrap(), "text3");
  }

  #[test]
  fn should_allow_using_config_to_get_file_matching_info() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt_ps";
    let file_path3 = "/file1.other";
    let file_path4 = "/file2.other_ps";
    let file_path5 = "/format_wasm";
    let file_path6 = "/format_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "file_extensions": ["other"],
              "file_names": ["format_wasm"]
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "file_extensions": ["other_ps"],
              "file_names": ["format_ps"]
            }"#,
          );
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .write_file(&file_path4, "text4")
      .write_file(&file_path5, "text5")
      .write_file(&file_path6, "text6")
      .build();

    run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(4)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3_formatted");
    assert_eq!(environment.read_file(&file_path4).unwrap(), "text4_formatted_process");
    assert_eq!(environment.read_file(&file_path5).unwrap(), "text5_formatted");
    assert_eq!(environment.read_file(&file_path6).unwrap(), "text6_formatted_process");
  }

  #[test]
  fn should_error_on_wasm_plugin_config_diagnostic() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_config_section("test-plugin", r#"{ "non-existent": 25 }"#);
      })
      .write_file("/test.txt", "test")
      .build();

    let error_message = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();

    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-plugin]: Unknown property in configuration (non-existent)",
        "[test-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );
  }

  #[test]
  fn should_error_on_process_plugin_config_diagnostic() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_process_plugin()
      .with_default_config(|c| {
        // Add this same plugin a few times in the configuration file for
        // some additional testing. It should handle it gracefully.
        c.add_remote_process_plugin();
        c.add_remote_process_plugin();

        c.add_config_section(
          "testProcessPlugin",
          r#"{
                    "non-existent": 25
                }"#,
        );
      })
      .write_file("/test.txt_ps", "test")
      .build();

    let error_message = run_test_cli(vec!["fmt", "**/*.txt_ps"], &environment).err().unwrap();

    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-process-plugin]: Unknown property in configuration (non-existent)",
        "[test-process-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );
  }

  #[test]
  fn should_error_config_diagnostic_multiple_plugins_same_file_via_associations() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/config.json", |c| {
        c.add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_config_section(
            "test-plugin",
            r#"{
              "associations": [
                "shared_file"
              ],
              "ending": "wasm"
            }"#,
          )
          .add_config_section(
            "testProcessPlugin",
            r#"{
              "associations": [
                "shared_file"
              ],
              "non-existent": "value"
            }"#,
          );
      })
      // `.asdf` isn't matched by any plugin's defaults or associations
      .write_file("/test.asdf", "text")
      .write_file("/shared_file", "text")
      .build();

    let error_message = run_test_cli(vec!["fmt", "--config", "/config.json"], &environment).err().unwrap();

    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-process-plugin]: Unknown property in configuration (non-existent)",
        "[test-process-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );
    assert_eq!(environment.read_file("/test.asdf").unwrap(), "text");
    assert_eq!(environment.read_file("/shared_file").unwrap(), "text");
  }

  #[test]
  fn should_error_when_no_plugins_specified() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|c| {
        c.ensure_plugins_section();
      })
      .write_file("/test.txt", "test")
      .build();

    let err = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();
    err.assert_exit_code(13);

    assert_eq!(
      err.to_string(),
      "No formatting plugins found. Ensure at least one is specified in the 'plugins' array of the configuration file."
    );
  }

  #[test]
  fn should_use_plugins_specified_in_cli_args() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_plugin("https://plugins.dprint.dev/other.wasm");
      })
      .write_file("/test.txt", "test")
      .build();

    run_test_cli(
      vec!["fmt", "**/*.txt", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_allow_using_no_config_when_plugins_specified() {
    let environment = TestEnvironmentBuilder::new().add_remote_wasm_plugin().write_file("/test.txt", "test").build();

    run_test_cli(
      vec!["fmt", "**/*.txt", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_not_do_excess_object_property_diagnostics_when_plugins_cli_specified() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_default_config(|c| {
        c.add_config_section("excess-object", "{}").add_remote_process_plugin();
      })
      .write_file("/test.txt", "test")
      .build();

    run_test_cli(
      vec!["fmt", "**/*.txt", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

    // now it errors because no --plugins specified
    let err = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();
    err.assert_exit_code(11);
    assert_eq!(
      err.to_string(),
      "* Unexpected non-string, boolean, or int property (excess-object)\n\nHad 1 config diagnostic(s) in /dprint.json"
    );
  }

  #[test]
  fn should_not_do_excess_primitive_property_diagnostics_when_plugins_cli_specified() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_default_config(|c| {
        c.add_config_section("excess-primitive", "true").add_remote_process_plugin();
      })
      .write_file("/test.txt", "test")
      .build();

    run_test_cli(
      vec!["fmt", "**/*.txt", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);

    // now it errors because no --plugins specified
    let err = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();
    err.assert_exit_code(11);
    assert_eq!(
      err.to_string(),
      "* Unknown property in configuration (excess-primitive)\n\nHad 1 config diagnostic(s) in /dprint.json"
    );
  }

  #[test]
  fn should_error_when_no_files_match_glob() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
    let error = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();

    assert_no_files_found(&error, &environment);
  }

  #[test]
  fn should_not_error_when_no_files_match_allow_no_files_output() {
    run_allow_no_files_test("fmt");
    run_allow_no_files_test("check");
    run_allow_no_files_test("output-format-times");

    fn run_allow_no_files_test(sub_command: &str) {
      // with
      {
        let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
        assert!(run_test_cli(vec![sub_command, "--allow-no-files", "**/*.txt"], &environment).is_ok());
      }
      // without
      {
        let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
        let error = run_test_cli(vec![sub_command, "**/*.txt"], &environment).err().unwrap();
        assert_no_files_found(&error, &environment);
      }
    }
  }

  #[track_caller]
  fn assert_no_files_found(error: &TestAppError, _environment: &TestEnvironment) {
    assert_eq!(
      error.to_string(),
      concat!(
        "No files found to format with the specified plugins at /. ",
        "You may want to try using `dprint output-file-paths` to see which files it's finding or run with `--allow-no-files`."
      )
    );
    error.assert_exit_code(14);
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn should_format_absolute_paths_on_windows() {
    let file_path = "D:\\test\\other\\asdf\\file1.txt"; // needs to be in the base directory
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("D:\\test\\other\\dprint.json", |c| {
        c.add_includes("asdf/**/*.txt").add_remote_wasm_plugin();
      })
      .write_file(file_path, "text1")
      .set_cwd("D:\\test\\other\\")
      .initialize()
      .build();

    // formats because the file path is explicitly provided
    run_test_cli(vec!["fmt", "--", file_path], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text1_formatted");
  }

  #[cfg(unix)]
  #[test]
  fn should_format_absolute_paths_on_unix() {
    let file_path = "/test/other/asdf/file1.txt"; // needs to be in the base directory
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/test/other/dprint.json", |c| {
        c.add_includes("asdf/**/*.txt").add_remote_wasm_plugin();
      })
      .write_file(&file_path, "text1")
      .set_cwd("/test/other/")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--", "/test/other/asdf/file1.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text1_formatted");
  }

  #[test]
  fn should_format_files_in_specified_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/sub/file1.txt", "text1")
      .write_file("/sub/nested/file2.txt", "text2")
      .write_file("/other/file3.txt", "text3")
      .build();

    run_test_cli(vec!["fmt", "sub"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/sub/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub/nested/file2.txt").unwrap(), "text2_formatted");
    assert_eq!(environment.read_file("/other/file3.txt").unwrap(), "text3");
  }

  #[test]
  fn should_format_files_matching_character_class_glob_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/file1.txt", "text1")
      .write_file("/file_a.txt", "other")
      .build();

    run_test_cli(vec!["fmt", "file[0-9].txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/file_a.txt").unwrap(), "other");
  }

  #[test]
  fn should_format_file_with_glob_chars_when_path_exists() {
    // https://github.com/dprint/dprint/issues/552
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/routes/[id].txt", "text1")
      // a character class interpretation would match this file instead
      .write_file("/routes/i.txt", "other")
      .build();

    run_test_cli(vec!["fmt", "routes/[id].txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/routes/[id].txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/routes/i.txt").unwrap(), "other");
  }

  #[test]
  fn should_format_file_with_curly_braces_when_path_exists() {
    // https://github.com/dprint/dprint/issues/947 -- this pattern isn't
    // even a valid glob (nested alternate groups), so it previously errored
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/{{myfile}}.txt", "text1")
      .build();

    run_test_cli(vec!["fmt", "{{myfile}}.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/{{myfile}}.txt").unwrap(), "text1_formatted");
  }

  #[test]
  fn should_format_dir_with_glob_chars_when_path_exists() {
    // https://github.com/dprint/dprint/issues/920
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/[a]/file.txt", "text1")
      .write_file("/[a]/nested/file.txt", "text2")
      // a character class interpretation would match this directory instead
      .write_file("/a/file.txt", "other")
      .build();

    run_test_cli(vec!["fmt", "[a]"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/[a]/file.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/[a]/nested/file.txt").unwrap(), "text2_formatted");
    assert_eq!(environment.read_file("/a/file.txt").unwrap(), "other");
  }

  #[test]
  fn should_format_file_specified_inside_dir_with_glob_chars() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/[a]/file.txt", "text1")
      .build();

    run_test_cli(vec!["fmt", "[a]/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/[a]/file.txt").unwrap(), "text1_formatted");
  }

  #[test]
  fn should_format_file_when_cwd_has_glob_chars() {
    // formatting should work the same regardless of the arg spelling
    for args in [
      vec!["fmt", "file.txt"],
      vec!["fmt", "."],
      vec!["fmt", "*.txt"],
      vec!["fmt", "/[a]/file.txt"],
      vec!["fmt"],
    ] {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
        .with_default_config(|config| {
          config.add_remote_wasm_plugin();
        })
        .write_file("/[a]/file.txt", "text1")
        .set_cwd("/[a]")
        .build();

      run_test_cli(args.clone(), &environment).unwrap();

      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()], "args: {:?}", args);
      assert_eq!(environment.read_file("/[a]/file.txt").unwrap(), "text1_formatted", "args: {:?}", args);
    }
  }

  #[test]
  fn should_format_parent_path_with_glob_chars_from_subdirectory() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/[a].txt", "text1")
      .write_file("/sub/other.txt", "other")
      .set_cwd("/sub")
      .build();

    run_test_cli(vec!["fmt", "../[a].txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/[a].txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub/other.txt").unwrap(), "other");
  }

  #[test]
  fn should_exclude_dir_with_glob_chars_when_path_exists() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/[a]/file.txt", "text1")
      .write_file("/other.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "**/*.txt", "--excludes", "[a]"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/[a]/file.txt").unwrap(), "text1");
    assert_eq!(environment.read_file("/other.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_not_format_file_negated_by_arg_with_glob_chars() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/routes/[id].txt", "text1")
      // a character class interpretation would negate this file instead
      .write_file("/routes/i.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "**/*.txt", "!routes/[id].txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/routes/[id].txt").unwrap(), "text1");
    assert_eq!(environment.read_file("/routes/i.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_format_specified_gitignored_file_with_glob_chars() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      // the escaped entry targets the literal file name in git semantics
      .write_file("/.gitignore", "\\[id\\].txt")
      .write_file("/routes/[id].txt", "text1")
      .write_file("/a.txt", "text2")
      .build();

    // explicitly specifying the file overrides the gitignore entry, and the
    // result is the same when another glob arg triggers a traversal
    run_test_cli(vec!["fmt", "routes/[id].txt", "a*.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/routes/[id].txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/a.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_format_file_with_glob_chars_in_includes_override() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/routes/[id].txt", "text1")
      // a character class interpretation would match this file instead
      .write_file("/routes/i.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "--includes-override", "routes/[id].txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/routes/[id].txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/routes/i.txt").unwrap(), "text2");
  }

  #[test]
  fn should_exclude_dir_with_glob_chars_in_excludes_override() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/[a]/file.txt", "text1")
      .write_file("/other.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "--excludes-override", "[a]"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/[a]/file.txt").unwrap(), "text1");
    assert_eq!(environment.read_file("/other.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_not_double_format_config_dir_with_glob_chars_when_formatting_ancestor() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/[app]/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "app-config" }"#);
      })
      .write_file("/root.txt", "r")
      .write_file("/[app]/file.txt", "a")
      .set_cwd("/[app]")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", ".."], &environment).unwrap();

    // each file formats exactly once with the config in its directory tree
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/[app]/file.txt").unwrap(), "a_app-config");
    assert_eq!(environment.read_file("/root.txt").unwrap(), "r_formatted");
  }

  #[test]
  fn should_format_parent_paths_from_subdirectory() {
    // https://github.com/dprint/dprint/issues/1199
    for (cwd, file_arg) in [("/sub", "../file.txt"), ("/sub", "/file.txt"), ("/sub/nested", "../../file.txt")] {
      let file_path = "/file.txt";
      let other_file_path = format!("{cwd}/other.txt");
      let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
        .with_local_config("/dprint.json", |c| {
          c.add_remote_wasm_plugin();
        })
        .write_file(file_path, "text")
        .write_file(&other_file_path, "other")
        .set_cwd(cwd)
        .initialize()
        .build();

      run_test_cli(vec!["fmt", "--", file_arg], &environment).unwrap();

      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.read_file(file_path).unwrap(), "text_formatted");
      // the file in the cwd was not specified, so it should not be formatted
      assert_eq!(environment.read_file(&other_file_path).unwrap(), "other");
    }
  }

  #[test]
  fn should_format_glob_and_parent_path_args_together() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/parent.txt", "parent")
      .write_file("/sub/file1.txt", "text1")
      .write_file("/sub/file2.txt", "text2")
      .set_cwd("/sub")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "*.txt", "../parent.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file("/parent.txt").unwrap(), "parent_formatted");
    assert_eq!(environment.read_file("/sub/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub/file2.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_format_parent_dir_arg_from_subdirectory() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text1")
      .write_file("/sub/other.txt", "text2")
      .set_cwd("/sub")
      .build();

    run_test_cli(vec!["fmt", ".."], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub/other.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_format_sibling_dir_arg_from_subdirectory() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/other_dir/file1.txt", "text1")
      .write_file("/other_dir/nested/file2.txt", "text2")
      .write_file("/sub/file3.txt", "text3")
      .set_cwd("/sub")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "../other_dir"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/other_dir/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/other_dir/nested/file2.txt").unwrap(), "text2_formatted");
    assert_eq!(environment.read_file("/sub/file3.txt").unwrap(), "text3");
  }

  #[test]
  fn should_format_specified_gitignored_file() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/.gitignore", "file.txt")
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_not_format_specified_file_in_gitignored_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/.gitignore", "sub")
      .write_file("/sub/file.txt", "text")
      .write_file("/a.txt", "other")
      .build();

    // a gitignored ancestor directory hides the file even when it's
    // explicitly specified (only file-level gitignore entries are overridden
    // by specifying the file), and the result is the same whether or not a
    // glob arg triggers a traversal
    let error = run_test_cli(vec!["fmt", "sub/file.txt"], &environment).err().unwrap();
    assert_no_files_found(&error, &environment);
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text");

    run_test_cli(vec!["fmt", "sub/file.txt", "a*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/a.txt").unwrap(), "other_formatted");
  }

  #[test]
  fn should_discover_sibling_configs_when_formatting_ancestor_dir() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/project/a.txt", "a")
      .write_file("/other/b.txt", "b")
      .write_file("/root.txt", "r")
      .set_cwd("/project")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", ".."], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    // formatting from an ancestor directory works like running dprint from
    // that directory: each file uses the config in its own directory tree
    // and ungoverned files use the global config
    assert_eq!(environment.read_file("/project/a.txt").unwrap(), "a_formatted");
    assert_eq!(environment.read_file("/other/b.txt").unwrap(), "b_other-config");
    assert_eq!(environment.read_file("/root.txt").unwrap(), "r_global-config");
  }

  #[test]
  fn should_format_file_in_global_config_dir_with_global_config_in_use() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/global-config/file.txt", "text")
      .set_cwd("/")
      .initialize()
      .build();

    // a file in the global config's own directory is formatted by the
    // global config's scope instead of being dropped because the config
    // file in use was rediscovered as a descendant config (issue #1111)
    run_test_cli(vec!["fmt", "global-config/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/global-config/file.txt").unwrap(), "text_global-config");

    // same when found via traversal
    environment.write_file("/global-config/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "."], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/global-config/file.txt").unwrap(), "text_global-config");
  }

  #[test]
  fn should_discover_sibling_configs_when_formatting_ancestor_glob() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/project/a.txt", "a")
      .write_file("/other/b.txt", "b")
      .write_file("/root.txt", "r")
      .set_cwd("/project")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "../**/*.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file("/project/a.txt").unwrap(), "a_formatted");
    assert_eq!(environment.read_file("/other/b.txt").unwrap(), "b_other-config");
    assert_eq!(environment.read_file("/root.txt").unwrap(), "r_global-config");
  }

  #[test]
  fn should_format_ancestor_dir_with_explicitly_specified_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      // ignored because a config was explicitly specified
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .write_file("/project/a.txt", "a")
      .write_file("/other/b.txt", "b")
      .write_file("/root.txt", "r")
      .set_cwd("/project")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--config", "/project/dprint.json", ".."], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file("/project/a.txt").unwrap(), "a_formatted");
    assert_eq!(environment.read_file("/other/b.txt").unwrap(), "b_formatted");
    assert_eq!(environment.read_file("/root.txt").unwrap(), "r_formatted");
  }

  #[test]
  fn should_error_formatting_ancestor_dir_without_global_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/project/a.txt", "a")
      .write_file("/root.txt", "r")
      .set_cwd("/project")
      .initialize()
      .build();

    // the area above the config's directory has no governing config, the
    // same as running dprint from that directory
    let error = run_test_cli(vec!["fmt", ".."], &environment).err().unwrap();

    assert!(error.to_string().starts_with("No dprint config file found for '"), "{}", error);
    assert_eq!(environment.read_file("/project/a.txt").unwrap(), "a");
    assert_eq!(environment.read_file("/root.txt").unwrap(), "r");
  }

  #[test]
  fn should_format_path_outside_config_dir_using_its_tree_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .build();

    run_test_cli(vec!["fmt", "../other/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // formatted with the config file found in the path's own directory tree
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_other-config");
  }

  #[test]
  fn should_error_formatting_path_outside_config_dir_without_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    let error = run_test_cli(vec!["fmt", "../other/file.txt"], &environment).err().unwrap();

    assert!(error.to_string().starts_with("No dprint config file found for '"), "{}", error);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_error_formatting_outside_path_with_global_config_when_config_discovery_disabled() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/project/other.txt", "other")
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    let error = run_test_cli(
      vec![
        "fmt",
        "--config-discovery=false",
        "--plugins",
        "https://plugins.dprint.dev/test-plugin.wasm",
        "--",
        "../other/file.txt",
      ],
      &environment,
    )
    .err()
    .unwrap();

    // the global config file should not be consulted when config discovery is disabled
    assert!(error.to_string().starts_with("No dprint config file found for '"), "{}", error);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_format_path_outside_config_dir_with_global_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "../other/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // no config file exists in the path's directory tree, so the global config is used
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_global-config");
  }

  #[test]
  fn should_format_path_outside_cwd_when_global_config_in_use() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/project/other.txt", "other")
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    // no config file in the cwd's or the path's directory tree, so the
    // global config in use governs the explicitly specified path
    run_test_cli(vec!["fmt", "../other/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_global-config");
    assert_eq!(environment.read_file("/project/other.txt").unwrap(), "other");
  }

  #[test]
  fn should_format_path_outside_config_dir_with_explicitly_specified_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      // this config would win if it wasn't for the explicitly specified config
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .build();

    run_test_cli(vec!["fmt", "--config", "/project/dprint.json", "../other/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_not_format_outside_path_excluded_by_arg_with_explicit_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/other/a.txt", "a")
      .write_file("/other/b.txt", "b")
      .set_cwd("/project")
      .build();

    run_test_cli(
      vec![
        "fmt",
        "--config",
        "/project/dprint.json",
        "../other/a.txt",
        "../other/b.txt",
        "--excludes",
        "../other/b.txt",
      ],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/a.txt").unwrap(), "a_formatted");
    // the exclude must apply to outside paths too
    assert_eq!(environment.read_file("/other/b.txt").unwrap(), "b");
  }

  #[test]
  fn should_not_format_outside_path_excluded_by_arg_with_global_config_in_use() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_global_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "global-config" }"#);
      })
      .write_file("/project/other.txt", "other")
      .write_file("/other/a.txt", "a")
      .write_file("/other/b.txt", "b")
      .set_cwd("/project")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "../other/a.txt", "../other/b.txt", "--excludes", "../other/b.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/a.txt").unwrap(), "a_global-config");
    assert_eq!(environment.read_file("/other/b.txt").unwrap(), "b");
  }

  #[test]
  fn should_not_format_outside_path_negated_by_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .write_file("/other/a.txt", "a")
      .write_file("/other/b.txt", "b")
      .set_cwd("/project")
      .build();

    run_test_cli(vec!["fmt", "../other/a.txt", "../other/b.txt", "!../other/b.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/a.txt").unwrap(), "a_other-config");
    assert_eq!(environment.read_file("/other/b.txt").unwrap(), "b");
  }

  #[test]
  fn should_not_format_outside_path_excluded_by_dir_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/other/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/project/file.txt", "text")
      .write_file("/other/file.txt", "other")
      .set_cwd("/project")
      .build();

    // an exclude naming the directory an outside path is in
    run_test_cli(vec!["fmt", "file.txt", "../other/file.txt", "--excludes", "../other"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/project/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "other");

    // an exclude naming the same directory as an outside dir arg
    environment.write_file("/project/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "file.txt", "../other", "--excludes", "../other"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/project/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "other");
  }

  #[test]
  fn should_format_outside_dir_with_config_inside_it() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/standalone/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "standalone" }"#);
      })
      .write_file("/standalone/file.txt", "text")
      .set_cwd("/project")
      .build();

    run_test_cli(vec!["fmt", "../standalone"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // the config directly inside the specified directory governs it
    assert_eq!(environment.read_file("/standalone/file.txt").unwrap(), "text_standalone");
  }

  #[test]
  fn should_format_outside_dir_with_explicitly_specified_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/other/file1.txt", "text1")
      .write_file("/other/nested/file2.txt", "text2")
      .set_cwd("/project")
      .build();

    run_test_cli(vec!["fmt", "--config", "/project/dprint.json", "../other"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/other/file1.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/other/nested/file2.txt").unwrap(), "text2_formatted");
  }

  #[test]
  fn should_format_outside_glob_pattern_using_its_tree_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/other/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "other-config" }"#);
      })
      .write_file("/other/a.txt", "a")
      .write_file("/other/nested/b.txt", "b")
      .write_file("/other/c.json", "c")
      .set_cwd("/project")
      .build();

    run_test_cli(vec!["fmt", "../other/**/*.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/other/a.txt").unwrap(), "a_other-config");
    assert_eq!(environment.read_file("/other/nested/b.txt").unwrap(), "b_other-config");
    assert_eq!(environment.read_file("/other/c.json").unwrap(), "c");
  }

  #[test]
  fn should_skip_outside_path_without_config_when_allow_no_files() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/project/a.txt", "a")
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--allow-no-files", "a.txt", "../other/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["WARNING: Skipping '/other/file.txt' because no dprint config file was found for it."]
    );
    assert_eq!(environment.read_file("/project/a.txt").unwrap(), "a_formatted");
    // skipped with a warning instead of erroring
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_skip_outside_path_without_config_when_outputting_file_paths() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file("/project/a.txt", "a")
      .write_file("/other/file.txt", "text")
      .set_cwd("/project")
      .initialize()
      .build();

    // this is the command users are told to run to see what dprint is finding,
    // so it should show what it resolved rather than error out
    run_test_cli(vec!["output-file-paths", "a.txt", "../other/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec!["/project/a.txt"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["WARNING: Skipping '/other/file.txt' because no dprint config file was found for it."]
    );
  }

  #[test]
  fn should_format_files_with_specific_config_includes() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(file_path1, "text1")
      .write_file(file_path2, "text2")
      .with_default_config(|c| {
        c.add_includes("**/file2.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted");
  }

  #[test]
  fn should_format_files_with_and_without_config_includes() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    for includes in [Some("**/*.txt"), None] {
      let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
        .write_file(file_path1, "text1")
        .write_file(file_path2, "text2")
        .with_default_config(|c| {
          c.add_remote_wasm_plugin();
          if let Some(includes) = includes {
            c.add_includes(includes);
          }
        })
        .initialize()
        .build();

      run_test_cli(vec!["fmt"], &environment).unwrap();

      assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
      assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");
      assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted");
    }
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn should_format_files_with_config_includes_when_using_back_slashes() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("**\\\\*.txt") // escape for the json
          .add_remote_wasm_plugin();
      })
      .write_file(file_path1, "text1")
      .initialize()
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");
  }

  #[test]
  fn should_override_config_includes_with_cli_includes() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    for includes in [Some("**/*.txt"), None] {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
        .write_file(&file_path1, "text1")
        .write_file(&file_path2, "text2")
        .with_default_config(|c| {
          c.add_remote_wasm_plugin();
          if let Some(includes) = includes {
            c.add_includes(includes);
          }
        })
        .build();

      run_test_cli(vec!["fmt", "/file1.txt"], &environment).unwrap();

      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");
      assert_eq!(environment.read_file(&file_path2).unwrap(), "text2");
    }
  }

  #[test]
  fn should_combine_config_excludes_with_cli_excludes() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let file_path3 = "/file3.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .with_default_config(|c| {
        c.add_excludes("/file1.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--excludes", "/file2.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3_formatted");
  }

  #[test]
  fn should_override_config_excludes_with_cli_excludes_override() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .write_file(&file_path2, "text2")
      .with_default_config(|c| {
        c.add_excludes("/file1.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--excludes-override", "/file2.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2");
  }

  #[test]
  fn should_support_clearing_config_excludes_with_cli_excludes_override_arg() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .with_default_config(|c| {
        c.add_excludes("/file1.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--excludes-override="], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");
  }

  #[test]
  fn should_format_with_includes_override_when_cwd_deep_below_config_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/sub/dir/file.txt", "text")
      .write_file("/other.txt", "other")
      .set_cwd("/sub/dir")
      .build();

    // the override patterns resolve relative to the cwd, which is multiple
    // directories below the config directory here
    for args in [
      vec!["fmt", "--includes-override", "**/*.txt"],
      vec!["fmt", "--includes-override", "**/*.txt", "file.txt"],
    ] {
      environment.write_file("/sub/dir/file.txt", "text").unwrap();
      run_test_cli(args, &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.read_file("/sub/dir/file.txt").unwrap(), "text_formatted");
      assert_eq!(environment.read_file("/other.txt").unwrap(), "other");
    }
  }

  #[test]
  fn should_keep_config_excludes_with_includes_override_when_cwd_below_config_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_excludes("dist");
      })
      .write_file("/sub/dist/a.txt", "a")
      .write_file("/sub/b.txt", "b")
      .set_cwd("/sub")
      .build();

    // the override moves the matcher's base directory to the cwd, but the
    // config exclude matches its name at any depth, so it still applies
    for args in [vec!["fmt"], vec!["fmt", "--includes-override", "**/*.txt"]] {
      environment.write_file("/sub/b.txt", "b").unwrap();
      run_test_cli(args, &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.read_file("/sub/b.txt").unwrap(), "b_formatted");
      assert_eq!(environment.read_file("/sub/dist/a.txt").unwrap(), "a");
    }
  }

  #[test]
  fn should_not_format_explicitly_specified_file_when_excluded() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .with_default_config(|c| {
        c.add_excludes("/file1.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    // this is done for tools like lint staged
    let error = run_test_cli(vec!["fmt", "file1.txt"], &environment).err().unwrap();
    assert_no_files_found(&error, &environment);
  }

  #[test]
  fn should_not_format_specified_file_excluded_by_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_excludes("ignored/**");
      })
      .write_file("/ignored/file.txt", "text")
      .build();

    let error = run_test_cli(vec!["fmt", "ignored/file.txt"], &environment).err().unwrap();

    assert_no_files_found(&error, &environment);
    assert_eq!(environment.read_file("/ignored/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_not_format_specified_file_in_excluded_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        // excludes the directory itself rather than the files within it
        config.add_remote_wasm_plugin().add_excludes("./ignored");
      })
      .write_file("/ignored/file.txt", "text")
      .build();

    let error = run_test_cli(vec!["fmt", "ignored/file.txt"], &environment).err().unwrap();

    assert_no_files_found(&error, &environment);
    assert_eq!(environment.read_file("/ignored/file.txt").unwrap(), "text");
  }

  #[test]
  fn should_not_format_when_cwd_inside_config_excluded_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_excludes("**/node_modules");
      })
      .write_file("/node_modules/pkg/file.txt", "text")
      .set_cwd("/node_modules/pkg")
      .build();

    // matching works the same regardless of the cwd, so running from inside
    // an excluded directory matches nothing whether the file is specified
    // directly, matched by a glob, or found by traversing the cwd
    for args in [vec!["fmt", "file.txt"], vec!["fmt", "file.txt", "*.nomatch"], vec!["fmt"]] {
      let error = run_test_cli(args, &environment).err().unwrap();
      assert!(error.to_string().starts_with("No files found to format"), "{}", error);
      error.assert_exit_code(14);
      assert_eq!(environment.read_file("/node_modules/pkg/file.txt").unwrap(), "text");
    }
  }

  #[test]
  fn should_combine_config_excludes_with_cli_args() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/sub/file2.txt";
    let file_path3 = "/sub/file3.txt";
    let file_path4 = "/sub/file4.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .write_file(&file_path2, "text2")
      .write_file(&file_path3, "text3")
      .write_file(&file_path4, "text4")
      .with_default_config(|c| {
        c.add_includes("/sub/**/*.txt").add_excludes("/sub/file4.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();
    run_test_cli(vec!["fmt", "--excludes", "/sub/file3.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text3");
    assert_eq!(environment.read_file(&file_path4).unwrap(), "text4");
  }

  #[test]
  fn should_format_intersect_of_config_includes_and_cli_includes() {
    let file_path1 = "/sub/file1.txt";
    let file_path2 = "/sub/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .write_file(&file_path2, "text2")
      .with_default_config(|c| {
        c.add_includes("/sub/**/*.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();
    run_test_cli(vec!["fmt", "/sub/file2.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2_formatted");
  }

  #[test]
  fn should_override_config_includes_and_excludes_with_cli_overrides() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(&file_path1, "text1")
      .write_file(&file_path2, "text2")
      .with_default_config(|c| {
        c.add_includes("/file2.txt").add_excludes("/file1.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();
    run_test_cli(
      vec!["fmt", "--includes-override", "/file1.txt", "--excludes-override", "/file2.txt"],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text2");
  }

  #[test]
  fn should_format_files_with_config_excludes() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let file_path3 = "/file3.txt";
    let sub_dir_file_path2 = "/sub-dir/file2.txt";
    let sub_dir_file_path3 = "/sub-dir/file3.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(file_path1, "text")
      .write_file(file_path2, "text")
      .write_file(file_path3, "text")
      .write_file(sub_dir_file_path2, "text")
      .write_file(sub_dir_file_path3, "text")
      .with_default_config(|c| {
        c.add_excludes("/file2.txt").add_excludes("file3.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text");
    assert_eq!(environment.read_file(&sub_dir_file_path2).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&sub_dir_file_path3).unwrap(), "text");
  }

  #[test]
  fn should_ignore_path_in_config_includes_if_not_exists() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(file_path1, "text1")
      .write_file(file_path2, "text2")
      .with_default_config(|c| {
        c.add_includes("/file2.txt").add_includes("/file3.txt").add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_ignore_path_in_cli_includes_arg_even_if_not_exists_since_pattern() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .write_file(file_path1, "text1")
      .write_file(file_path2, "text2")
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "/file2.txt", "/file3.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_format_using_hidden_config_file_name() {
    let file_path = "/test/other/file.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/.dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file(file_path, "text")
      .set_cwd("/test/other/")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
  }

  #[test]
  fn should_format_using_config_in_ancestor_directory() {
    let config_file_names = vec!["dprint.json", "dprint.jsonc", ".dprint.json", ".dprint.jsonc"];
    for config_file_name in config_file_names {
      let file_path = "/test/other/file.txt";
      let environment = TestEnvironmentBuilder::new()
        .add_remote_wasm_plugin()
        .with_local_config(format!("/{}", config_file_name), |config_file| {
          config_file.add_remote_wasm_plugin().add_includes("**/*.txt");
        })
        .initialize()
        .write_file(&file_path, "text")
        .build();
      environment.set_cwd("/test/other/");
      run_test_cli(vec!["fmt"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
      assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
    }
  }

  #[test]
  fn should_format_using_config_in_dot_config_dir() {
    for config_file_name in ["dprint.json", "dprint.jsonc"] {
      let environment = TestEnvironmentBuilder::new()
        .add_remote_wasm_plugin()
        // the config file applies to the parent of the `.config` directory, so the
        // patterns matching at any depth match there, while the anchored patterns
        // are relative to the config file's directory
        .with_local_config(format!("/.config/{}", config_file_name), |config_file| {
          config_file
            .add_remote_wasm_plugin()
            .add_includes("**/*.txt")
            .add_excludes("dist")
            .add_excludes("./ignored")
            .add_excludes("../src/excluded");
        })
        .initialize()
        .write_file("/src/file.txt", "text")
        .write_file("/src/excluded/file.txt", "text")
        .write_file("/dist/file.txt", "text")
        .write_file("/ignored/file.txt", "text")
        .write_file("/.config/ignored/file.txt", "text")
        .write_file("/.config/file.txt", "text")
        .build();
      run_test_cli(vec!["fmt"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
      assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
      assert_eq!(environment.read_file("/src/file.txt").unwrap(), "text_formatted");
      assert_eq!(environment.read_file("/src/excluded/file.txt").unwrap(), "text");
      assert_eq!(environment.read_file("/dist/file.txt").unwrap(), "text");
      assert_eq!(environment.read_file("/ignored/file.txt").unwrap(), "text_formatted");
      assert_eq!(environment.read_file("/.config/ignored/file.txt").unwrap(), "text");
      assert_eq!(environment.read_file("/.config/file.txt").unwrap(), "text_formatted");
    }
  }

  #[test]
  fn should_format_using_config_in_dot_config_dir_of_ancestor_directory() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/.config/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin().add_includes("../other/**/*.txt");
      })
      .initialize()
      .write_file("/other/sub/file.txt", "text")
      .build();
    environment.set_cwd("/other/sub/");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/other/sub/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_format_only_dot_config_dir_when_cwd_is_dot_config_dir() {
    // the `.config` directory is treated as part of its parent directory, so
    // it works the same as being in any other sub directory of it
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/.config/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin().add_includes("**/*.txt");
      })
      .initialize()
      .write_file("/file.txt", "text")
      .write_file("/.config/file.txt", "text")
      .write_file("/.config/sub/file.txt", "text")
      .build();
    environment.set_cwd("/.config/");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/.config/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/.config/sub/file.txt").unwrap(), "text_formatted");

    // a sub directory of the `.config` directory finds it the same way
    environment.clear_logs();
    environment.write_file("/.config/sub/file.txt", "text").unwrap();
    environment.set_cwd("/.config/sub/");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/.config/sub/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_prefer_config_in_dir_over_dot_config_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "root" }"#);
      })
      .with_local_config("/.config/dprint.json", |config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "dot_config" }"#);
      })
      .write_file("/file.txt", "text")
      .write_file("/.config/file.txt", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_root");
    // the shadowed config file doesn't create a scope for the `.config` directory
    assert_eq!(environment.read_file("/.config/file.txt").unwrap(), "text_root");

    // including when running from within the `.config` directory
    environment.clear_logs();
    environment.write_file("/.config/file.txt", "text").unwrap();
    environment.set_cwd("/.config/");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/.config/file.txt").unwrap(), "text_root");
  }

  #[test]
  fn should_discover_descendant_config_in_dot_config_dir() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "root" }"#);
      })
      .with_local_config("/sub/.config/dprint.jsonc", |config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "sub" }"#)
          .add_excludes("excluded");
      })
      .write_file("/file.txt", "text")
      .write_file("/sub/file.txt", "text")
      .write_file("/sub/excluded/file.txt", "text")
      .write_file("/sub/.config/file.txt", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_root");
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_sub");
    assert_eq!(environment.read_file("/sub/excluded/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/sub/.config/file.txt").unwrap(), "text_sub");

    // and for file paths specified on the command line
    environment.clear_logs();
    environment.write_file("/file.txt", "text").unwrap();
    environment.write_file("/sub/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "file.txt", "sub/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_root");
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_sub");
  }

  #[test]
  fn should_base_config_arg_in_dot_config_dir_at_parent_dir() {
    // the same as when it's discovered
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/project/.config/dprint.json", |config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_includes("src/**/*.txt")
          .add_includes("../other/**/*.txt")
          .add_includes("**/any.txt");
      })
      .initialize()
      .write_file("/project/src/file.txt", "text")
      .write_file("/project/.config/src/file.txt", "text")
      .write_file("/project/other/file.txt", "text")
      .write_file("/project/sub/any.txt", "text")
      .build();
    run_test_cli(vec!["fmt", "--config", "project/.config/dprint.json"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.read_file("/project/src/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/project/.config/src/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/project/other/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/project/sub/any.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_format_with_associations_in_dot_config_dir_config() {
    // the association globs are relative to the config file's directory the
    // same as its includes, including for the includes derived from them
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/.config/dprint.json", |config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "associations": ["../src/**/*.other"], "ending": "wasm" }"#);
      })
      .initialize()
      .write_file("/file.txt", "text")
      .write_file("/src/file.other", "text")
      .write_file("/.config/src/file.other", "text")
      .write_file("/file.other", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_wasm");
    assert_eq!(environment.read_file("/src/file.other").unwrap(), "text_wasm");
    assert_eq!(environment.read_file("/.config/src/file.other").unwrap(), "text");
    assert_eq!(environment.read_file("/file.other").unwrap(), "text");
  }

  #[test]
  fn should_ignore_dot_config_file() {
    // a `.config` that's a file isn't a directory to search
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .write_file("/sub/.config", "text")
      .write_file("/sub/file.txt", "text")
      .build();
    environment.set_cwd("/sub/");
    run_test_cli(vec!["fmt", "--allow-no-files"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/sub/.config").unwrap(), "text");
  }

  #[test]
  fn should_not_search_dot_config_dir_of_home_dir() {
    // the home directory's `.config` is where the system's configuration goes
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/home/.config/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin().add_includes("**/*.txt");
      })
      .initialize()
      .write_file("/home/project/file.txt", "text")
      .write_file("/home/.config/file.txt", "text")
      .build();
    environment.set_cwd("/home/project/");
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    err.assert_exit_code(11);
    assert_eq!(environment.read_file("/home/project/file.txt").unwrap(), "text");

    // it's an ordinary directory instead
    environment.clear_logs();
    environment.set_cwd("/home/.config/");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.read_file("/home/.config/file.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_format_incrementally_when_specified_on_cli() {
    let file_path1 = "/subdir/file1.txt";
    let no_change_msg = "No change: /subdir/file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file(&file_path1, "text1")
      .initialize()
      .build();

    // this is now the default
    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");

    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)), true);

    // update the file and ensure it's formatted
    environment.write_file(&file_path1, "asdf").unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "asdf_formatted");

    // update the global config and ensure it's formatted
    environment
      .write_file(
        "./dprint.json",
        r#"{
            "indentWidth": 2,
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)), false);

    // update the plugin config and ensure it's formatted
    environment
      .write_file(
        "./dprint.json",
        r#"{
            "indentWidth": 2,
            "test-plugin": {
                "ending": "custom-formatted",
                "line_width": 80
            },
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "asdf_formatted_custom-formatted");

    // Try this a few times. There was a bug where the config hashmap was being serialized causing
    // random order and the hash to be new each time.
    for _ in 1..4 {
      environment.clear_logs();
      run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
      assert_eq!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)), true);
    }

    // change the cwd and ensure it's not formatted again
    environment.clear_logs();
    environment.set_cwd("/subdir");
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert_eq!(
      environment
        .take_stderr_messages()
        .iter()
        .any(|msg| msg.contains("No change: /subdir/file1.txt")),
      true
    );
  }

  #[test]
  fn should_only_write_incremental_file_when_changed() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/file1.txt", "text1")
      .write_file("/file2.txt", "text2")
      .write_file("/subdir/file3.txt", "text3")
      .initialize()
      .build();
    let read_incremental_file = || {
      let dir = environment.get_cache_dir().join_panic_relative("incremental");
      let entries = collect_dir_entries(&environment, dir.as_ref()).unwrap();
      assert_eq!(entries.len(), 1);
      match &entries[0] {
        DirEntry::File { path, .. } => environment.read_file_bytes(path).unwrap(),
        entry => panic!("Expected a file: {:?}", entry),
      }
    };
    // the plugins hash and then the hashes of each formatted file's path, contents and,
    // when the stats of files are used, its stats, each 8 bytes
    let count_formatted_files = |bytes: &[u8]| -> usize {
      let values_per_file = if should_use_file_stats(IncrementalMode::Auto, &environment) { 3 } else { 2 };
      let file_bytes = bytes.len() - 8;
      assert_eq!(file_bytes % (values_per_file * 8), 0);
      file_bytes / (values_per_file * 8)
    };
    let skipped_msg = "Incremental file unchanged. Skipping write.";

    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert!(!environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));
    let first_bytes = read_incremental_file();
    assert_eq!(count_formatted_files(&first_bytes), 3);

    // nothing changed, so the file is not rewritten and its bytes stay the same
    for _ in 0..3 {
      environment.clear_logs();
      run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
      assert!(environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));
      assert_eq!(read_incremental_file(), first_bytes);
    }

    // formatting a subset of already formatted files learns nothing new, so
    // the file is kept as-is rather than shrunk to just the files seen
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug", "/file1.txt"], &environment).unwrap();
    assert!(environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));
    assert_eq!(read_incremental_file(), first_bytes);

    // a file changed in a partial run, so the file is rewritten with the changed
    // file's entry replaced and the others kept, rather than growing
    environment.write_file("/file1.txt", "asdf").unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug", "/file1.txt"], &environment).unwrap();
    assert!(!environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));
    assert_eq!(count_formatted_files(&read_incremental_file()), 3);

    // a full run that learns nothing new isn't written
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert!(environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));

    // running from a sub directory only covers that directory, so it's a
    // partial run that keeps the entries of the other files
    environment.write_file("/subdir/file3.txt", "asdf3").unwrap();
    environment.set_cwd("/subdir");
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert!(!environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));
    assert_eq!(count_formatted_files(&read_incremental_file()), 3);
    environment.set_cwd("/");

    // a full run with a change writes only the files it saw, pruning a deleted one
    environment.write_file("/file2.txt", "asdf2").unwrap();
    environment.remove_file("/subdir/file3.txt").unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert!(!environment.take_stderr_messages().iter().any(|msg| msg.contains(skipped_msg)));
    assert_eq!(count_formatted_files(&read_incremental_file()), 2);
    environment.clear_logs();
  }

  #[test]
  fn should_store_incremental_file_in_node_modules_when_exists() {
    let no_change_msg = "No change: /file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/file1.txt", "text1")
      .initialize()
      .build();
    environment.mk_dir_all("/node_modules").unwrap();
    let incremental_file_path = &get_node_modules_incremental_file_path(&environment, "/", "");
    let cache_incremental_dir = environment.get_cache_dir().join_panic_relative("incremental");

    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert!(environment.path_exists(incremental_file_path));
    assert!(!environment.path_exists(&cache_incremental_dir));

    // the stored incremental file is used on the next run
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)));

    // without a node_modules folder, it's stored in the cache directory again
    environment.remove_dir_all("/node_modules").unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert!(!environment.path_exists(incremental_file_path));
    assert_eq!(collect_dir_entries(&environment, cache_incremental_dir.as_ref()).unwrap().len(), 1);
  }

  #[test]
  fn should_not_store_incremental_file_in_node_modules_when_disabled() {
    let cases = [
      (Some("0"), false),
      (Some("false"), false),
      (Some(" FALSE "), false),
      (Some("1"), true),
      (Some("true"), true),
      (Some(""), true),
      (None, true),
    ];
    for (value, uses_node_modules) in cases {
      let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
        .with_default_config(|c| {
          c.add_remote_wasm_plugin();
        })
        .write_file("/file1.txt", "text1_formatted")
        .initialize()
        .build();
      environment.mk_dir_all("/node_modules").unwrap();
      environment.set_env_var("DPRINT_NODE_MODULES_CACHE", value);
      let cache_incremental_dir = environment.get_cache_dir().join_panic_relative("incremental");

      run_test_cli(vec!["check"], &environment).unwrap();
      assert_eq!(environment.path_exists("/node_modules/.cache"), uses_node_modules, "{:?}", value);
      assert_eq!(environment.path_exists(&cache_incremental_dir), !uses_node_modules, "{:?}", value);

      // the stored incremental file is used on the next run
      environment.clear_logs();
      run_test_cli(vec!["check", "--log-level=debug"], &environment).unwrap();
      let messages = environment.take_stderr_messages();
      assert!(messages.iter().any(|msg| msg.contains("No change: /file1.txt")), "{:?} {:?}", value, messages);
    }
  }

  #[test]
  fn should_not_use_file_stats_on_ci() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/file1.txt", "text1_formatted")
      .initialize()
      .build();
    environment.set_ci(true);
    let incremental_file_name = || {
      let dir = environment.get_cache_dir().join_panic_relative("incremental");
      let file_paths = get_dir_file_paths(&environment, &dir.to_string_lossy());
      assert_eq!(file_paths.len(), 1);
      file_paths[0].clone()
    };

    run_test_cli(vec!["check"], &environment).unwrap();
    let file_name = incremental_file_name();
    assert!(file_name.ends_with("-v2"), "{}", file_name);

    // the next run uses the same file
    environment.clear_logs();
    run_test_cli(vec!["check", "--log-level=debug"], &environment).unwrap();
    let messages = environment.take_stderr_messages();
    assert!(messages.iter().any(|msg| msg.contains("No change: /file1.txt")), "{:?}", messages);
    assert_eq!(incremental_file_name(), file_name);
  }

  #[test]
  fn should_use_specified_incremental_mode() {
    const CONTENT: &[&str] = &["-v2"];
    // not every version of Windows has what's necessary
    let metadata: &[&str] = if crate::utils::has_fast_file_stat() { &["-v2-stats"] } else { &["-v2"] };
    let config_texts = ["", r#""incremental": "content","#, r#""incremental": "metadata","#, r#""incremental": false,"#];
    // for each of the config texts
    let default = if cfg!(target_os = "macos") { metadata } else { CONTENT };
    let args: [(&str, [&[&str]; 4]); 5] = [
      ("", [default, CONTENT, metadata, &[]]),
      ("--incremental", [default, CONTENT, metadata, default]),
      ("--incremental=content", [CONTENT; 4]),
      ("--incremental=metadata", [metadata; 4]),
      ("--incremental=false", [&[]; 4]),
    ];
    for (arg, expected) in args {
      for (config_text, expected) in config_texts.iter().zip(expected) {
        let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
          .write_file("/file1.txt", "text1_formatted")
          .build();
        let plugin = "https://plugins.dprint.dev/test-plugin.wasm";
        let text = format!(r#"{{ {} "plugins": ["{}"] }}"#, config_text, plugin);
        environment.write_file("/dprint.json", &text).unwrap();
        let mut cli_args = vec!["check"];
        cli_args.extend(Some(arg).filter(|arg| !arg.is_empty()));
        run_test_cli(cli_args, &environment).unwrap();
        environment.clear_logs();
        let dir = environment.get_cache_dir().join_panic_relative("incremental");
        let file_paths = if environment.path_exists(&dir) {
          get_dir_file_paths(&environment, &dir.to_string_lossy())
        } else {
          Vec::new()
        };
        let suffixes = file_paths.iter().map(|path| &path[path.rfind("-v").unwrap()..]).collect::<Vec<_>>();
        assert_eq!(suffixes, expected, "{:?} {}", arg, config_text);
      }
    }
  }

  #[test]
  fn should_use_incremental_mode_of_env_var() {
    // env var, cli arg, config text, whether it's incremental
    let cases = [
      ("false", "", "", false),
      ("0", "", r#""incremental": true,"#, false),
      ("false", "--incremental", "", true),
      ("false", "--incremental=content", "", true),
      ("true", "", r#""incremental": false,"#, true),
      ("content", "", r#""incremental": false,"#, true),
      ("content", "--incremental=false", "", false),
      ("content", "--skip-stable-format", "", false),
      ("", "", r#""incremental": false,"#, false),
      ("other", "", r#""incremental": false,"#, false),
      ("other", "", "", true),
    ];
    for (env_var, arg, config_text, expected) in cases {
      let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
        .write_file("/file1.txt", "text1_formatted")
        .build();
      let plugin = "https://plugins.dprint.dev/test-plugin.wasm";
      let text = format!(r#"{{ {} "plugins": ["{}"] }}"#, config_text, plugin);
      environment.write_file("/dprint.json", &text).unwrap();
      environment.set_env_var("DPRINT_INCREMENTAL", Some(env_var));
      let mut cli_args = vec!["fmt"];
      cli_args.extend(Some(arg).filter(|arg| !arg.is_empty()));
      run_test_cli(cli_args, &environment).unwrap();
      let dir = environment.get_cache_dir().join_panic_relative("incremental");
      assert_eq!(environment.path_exists(&dir), expected, "{:?} {:?} {:?}", env_var, arg, config_text);
      let messages = environment.take_stderr_messages();
      let warnings = messages.iter().filter(|msg| msg.contains("DPRINT_INCREMENTAL")).collect::<Vec<_>>();
      if env_var == "other" {
        assert_eq!(
          warnings,
          vec!["Ignoring unknown value \"other\" in DPRINT_INCREMENTAL. Expected \"true\", \"false\", \"content\", or \"metadata\"."]
        );
      } else {
        assert!(warnings.is_empty(), "{:?}", warnings);
      }
      environment.clear_logs();
    }
  }

  #[test]
  fn should_store_incremental_files_of_workspace_in_node_modules() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      // has its own node_modules, so uses it
      .with_local_config("/packages/a/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      // has no node_modules, so uses the root's
      .with_local_config("/packages/b/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .write_file("/packages/a/file.txt", "text")
      .write_file("/packages/b/file.txt", "text")
      .initialize()
      .build();
    for dir in ["/.git", "/node_modules", "/packages/a/node_modules"] {
      environment.mk_dir_all(dir).unwrap();
    }

    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(
      get_dir_file_paths(&environment, "/node_modules/.cache/dprint"),
      sorted(vec![
        get_node_modules_incremental_file_path(&environment, "/", ""),
        get_node_modules_incremental_file_path(&environment, "/", "packages/b"),
      ])
    );
    assert_eq!(
      get_dir_file_paths(&environment, "/packages/a/node_modules/.cache/dprint"),
      vec![get_node_modules_incremental_file_path(&environment, "/packages/a", "")]
    );
    assert!(!environment.path_exists(environment.get_cache_dir().join_panic_relative("incremental")));

    // each config file uses its own incremental file on the next run
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    let stderr_messages = environment.take_stderr_messages();
    for file_path in ["/file.txt", "/packages/a/file.txt", "/packages/b/file.txt"] {
      assert!(
        stderr_messages.iter().any(|msg| msg.contains(&format!("No change: {}", file_path))),
        "{file_path}: {stderr_messages:?}"
      );
    }
  }

  #[test]
  fn should_only_search_ancestors_for_node_modules_within_git_repo() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/project/sub/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/project/sub/file.txt", "text")
      .initialize()
      .build();
    environment.mk_dir_all("/project/node_modules").unwrap();
    environment.set_cwd("/project/sub");
    let cache_incremental_dir = environment.get_cache_dir().join_panic_relative("incremental");

    // not in a git repo, so the ancestor's node_modules isn't used
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert!(!environment.path_exists("/project/node_modules/.cache"));
    assert_eq!(collect_dir_entries(&environment, cache_incremental_dir.as_ref()).unwrap().len(), 1);

    // within the git repo, so it's used
    // (a .git file like in a linked worktree or submodule)
    environment.write_file("/project/.git", "gitdir: /other/.git/worktrees/project").unwrap();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(
      get_dir_file_paths(&environment, "/project/node_modules/.cache/dprint"),
      vec![get_node_modules_incremental_file_path(&environment, "/project", "sub")]
    );
    environment.clear_logs();
  }

  #[test]
  fn should_warn_and_format_when_incremental_file_corrupt() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/file1.txt", "text1_formatted")
      .initialize()
      .build();
    environment.mk_dir_all("/node_modules").unwrap();
    let incremental_file_path = &get_node_modules_incremental_file_path(&environment, "/", "");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    environment.write_file(incremental_file_path, "corrupt").unwrap();

    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    let stderr_messages = environment.take_stderr_messages();
    assert!(
      stderr_messages
        .iter()
        .any(|msg| msg.contains("Error reading incremental file") && msg.contains("The file is corrupt."))
    );
    assert!(!stderr_messages.iter().any(|msg| msg.contains("No change: /file1.txt")));

    // the file is written again, so the next run uses it
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert!(environment.take_stderr_messages().iter().any(|msg| msg.contains("No change: /file1.txt")));
  }

  #[test]
  fn should_check_config_diagnostics_when_config_changes_with_incremental() {
    // regression test for https://github.com/dprint/dprint/issues/403
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file(&file_path1, "text1")
      .build();

    // first run with a valid config -- caches the file as formatted
    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");

    // now introduce a config diagnostic (unknown property)
    environment
      .write_file(
        "./dprint.json",
        r#"{
          "test-plugin": { "non-existent": 25 },
          "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();

    // the diagnostic should be reported even though the file is unchanged and cached
    let err = run_test_cli(vec!["fmt", "--incremental"], &environment).err().unwrap();
    assert_eq!(err.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-plugin]: Unknown property in configuration (non-existent)",
        "[test-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );

    // running again with the same invalid config should report the diagnostic again
    // (the invalid config must never get cached as "formatted")
    let err = run_test_cli(vec!["fmt", "--incremental"], &environment).err().unwrap();
    assert_eq!(err.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-plugin]: Unknown property in configuration (non-existent)",
        "[test-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );
  }

  #[test]
  fn should_format_incrementally_when_specified_via_config() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().set_incremental(true);
      })
      .initialize()
      .write_file(&file_path1, "text1")
      .build();

    run_test_cli(vec!["fmt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");

    environment.clear_logs();
    run_test_cli(vec!["fmt", "--log-level=debug"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages().iter().any(|msg| msg.contains("No change: /file1.txt")), true);
  }

  #[test]
  fn should_format_incrementally_when_config_override_changes() {
    let file_path = "/package.txt";
    let no_change_msg = "No change: /package.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": {
              "files": "**/package.txt",
              "ending": "package"
            }
          }"#,
        );
      })
      .write_file(file_path, "text")
      .build();

    run_test_cli(vec!["fmt", "--incremental"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(file_path).unwrap(), "text_package");

    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)), true);

    environment
      .write_file(
        "./dprint.json",
        r#"{
          "test-plugin": {
            "ending": "base",
            "overrides": {
              "files": "**/package.txt",
              "ending": "updated"
            }
          },
          "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();
    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental", "--log-level=debug"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)), false);
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(file_path).unwrap(), "text_package_updated");
  }

  #[test]
  fn incremental_should_error_for_unstable_format() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "unstable_fmt_true")
      .build();

    let result = run_test_cli(vec!["fmt", "--incremental"], &environment).err().unwrap();

    assert_eq!(result.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        concat!(
          "Error formatting /file1.txt. Message: Formatting not stable. Bailed after 5 tries. ",
          "This indicates a bug in the plugin where it formats the file differently each time."
        )
        .to_string()
      ]
    );
  }

  #[test]
  fn incremental_should_error_for_unstable_format_that_errors() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "unstable_fmt_then_error")
      .build();

    let result = run_test_cli(vec!["fmt", "--incremental"], &environment).err().unwrap();

    assert_eq!(result.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        concat!(
          "Error formatting /file1.txt. Message: Formatting succeeded initially, but failed when ensuring a ",
          "stable format. This is most likely a bug in the plugin where the text it produces is not ",
          "syntactically correct. Please report this as a bug to the plugin that formatted this file.\n\n",
          "Did error."
        )
        .to_string()
      ]
    );
  }

  #[test]
  fn should_format_incrementally_with_check() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file(&file_path1, "text1_formatted")
      .initialize()
      .build();

    run_test_cli(vec!["check", "--incremental"], &environment).unwrap();
    run_test_cli(vec!["check", "--incremental"], &environment).unwrap();

    environment.write_file(file_path1, "text1").unwrap();
    let err = run_test_cli(vec!["check", "--incremental"], &environment).unwrap_err();
    err.assert_exit_code(20);

    environment.write_file(file_path1, "text1_formatted").unwrap();
    run_test_cli(vec!["check", "--incremental"], &environment).unwrap();
    run_test_cli(vec!["check", "--incremental"], &environment).unwrap();
    environment.clear_logs();
  }

  #[test]
  fn should_format_without_incremental_when_specified() {
    let file_path1 = "/subdir/file1.txt";
    let no_change_msg = "No change:";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file(&file_path1, "text1")
      .initialize()
      .build();

    run_test_cli(vec!["fmt", "--incremental=false"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text1_formatted");

    environment.clear_logs();
    run_test_cli(vec!["fmt", "--incremental=false", "--log-level=debug"], &environment).unwrap();
    assert!(!environment.take_stderr_messages().iter().any(|msg| msg.contains(no_change_msg)));
  }

  #[test]
  fn allow_skipping_stable_format() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path1, "unstable_fmt_true")
      .build();

    run_test_cli(vec!["fmt", "--skip-stable-format", "*.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "unstable_fmt_false_formatted");
  }

  #[test]
  fn should_not_output_when_no_files_need_formatting() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file.txt", "text_formatted")
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
  }

  #[test]
  fn should_format_with_diff() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file.txt", "const t=4;")
      .build();
    run_test_cli(vec!["fmt", "--diff", "/file.txt"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        format!(
          "{}\n{}\n--",
          format!("{} /file.txt:", colors::red_bold("from").to_string()),
          get_difference("const t=4;", "const t=4;_formatted"),
        ),
        get_singular_formatted_text()
      ]
    );
  }

  #[test]
  fn should_not_output_when_no_files_need_formatting_for_check() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "text_formatted")
      .build();
    run_test_cli(vec!["check", "/file.txt"], &environment).unwrap();
  }

  #[test]
  fn should_output_when_a_file_need_formatting_for_check() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file.txt", "const t=4;")
      .build();
    let err = run_test_cli(vec!["check", "/file.txt"], &environment).unwrap_err();
    err.assert_exit_code(20);
    assert_eq!(err.to_string(), get_singular_check_text());
    assert_eq!(
      environment.take_stdout_messages(),
      vec![format!(
        "{}\n{}\n--",
        format!("{} /file.txt:", colors::red_bold("from").to_string()),
        get_difference("const t=4;", "const t=4;_formatted"),
      ),]
    );
  }

  #[test]
  fn should_output_when_files_need_formatting_for_check() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "const t=4;")
      .write_file("/file2.txt", "const t=5;")
      .build();

    let err = run_test_cli(vec!["check", "/file1.txt", "/file2.txt"], &environment).unwrap_err();
    err.assert_exit_code(20);
    assert_eq!(err.to_string(), get_plural_check_text(2));
    let mut logged_messages = environment.take_stdout_messages();
    logged_messages.sort(); // the order is not deterministic
    assert_eq!(
      logged_messages,
      vec![
        format!(
          "{}\n{}\n--",
          format!("{} /file1.txt:", colors::red_bold("from").to_string()),
          get_difference("const t=4;", "const t=4;_formatted"),
        ),
        format!(
          "{}\n{}\n--",
          format!("{} /file2.txt:", colors::red_bold("from").to_string()),
          get_difference("const t=5;", "const t=5;_formatted"),
        ),
      ]
    );
  }

  #[test]
  fn should_output_list_different_when_files_need_formatting_for_check() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "const t=4;")
      .write_file("/file2.txt", "const t=5;")
      .build();

    let err = run_test_cli(vec!["check", "--list-different", "/file1.txt", "/file2.txt"], &environment).unwrap_err();
    err.assert_exit_code(20);
    assert_eq!(err.to_string(), ""); // no output because we outputted the files
    let mut logged_messages = environment.take_stdout_messages();
    logged_messages.sort(); // the order is not deterministic
    assert_eq!(logged_messages, vec!["/file1.txt", "/file2.txt",]);
  }

  #[test]
  fn should_exit_on_first_unformatted_file_with_fail_fast() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "const t=4;")
      .write_file("/file2.txt", "const t=5;")
      .write_file("/file3.txt", "const t=6;")
      .build();
    environment.set_max_threads(1); // ensure files are checked sequentially

    let err = run_test_cli(vec!["check", "--fail-fast", "/file1.txt", "/file2.txt", "/file3.txt"], &environment).unwrap_err();
    err.assert_exit_code(20);
    // With fail-fast, only one file should be output (the first unformatted one found)
    let logged_messages = environment.take_stdout_messages();
    assert_eq!(logged_messages.len(), 1);
    // Verify the message contains the expected format
    assert!(logged_messages[0].contains("from"));
    assert!(logged_messages[0].contains("/file"));
  }

  #[test]
  fn should_exit_on_first_unformatted_file_with_fail_fast_and_list_different() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/file1.txt", "const t=4;")
      .write_file("/file2.txt", "const t=5;")
      .write_file("/file3.txt", "const t=6;")
      .build();
    environment.set_max_threads(1); // ensure files are checked sequentially

    let err = run_test_cli(
      vec!["check", "--fail-fast", "--list-different", "/file1.txt", "/file2.txt", "/file3.txt"],
      &environment,
    )
    .unwrap_err();
    err.assert_exit_code(20);
    // With fail-fast and list-different, only one file path should be output
    let logged_messages = environment.take_stdout_messages();
    assert_eq!(logged_messages.len(), 1);
    assert!(logged_messages[0].contains("/file"));
  }

  #[test]
  fn should_fail_on_change_when_files_formatted() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "const t=4;")
      .build();
    let err = run_test_cli(vec!["fmt", "--fail-on-change", "/file.txt"], &environment).unwrap_err();
    err.assert_exit_code(20);
    assert_eq!(err.to_string(), get_singular_check_text());
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // file should still be formatted
    assert_eq!(environment.read_file(&file_path).unwrap(), "const t=4;_formatted");
  }

  #[test]
  fn should_not_fail_on_change_when_no_files_formatted() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "text_formatted")
      .build();
    run_test_cli(vec!["fmt", "--fail-on-change", "/file.txt"], &environment).unwrap();
    assert!(environment.take_stdout_messages().is_empty());
  }

  #[test]
  fn should_handle_bom() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(&file_path, "\u{FEFF}text")
      .build();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "\u{FEFF}text_formatted");
  }

  #[test]
  fn should_format_for_stdin_fmt_with_file_name() {
    // it should not output anything when downloading plugins
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("/test/**.txt").add_remote_wasm_plugin();
      })
      .build();

    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "file.txt"], &environment, test_std_in).unwrap();
    // should format even though it wasn't matched because an absolute path wasn't provided
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_format_line_ranges_for_stdin_fmt() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
    let run = |args: Vec<&str>, text: &str| {
      let mut all_args = vec!["fmt", "--stdin", "file.txt"];
      all_args.extend(args);
      run_test_cli_with_stdin(all_args, &environment, TestStdInReader::from(text)).unwrap();
      environment.take_stdout_messages()
    };

    // the test plugin replaces the range with _formatted_ and
    // leaves the text alone when it ends with _formatted
    let text = "line1\nline2\nline3\nline4\n_formatted";
    assert_eq!(run(vec!["--lines", "2-2"], text), vec!["line1\n_formatted_\nline3\nline4\n_formatted"]);
    assert_eq!(run(vec!["--lines=2-3"], text), vec!["line1\n_formatted_\nline4\n_formatted"]);
    // multiple ranges in any order
    assert_eq!(
      run(vec!["--lines", "1", "--lines", "4-4", "--lines", "2-2"], text),
      vec!["_formatted_\nline3\n_formatted_\n_formatted"]
    );
    // overlapping ranges are formatted as one
    assert_eq!(run(vec!["--lines", "2-3", "--lines", "3-4"], text), vec!["line1\n_formatted_\n_formatted"]);
    // excludes the carriage return
    let crlf_text = "line1\r\nline2\r\n_formatted";
    assert_eq!(run(vec!["--lines", "1-1"], crlf_text), vec!["_formatted_\r\nline2\r\n_formatted"]);
    assert_eq!(run(vec!["--lines", "2-2"], crlf_text), vec!["line1\r\n_formatted_\r\n_formatted"]);
    // past the end of the text
    assert_eq!(run(vec!["--lines", "6-7"], text), vec![text]);
    assert_eq!(run(vec!["--lines", "50-60"], text), vec![text]);
  }

  #[test]
  fn should_format_line_ranges_for_file() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file(file_path, "line1\nline2\nline3\n_formatted")
      .write_file("/other.txt", "text")
      .build();
    run_test_cli(vec!["fmt", "--lines", "1-1", "--lines", "3-3", file_path], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(file_path).unwrap(), "_formatted_\nline2\n_formatted_\n_formatted");

    // nothing to format
    run_test_cli(vec!["fmt", "--lines", "10-12", file_path], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), Vec::<String>::new());
    assert_eq!(environment.read_file(file_path).unwrap(), "_formatted_\nline2\n_formatted_\n_formatted");

    // a range without a file path needs a single file
    let err = run_test_cli(vec!["fmt", "--lines", "1-1"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      concat!(
        "A --lines flag without a file path can only be used when formatting a single file, but 2 files were found. ",
        "Specify the file each range is for (ex. --lines path/to/file.ts:10-20).",
      )
    );
    assert_eq!(environment.read_file("/other.txt").unwrap(), "text");
  }

  fn build_line_ranges_environment() -> TestEnvironment {
    // the test plugin replaces a range with _formatted_ and
    // leaves the text alone when it ends with _formatted
    TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/a.txt", "a1\na2\na3\n_formatted")
      .write_file("/sub/b.txt", "b1\nb2\n_formatted")
      .write_file("/c.txt", "c")
      .write_file("/d.txt", "d")
      .build()
  }

  #[test]
  fn should_format_line_ranges_for_multiple_files() {
    let environment = build_line_ranges_environment();
    run_test_cli(vec!["fmt", "--lines", "/a.txt:1-1,3", "--lines", "sub/b.txt:2-2"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/a.txt").unwrap(), "_formatted_\na2\n_formatted_\n_formatted");
    assert_eq!(environment.read_file("/sub/b.txt").unwrap(), "b1\n_formatted_\n_formatted");
    // only the files with line ranges are formatted
    assert_eq!(environment.read_file("/c.txt").unwrap(), "c");
    assert_eq!(environment.read_file("/d.txt").unwrap(), "d");
  }

  #[test]
  fn should_format_line_ranges_with_globs() {
    let environment = build_line_ranges_environment();
    // a file that's also matched by a glob only has its lines formatted
    run_test_cli(vec!["fmt", "--lines", "/a.txt:2-2", "--", "/*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file("/a.txt").unwrap(), "a1\n_formatted_\na3\n_formatted");
    assert_eq!(environment.read_file("/c.txt").unwrap(), "c_formatted");
    assert_eq!(environment.read_file("/d.txt").unwrap(), "d_formatted");
    assert_eq!(environment.read_file("/sub/b.txt").unwrap(), "b1\nb2\n_formatted");
  }

  #[test]
  fn should_error_for_line_ranges_of_directory() {
    // a glob isn't tested here because the test environment's canonicalize never fails
    let environment = build_line_ranges_environment();
    let err = run_test_cli(vec!["fmt", "--lines", "/sub:1-1"], &environment).err().unwrap();
    assert_eq!(err.to_string(), "Lines can only be specified for a file path, but '/sub' is a directory.");
    let test_std_in = TestStdInReader::from(
      "/a.txt:1-1
/sub:2
",
    );
    let err = run_test_cli_with_stdin(vec!["fmt", "--stdin-files"], &environment, test_std_in).err().unwrap();
    assert_eq!(err.to_string(), "Lines can only be specified for a file path, but '/sub' is a directory.");
    // nothing was formatted
    assert_eq!(
      environment.read_file("/a.txt").unwrap(),
      "a1
a2
a3
_formatted"
    );
    assert_eq!(
      environment.read_file("/sub/b.txt").unwrap(),
      "b1
b2
_formatted"
    );
  }

  #[test]
  fn should_format_line_ranges_for_file_with_glob_chars_in_name() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .write_file("/[id].txt", "a1\na2\n_formatted")
      .write_file("/other.txt", "text")
      .build();
    run_test_cli(vec!["fmt", "--lines", "/[id].txt:2"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/[id].txt").unwrap(), "a1\n_formatted_\n_formatted");
    assert_eq!(environment.read_file("/other.txt").unwrap(), "text");
  }

  #[test]
  fn should_format_line_ranges_and_entire_files() {
    let environment = build_line_ranges_environment();
    run_test_cli(vec!["fmt", "--lines", "/a.txt:2-2", "--", "/a.txt", "/c.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/a.txt").unwrap(), "a1\n_formatted_\na3\n_formatted");
    // a file without line ranges is formatted in its entirety
    assert_eq!(environment.read_file("/c.txt").unwrap(), "c_formatted");
    assert_eq!(environment.read_file("/sub/b.txt").unwrap(), "b1\nb2\n_formatted");
    assert_eq!(environment.read_file("/d.txt").unwrap(), "d");
  }

  #[test]
  fn should_format_line_ranges_from_stdin_files() {
    let environment = build_line_ranges_environment();
    let test_std_in = TestStdInReader::from("/a.txt:1-1,3\n/c.txt\n/sub/b.txt:2\n");
    run_test_cli_with_stdin(vec!["fmt", "--stdin-files"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file("/a.txt").unwrap(), "_formatted_\na2\n_formatted_\n_formatted");
    assert_eq!(environment.read_file("/sub/b.txt").unwrap(), "b1\n_formatted_\n_formatted");
    assert_eq!(environment.read_file("/c.txt").unwrap(), "c_formatted");
    assert_eq!(environment.read_file("/d.txt").unwrap(), "d");
  }

  #[test]
  fn should_not_use_incremental_when_formatting_line_ranges() {
    let environment = build_line_ranges_environment();
    run_test_cli(vec!["fmt", "--incremental", "--lines", "/a.txt:1-1"], &environment).unwrap();
    assert_eq!(environment.read_file("/a.txt").unwrap(), "_formatted_\na2\na3\n_formatted");
    environment.take_stdout_messages();
    // the other lines still get formatted afterwards
    run_test_cli(vec!["fmt", "--incremental", "--lines", "/a.txt:2-2"], &environment).unwrap();
    assert_eq!(environment.read_file("/a.txt").unwrap(), "_formatted_\n_formatted_\na3\n_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_format_stdin_with_config_overrides() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": {
              "files": "**/package.txt",
              "ending": "package"
            }
          }"#,
        );
      })
      .build();
    let test_std_in = TestStdInReader::from("text");

    run_test_cli_with_stdin(vec!["fmt", "--stdin", "package.txt"], &environment, test_std_in).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec!["text_package"]);
  }

  #[test]
  fn should_format_for_stdin_fmt_with_shebang() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "txt"
          }"##,
        );
      })
      .build();

    // extensionless file with a mapped shebang
    let test_std_in = TestStdInReader::from(
      "#!/bin/sh
text",
    );
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "scripts/build"], &environment, test_std_in).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        "#!/bin/sh
text_formatted"
      ]
    );

    // no shebang, so it's output as-is
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "scripts/build"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text"]);
  }

  #[test]
  fn should_format_for_stdin_fmt_with_extension() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("/test/**.txt").add_remote_wasm_plugin();
      })
      .build();

    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "txt"], &environment, test_std_in).unwrap();
    // should format even though it wasn't matched because an absolute path wasn't provided
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );

    // now try with a leading period
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", ".txt"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);
  }

  #[test]
  fn should_stdin_fmt_calling_other_plugin() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    let test_std_in = TestStdInReader::from("plugin: format this text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "file.txt"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["plugin: format this text_formatted_process_formatted"]);
  }

  #[test]
  fn should_handle_error_for_stdin_fmt() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .build(); // don't initialize
    let test_std_in = TestStdInReader::from("should_error");
    let error_message = run_test_cli_with_stdin(vec!["fmt", "--stdin", "file.txt"], &environment, test_std_in)
      .err()
      .unwrap();
    assert_eq!(error_message.to_string(), "Did error.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_ensure_stable_format_for_stdin_fmt() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .build();
    let test_std_in = TestStdInReader::from("unstable_fmt_true");
    let error_message = run_test_cli_with_stdin(vec!["fmt", "--stdin", "file.txt"], &environment, test_std_in)
      .err()
      .unwrap();
    assert_eq!(
      error_message.to_string(),
      "Formatting not stable. Bailed after 5 tries. This indicates a bug in the plugin where it formats the file differently each time."
    );
  }

  #[test]
  fn should_allow_skipping_stable_format_for_stdin_fmt() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .build();
    let test_std_in = TestStdInReader::from("unstable_fmt_true");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "file.txt", "--skip-stable-format"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["unstable_fmt_false_formatted"]);
  }

  #[test]
  fn should_format_for_stdin_with_absolute_paths() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("/src/**.*").add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "")
      .write_file("/src/file.txt", "")
      .build();
    // not matching file
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "/file.txt"], &environment, test_std_in.clone()).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text"]);

    // matching file
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "/src/file.txt"], &environment, test_std_in.clone()).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);

    // override what's in the config when overriding
    run_test_cli_with_stdin(
      vec!["fmt", "--stdin", "/file.txt", "--includes-override", "**/*.txt"],
      &environment,
      test_std_in,
    )
    .unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);
  }

  #[test]
  fn should_not_format_stdin_file_excluded_by_arg_with_glob_chars() {
    // stdin matching must agree with a normal `fmt` about an exclude arg
    // naming an existing directory with glob characters
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/[a]/file.txt", "")
      .build();

    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "/[a]/file.txt", "--excludes", "[a]"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text"]);
  }

  #[test]
  fn should_not_format_stdin_resolving_config_file_from_provided_path_when_relative() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("./**/*.txt").add_remote_wasm_plugin();
      })
      .with_local_config("./sub-dir/dprint.json", |c| {
        c.add_includes("./**/*.txt")
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "new_ending" }"#);
      })
      .build();
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "sub-dir/file.txt"], &environment, test_std_in).unwrap();
    // Should use cwd since the absolute path wasn't provided. In order to use the proper config file,
    // the absolute path must be provided instead of a relative one in order to properly pick up
    // inclusion/exclusion rules and the proper configuration file.
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_format_stdin_resolving_config_file_from_provided_path_when_absolute() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("./**/*.txt").add_remote_wasm_plugin();
      })
      .with_local_config("/sub-dir/dprint.json", |c| {
        c.add_includes("./**/*.txt")
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "new_ending" }"#);
      })
      .write_file("/sub-dir/file.txt", "test")
      .initialize()
      .build();
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "/sub-dir/file.txt"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_new_ending"]);
  }

  #[test]
  fn should_format_stdin_resolving_config_file_in_dot_config_dir_from_provided_path() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_includes("./**/*.txt").add_remote_wasm_plugin();
      })
      .with_local_config("/sub-dir/.config/dprint.json", |c| {
        c.add_includes("**/*.txt")
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "new_ending" }"#);
      })
      .write_file("/sub-dir/.config/file.txt", "test")
      .initialize()
      .build();
    // a file in the `.config` directory is formatted with the config file found
    // for its parent directory
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "/sub-dir/.config/file.txt"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_new_ending"]);
    let test_std_in = TestStdInReader::from("text");
    run_test_cli_with_stdin(vec!["fmt", "--stdin", "/sub-dir/file.txt"], &environment, test_std_in).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_new_ending"]);
  }

  #[test]
  fn should_format_stdin_file_outside_dir_of_config_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config/dprint.json", |c| {
        c.add_remote_wasm_plugin();
      })
      .write_file("/home/file.txt", "")
      .build();
    let test_std_in = TestStdInReader::from("text");

    // the explicitly specified config file governs explicitly specified paths
    // anywhere, the same way it does for a `fmt` path arg
    run_test_cli_with_stdin(
      vec!["fmt", "--config", "/config/dprint.json", "--stdin", "/home/file.txt"],
      &environment,
      test_std_in.clone(),
    )
    .unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text_formatted"]);

    // still not formatted when excluded
    run_test_cli_with_stdin(
      vec!["fmt", "--config", "/config/dprint.json", "--stdin", "/home/file.txt", "--excludes", "home"],
      &environment,
      test_std_in,
    )
    .unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["text"]);
  }

  #[test]
  fn should_only_apply_floating_config_patterns_to_stdin_file_outside_dir_of_config_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_includes("src/**/*.txt")
          .add_includes("**/*_any.txt")
          .add_excludes("**/skip_any.txt")
          .add_excludes("./sub");
      })
      .build();
    let test_std_in = TestStdInReader::from("text");

    for (path, expected) in [
      // patterns matching at any depth apply outside the config file's directory
      ("/home/file_any.txt", "text_formatted"),
      ("/home/skip_any.txt", "text"),
      // ...while the anchored patterns stay relative to the config file's directory
      ("/home/file.txt", "text"),
      ("/src/file.txt", "text"),
      ("/home/src/file.txt", "text"),
      ("/sub/file_any.txt", "text_formatted"),
      ("/config/src/file.txt", "text_formatted"),
      ("/config/sub/file_any.txt", "text"),
    ] {
      run_test_cli_with_stdin(
        vec!["fmt", "--config", "/config/dprint.json", "--stdin", path],
        &environment,
        test_std_in.clone(),
      )
      .unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![expected], "path: {}", path);
    }
  }

  #[test]
  fn should_not_format_stdin_file_within_ancestor_includes_base_of_config_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/a/config/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_includes("../other/**/*.txt").add_includes("**/*.txt");
      })
      .build();
    let test_std_in = TestStdInReader::from("text");

    for (path, expected) in [
      // outside the directory the includes are based at
      ("/b/file.txt", "text_formatted"),
      // within it, so not matched the same as for a `fmt` path arg
      ("/a/sibling/file.txt", "text"),
    ] {
      run_test_cli_with_stdin(
        vec!["fmt", "--config", "/a/config/dprint.json", "--stdin", path],
        &environment,
        test_std_in.clone(),
      )
      .unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![expected], "path: {}", path);
    }
  }

  #[test]
  fn should_only_apply_floating_config_patterns_to_path_args_outside_dir_of_config_arg() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/config/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_includes("src/**/*.txt")
          .add_includes("**/*_any.txt")
          .add_excludes("**/skip_any.txt")
          .add_excludes("./sub");
      })
      .write_file("/home/file_any.txt", "text")
      .write_file("/home/skip_any.txt", "text")
      .write_file("/home/file.txt", "text")
      .write_file("/src/file.txt", "text")
      .write_file("/home/src/file.txt", "text")
      .write_file("/sub/file_any.txt", "text")
      .build();

    // the same as when the paths are provided to `--stdin`
    run_test_cli(
      vec![
        "fmt",
        "--config",
        "/config/dprint.json",
        "/home/file_any.txt",
        "/home/skip_any.txt",
        "/home/file.txt",
        "/src/file.txt",
        "/home/src/file.txt",
        "/sub/file_any.txt",
      ],
      &environment,
    )
    .unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/home/file_any.txt").unwrap(), "text_formatted");
    assert_eq!(environment.read_file("/home/skip_any.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/home/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/src/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/home/src/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/sub/file_any.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_error_if_process_plugin_has_no_checksum_in_config() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .with_default_config(|c| {
        c.clear_plugins().add_plugin("https://plugins.dprint.dev/test-process.json");
      })
      .write_file("/test.txt_ps", "")
      .build();
    let err = run_test_cli(vec!["fmt", "*.*"], &environment).err().unwrap();
    err.assert_exit_code(12);
    let actual_plugin_file_checksum = TestProcessPluginFile::default().checksum();

    assert_eq!(
      err.to_string(),
      format!(
        concat!(
          "Error resolving plugin https://plugins.dprint.dev/test-process.json: The plugin must have a checksum specified ",
          "for security reasons since it is not a Wasm plugin. Check the plugin's release notes for what the checksum is or if ",
          "you trust the source, you may specify: https://plugins.dprint.dev/test-process.json@{}"
        ),
        actual_plugin_file_checksum,
      ),
    );
  }

  #[test]
  fn should_format_with_wasm_plugin_in_process_plugin_manifest() {
    let manifest_url = "https://plugins.dprint.dev/test-plugin.json";
    let manifest = serde_json::json!({
      "schemaVersion": 2,
      "name": "test-plugin",
      "version": "0.2.0",
      "any": { "reference": "./test-plugin.wasm", "checksum": test_helpers::get_test_wasm_plugin_checksum() },
    })
    .to_string();
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_plugin(&format!("{}@{}", manifest_url, crate::utils::get_sha256_checksum(manifest.as_bytes())));
      })
      .write_file("/test.txt", "text")
      .build();
    environment.add_remote_file_bytes(manifest_url, manifest.into_bytes());
    run_test_cli(vec!["fmt", "*.*"], &environment).unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/test.txt").unwrap(), "text_formatted");
  }

  #[test]
  fn should_resolve_wasm_plugin_behind_redirect() {
    // Regression test: GitHub Releases redirects .wasm URLs to a CDN URL without
    // the .wasm extension. Plugin type detection must use the original URL.
    let original_url = "https://plugins.dprint.dev/test-plugin.wasm";
    let redirected_url = "https://release-assets.githubusercontent.com/github-production-release-asset/abc123";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin_at_url(redirected_url)
      .with_default_config(|c| {
        c.add_plugin(original_url);
      })
      .write_file("/test.txt", "text")
      .build();
    environment.add_remote_file_redirect(original_url, redirected_url);
    run_test_cli(vec!["fmt", "*.*"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages(), vec![format!("Compiling {}", redirected_url)]);
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
  }

  #[test]
  fn should_use_extended_config_checksum_for_wasm_plugin_specified_without_one() {
    // the plugin is deduped down to the local config's entry, which specifies no
    // checksum, so the extended config's checksum must carry over to it
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.add_remote_wasm_plugin_with_checksum("asdf");
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""https://dprint.dev/shared.json""#).add_remote_wasm_plugin();
      })
      .write_file("/test.txt", "")
      .build();
    let actual_plugin_file_checksum = test_helpers::get_test_wasm_plugin_checksum();
    let err = run_test_cli(vec!["fmt", "*.*"], &environment).err().unwrap();
    err.assert_exit_code(12);

    assert_eq!(
      err.to_string(),
      format!(
        concat!(
          "Error resolving plugin https://plugins.dprint.dev/test-plugin.wasm: Invalid checksum specified ",
          "in configuration file. Check the plugin's release notes for what the expected checksum is.\n\n",
          "The checksum did not match the expected checksum.\n\n",
          "Actual: {}\n",
          "Expected: asdf"
        ),
        actual_plugin_file_checksum,
      )
    );
  }

  #[test]
  fn should_use_extended_config_checksum_for_process_plugin_specified_without_one() {
    // a process plugin requires a checksum, so dropping the extended config's
    // checksum when deduping would fail this outright
    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .with_local_config("/shared.json", |c| {
        c.add_remote_process_plugin();
      })
      .with_default_config(|c| {
        c.add_config_section("extends", r#""./shared.json""#)
          .add_plugin("https://plugins.dprint.dev/test-process.json");
      })
      .write_file("/test.txt_ps", "text")
      .build();

    run_test_cli(vec!["fmt", "*.*"], &environment).unwrap();

    environment.take_stdout_messages();
    environment.take_stderr_messages();
    assert_eq!(environment.read_file("/test.txt_ps").unwrap(), "text_formatted_process");
  }

  #[test]
  fn should_error_if_process_plugin_has_wrong_checksum_in_config() {
    let environment = TestEnvironmentBuilder::with_remote_process_plugin()
      .with_default_config(|c| {
        c.add_remote_process_plugin_with_checksum("asdf");
      })
      .write_file("/test.txt_ps", "")
      .build();
    let actual_plugin_file_checksum = TestProcessPluginFile::default().checksum();
    let err = run_test_cli(vec!["fmt", "*.*"], &environment).err().unwrap();
    err.assert_exit_code(12);

    assert_eq!(
      err.to_string(),
      format!(
        concat!(
          "Error resolving plugin https://plugins.dprint.dev/test-process.json: Invalid checksum specified ",
          "in configuration file. Check the plugin's release notes for what the expected checksum is.\n\n",
          "The checksum did not match the expected checksum.\n\n",
          "Actual: {}\n",
          "Expected: asdf"
        ),
        actual_plugin_file_checksum,
      )
    );
  }

  #[test]
  fn should_error_if_wasm_plugin_has_wrong_checksum_in_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin_with_checksum("asdf");
      })
      .write_file("/test.txt", "")
      .build();
    let actual_plugin_file_checksum = test_helpers::get_test_wasm_plugin_checksum();
    let err = run_test_cli(vec!["fmt", "*.*"], &environment).err().unwrap();
    err.assert_exit_code(12);

    assert_eq!(
      err.to_string(),
      format!(
        concat!(
          "Error resolving plugin https://plugins.dprint.dev/test-plugin.wasm: Invalid checksum specified ",
          "in configuration file. Check the plugin's release notes for what the expected checksum is.\n\n",
          "The checksum did not match the expected checksum.\n\n",
          "Actual: {}\n",
          "Expected: asdf"
        ),
        actual_plugin_file_checksum,
      )
    );
  }

  #[test]
  fn should_not_error_if_wasm_plugin_has_correct_checksum_in_config() {
    let actual_plugin_file_checksum = test_helpers::get_test_wasm_plugin_checksum();
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin_with_checksum(&actual_plugin_file_checksum);
      })
      .write_file("/test.txt", "text")
      .build();
    run_test_cli(vec!["fmt", "*.*"], &environment).unwrap();

    assert_eq!(environment.read_file("/test.txt").unwrap(), "text_formatted");
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_error_if_process_plugin_has_wrong_checksum_in_file_for_zip() {
    let environment = TestEnvironmentBuilder::with_remote_process_plugin()
      .add_remote_process_plugin_at_url(
        "https://plugins.dprint.dev/test-process.json",
        &TestProcessPluginFileBuilder::default().zip_checksum("asdf").build(),
      )
      .with_default_config(|c| {
        c.add_remote_process_plugin();
      })
      .write_file("/test.txt_ps", "")
      .build();
    let actual_plugin_zip_file_checksum = &*PROCESS_PLUGIN_ZIP_CHECKSUM;
    let err = run_test_cli(vec!["fmt", "*.*"], &environment).err().unwrap();
    err.assert_exit_code(12);

    assert_eq!(
      err.to_string(),
      format!(
        concat!(
          "Error resolving plugin https://plugins.dprint.dev/test-process.json: Invalid checksum found ",
          "within process plugin's manifest file for 'https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip'. ",
          "This is likely a bug in the process plugin. Please report it.\n\n",
          "The checksum did not match the expected checksum.\n\n",
          "Actual: {}\n",
          "Expected: asdf"
        ),
        actual_plugin_zip_file_checksum,
      )
    );
  }

  #[test]
  fn should_format_many_files() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    for i in 0..100 {
      let file_path = format!("/file{}.txt", i);
      environment.write_file(&file_path, &format!("text{}", i)).unwrap();
    }
    for i in 0..100 {
      let file_path = format!("/file{}.txt_ps", i);
      environment.write_file(&file_path, &format!("text{}", i)).unwrap();
    }

    run_test_cli(vec!["fmt", "/*.*"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(200)]);

    for i in 0..100 {
      let file_path = format!("/file{}.txt", i);
      assert_eq!(environment.read_file(&file_path).unwrap(), format!("text{}_formatted", i));
    }
    for i in 0..100 {
      let file_path = format!("/file{}.txt_ps", i);
      assert_eq!(environment.read_file(&file_path).unwrap(), format!("text{}_formatted_process", i));
    }
  }

  #[test]
  fn should_error_once_on_config_diagnostic_many_files() {
    // configuration diagnostic should only be shown by one thread
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin().build();
    environment
      .write_file(
        "./dprint.json",
        r#"{
            "test-plugin": { "non-existent": 25 },
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();

    for i in 0..100 {
      let file_path = format!("/file{}.txt", i);
      environment.write_file(&file_path, &format!("text{}", i)).unwrap();
    }

    let error_message = run_test_cli(vec!["fmt", "**/*.txt"], &environment).err().unwrap();

    assert_eq!(error_message.to_string(), "Had 1 error formatting.");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-plugin]: Unknown property in configuration (non-existent)",
        "[test-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );
  }

  #[test]
  fn should_format_with_nested_config_calling_other_plugin() {
    let file_path1 = "/file.txt";
    let file_path2 = "/sub_dir/file.txt";
    let file_path3 = "/sub_dir/ignored/file.txt";
    let file_path4 = "/sub_dir/more/file.txt";
    let file_path5 = "/sub_dir/more/ignored.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/sub_dir/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_remote_process_plugin()
          .add_excludes("./ignored")
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted1" }"#)
          .add_config_section("testProcessPlugin", r#"{ "ending": "custom-formatted2" }"#);
      })
      .with_local_config("/sub_dir/more/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file(&file_path1, "plugin: plugin: format this text")
      .write_file(&file_path2, "plugin: plugin: format this other text")
      .write_file(&file_path3, "ignored")
      .write_file(&file_path4, "text")
      .write_file(&file_path5, "ignored")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(
      environment.read_file(&file_path1).unwrap(),
      "plugin: plugin: format this text_formatted_formatted_process_formatted"
    );
    assert_eq!(
      environment.read_file(&file_path2).unwrap(),
      "plugin: plugin: format this other text_custom-formatted1_custom-formatted2_custom-formatted1"
    );
    assert_eq!(environment.read_file(&file_path3).unwrap(), "ignored");
    assert_eq!(environment.read_file(&file_path4).unwrap(), "text_formatted");
  }

  #[test]
  fn should_inherit_ancestor_config_in_nested_config() {
    let file_path1 = "/file.txt";
    let file_path2 = "/sub_dir/file.txt";
    let file_path3 = "/sub_dir/nested/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "root" }"#);
      })
      // inherits the ancestor's plugin, but overrides its configuration
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true).add_config_section("test-plugin", r#"{ "ending": "sub" }"#);
      })
      // inherits without overriding anything, so it uses the ancestor's configuration
      .with_local_config("/sub_dir/nested/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text")
      .write_file(&file_path3, "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_root");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_sub");
    // the nested config inherits the merged ancestor config (sub_dir, then root)
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text_sub");
  }

  #[test]
  fn should_inherit_ancestor_config_in_dot_config_dir_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "root" }"#)
          .add_excludes("./sub/excluded/dir");
      })
      // inherits from the root config file rather than finding itself
      .with_local_config("/sub/.config/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file("/file.txt", "text")
      .write_file("/sub/file.txt", "text")
      .write_file("/sub/excluded/dir/file.txt", "text")
      .write_file("/sub/.config/excluded/dir/file.txt", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_root");
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text_root");
    // the inherited excludes still point at the same directories
    assert_eq!(environment.read_file("/sub/excluded/dir/file.txt").unwrap(), "text");
    assert_eq!(environment.read_file("/sub/.config/excluded/dir/file.txt").unwrap(), "text_root");
  }

  #[test]
  fn should_inherit_ancestor_excludes_in_nested_config() {
    let file_path1 = "/file.txt";
    let file_path2 = "/sub_dir/file.txt";
    let file_path3 = "/sub_dir/skip/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_excludes("**/skip");
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text")
      .write_file(&file_path3, "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_formatted");
    // the ancestor's "**/skip" exclude is inherited and still matches in the nested scope
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text");
  }

  #[test]
  fn should_not_inherit_ancestor_plugins_without_inherit_true() {
    // inheriting is opt-in, so a nested config without `"inherit": true`
    // and without any plugins of its own should error
    let file_path1 = "/file.txt";
    let file_path2 = "/sub_dir/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.add_config_section("test-plugin", r#"{ "ending": "sub" }"#);
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text")
      .build();
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "No formatting plugins found. Ensure at least one is specified in the 'plugins' array of the configuration file."
    );
    err.assert_exit_code(13);
  }

  #[test]
  fn should_inherit_process_plugin_config() {
    // the ancestor config is local, so its process plugin config is used
    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config
          .add_remote_process_plugin()
          .add_config_section("testProcessPlugin", r#"{ "ending": "root" }"#);
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true);
      })
      .initialize()
      .write_file("/file.txt_ps", "text")
      .write_file("/sub_dir/file.txt_ps", "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_root");
    assert_eq!(environment.read_file("/sub_dir/file.txt_ps").unwrap(), "text_root");
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_combine_nested_config_plugins_with_inherited_plugins() {
    // a nested config that inherits gets the ancestor's plugins in addition
    // to any plugins it specifies itself (issue #711, project-c)
    let file_path1 = "/file.txt";
    let file_path2 = "/sub_dir/file.txt";
    let file_path3 = "/sub_dir/file.txt_ps";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      // additionally pulls in the process plugin while inheriting the wasm plugin
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true).add_remote_process_plugin();
      })
      .initialize()
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text")
      .write_file(&file_path3, "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(3)]);
    // the process plugin is only used in the nested scope, so it's extracted lazily there
    assert_eq!(environment.take_stderr_messages(), vec!["Extracting zip for test-process-plugin"]);
    // only the wasm plugin in the root scope
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    // the nested scope inherits the wasm plugin
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text_formatted");
    // ...and additionally has the process plugin it specified (handles .txt_ps)
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text_formatted_process");
  }

  #[test]
  fn should_inherit_ancestor_config_in_main_config() {
    let file_path1 = "/file.txt";
    let file_path2 = "/sub_dir/file.txt";
    let file_path3 = "/sub_dir/nested/file.txt";
    let file_path4 = "/sub_dir/other/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "root" }"#);
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true).add_config_section("test-plugin", r#"{ "ending": "sub" }"#);
      })
      .with_local_config("/sub_dir/nested/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text")
      .write_file(&file_path3, "text")
      .write_file(&file_path4, "text")
      .build();

    // the config file in the cwd inherits the merged ancestor config (sub_dir, then root)
    environment.set_cwd("/sub_dir/nested");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path3).unwrap(), "text_sub");

    // same when it's found in an ancestor directory of the cwd
    environment.set_cwd("/sub_dir/other");
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path4).unwrap(), "text_sub");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text");
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text");
  }

  #[test]
  fn should_inherit_ancestor_excludes_in_main_config() {
    let file_path1 = "/sub_dir/file.txt";
    let file_path2 = "/sub_dir/skip/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_excludes("**/skip");
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file(&file_path1, "text")
      .write_file(&file_path2, "text")
      .set_cwd("/sub_dir")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "text_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "text");
  }

  #[test]
  fn should_warn_inheriting_without_ancestor_config() {
    let file_path = "/project/file.txt";
    let sub_file_path = "/project/sub/file.txt";
    let build_environment = || {
      TestEnvironmentBuilder::new()
        .add_remote_wasm_plugin()
        // the global config file is never inherited from
        .with_global_config(|config| {
          config.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "global" }"#);
        })
        .with_local_config("/project/dprint.json", |config| {
          config.set_inherit(true).add_remote_wasm_plugin();
        })
        // inherits from the config file that has nothing to inherit from
        .with_local_config("/project/sub/dprint.json", |config| {
          config.set_inherit(true);
        })
        .write_file(&file_path, "text")
        .write_file(&sub_file_path, "text")
        .write_file("/other/file.txt", "text")
        .set_cwd("/project")
        .build()
    };
    let expected_warning = concat!(
      "The 'inherit' property is ignored in /project/dprint.json because there is no ",
      "configuration file in an ancestor directory to inherit from."
    );
    let assert_warned_and_formatted = |environment: &TestEnvironment, file_count: usize| {
      assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(file_count)]);
      // warns twice because the config file is also resolved
      // for the config file that inherits from it
      let logs = environment.take_stderr_messages();
      assert_eq!(logs.len(), 3, "{:?}", logs);
      assert_eq!(logs.iter().filter(|log| log.ends_with(expected_warning)).count(), 2, "{:?}", logs);
      assert!(
        logs.iter().any(|log| log == "Compiling https://plugins.dprint.dev/test-plugin.wasm"),
        "{:?}",
        logs
      );
      assert_eq!(environment.read_file(&file_path).unwrap(), "text_formatted");
      assert_eq!(environment.read_file(&sub_file_path).unwrap(), "text_formatted");
    };

    let environment = build_environment();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_warned_and_formatted(&environment, 2);

    // specified config file
    let environment = build_environment();
    environment.set_cwd("/");
    run_test_cli(vec!["fmt", "--config", "project/dprint.json"], &environment).unwrap();
    assert_warned_and_formatted(&environment, 2);

    // descendant config file of a directory that's using the global config file
    let environment = build_environment();
    environment.set_cwd("/");
    run_test_cli(vec!["fmt", "."], &environment).unwrap();
    assert_warned_and_formatted(&environment, 3);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_global");

    // config file found for a path outside the cwd
    let environment = build_environment();
    environment.set_cwd("/other");
    run_test_cli(vec!["fmt", ".", "/project/file.txt", "/project/sub/file.txt"], &environment).unwrap();
    assert_warned_and_formatted(&environment, 3);
    assert_eq!(environment.read_file("/other/file.txt").unwrap(), "text_global");
  }

  #[test]
  fn should_inherit_ancestor_config_in_extended_config() {
    let file_path = "/project/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/shared/dprint.json", |c| {
        c.add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "shared", "line_width": 40 }"#);
      })
      .with_local_config("/shared/other.json", |c| {
        c.add_config_section("test-plugin", r#"{ "ending": "other" }"#);
      })
      // inherits from the config file in an ancestor directory of it, which
      // has a lower precedence than what it extends
      .with_local_config("/shared/sub/base.json", |c| {
        c.set_inherit(true).add_config_section("extends", r#""../other.json""#);
      })
      .with_local_config("/project/dprint.json", |c| {
        c.add_config_section("extends", r#""../shared/sub/base.json""#);
      })
      .write_file(&file_path, "text")
      .set_cwd("/project")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_other");

    run_test_cli(vec!["output-resolved-config"], &environment).unwrap();
    let output = environment.take_stdout_messages().join("\n");
    assert!(output.contains(r#""lineWidth": 40"#), "{}", output);
  }

  #[test]
  fn should_warn_for_inherit_in_extended_config_without_ancestor_config() {
    let file_path = "/project/file.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_local_config("/shared/base.json", |c| {
        c.set_inherit(true).add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .with_local_config("/project/dprint.json", |c| {
        c.add_remote_wasm_plugin().add_config_section("extends", r#""../shared/base.json""#);
      })
      .write_file(&file_path, "text")
      .set_cwd("/project")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    let logs = environment.take_stderr_messages();
    assert_eq!(logs.len(), 2, "{:?}", logs);
    assert!(
      logs[0].ends_with(concat!(
        "The 'inherit' property is ignored in /shared/base.json because there is no ",
        "configuration file in an ancestor directory to inherit from."
      )),
      "{}",
      logs[0]
    );
    assert_eq!(logs[1], "Compiling https://plugins.dprint.dev/test-plugin.wasm");
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_shared");
  }

  #[test]
  fn should_error_for_circular_inherit_in_extended_config() {
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section("extends", r#""sub/base.json""#);
      })
      .with_local_config("/sub/base.json", |c| {
        c.set_inherit(true);
      })
      .write_file("/file.txt", "text")
      .build();
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "Circular inherit detected: /dprint.json -> /dprint.json\n    at /sub/base.json"
    );
    err.assert_exit_code(11);
  }

  #[test]
  fn should_warn_for_inherit_in_remote_config() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.set_inherit(true)
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .write_file(&file_path, "text")
      .build();
    let expected_warning = "The 'inherit' property is ignored on remote configuration because it has no ancestor directories.";

    // specified config file
    run_test_cli(vec!["fmt", "--config", "https://dprint.dev/shared.json"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    let logs = environment.take_stderr_messages();
    assert_eq!(logs.len(), 1);
    assert!(logs[0].ends_with(expected_warning), "{}", logs[0]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_shared");

    // only warns on the first download
    run_test_cli(vec!["check", "--config", "https://dprint.dev/shared.json"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
  }

  #[test]
  fn should_warn_for_inherit_in_extended_remote_config() {
    let file_path = "/file.txt";
    let environment = TestEnvironmentBuilder::with_remote_wasm_plugin()
      .with_remote_config("https://dprint.dev/shared.json", |c| {
        c.set_inherit(true).add_config_section("test-plugin", r#"{ "ending": "shared" }"#);
      })
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section("extends", r#""https://dprint.dev/shared.json""#);
      })
      .write_file(&file_path, "text")
      .build();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    let logs = environment.take_stderr_messages();
    assert_eq!(logs.len(), 2);
    assert!(
      logs[0].ends_with("The 'inherit' property is ignored on remote configuration because it has no ancestor directories."),
      "{}",
      logs[0]
    );
    assert_eq!(logs[1], "Compiling https://plugins.dprint.dev/test-plugin.wasm");
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_shared");
  }

  #[test]
  fn should_error_for_inherit_in_global_config() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_global_config(|config| {
        config.set_inherit(true).add_remote_wasm_plugin();
      })
      .write_file("/file.txt", "text")
      .build();
    let err = run_test_cli(vec!["fmt", "."], &environment).err().unwrap();
    assert!(err.to_string().starts_with("The global configuration file cannot specify \"inherit\": true"));
    err.assert_exit_code(11);
  }

  #[test]
  fn should_inherit_ancestor_config_for_config_arg() {
    let file_path = "/sub_dir/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "root" }"#);
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file(&file_path, "text")
      .build();

    // inherits from the ancestor directories of the specified config file
    run_test_cli(vec!["fmt", "--config", "sub_dir/dprint.json"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_root");

    // same when config discovery is disabled
    environment.write_file(&file_path, "text").unwrap();
    run_test_cli(vec!["fmt", "--config", "sub_dir/dprint.json", "--config-discovery=false"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_root");
  }

  #[test]
  fn should_inherit_ancestor_config_in_config_for_path_outside_cwd() {
    let file_path = "/other/sub_dir/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/project/dprint.json", |config| {
        config.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "project" }"#);
      })
      .with_local_config("/other/dprint.json", |config| {
        config.add_remote_wasm_plugin().add_config_section("test-plugin", r#"{ "ending": "other" }"#);
      })
      .with_local_config("/other/sub_dir/dprint.json", |config| {
        config.set_inherit(true);
      })
      .write_file("/project/file.txt", "text")
      .write_file(&file_path, "text")
      .set_cwd("/project")
      .build();
    run_test_cli(vec!["fmt", file_path], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // inherits from the config file in its own ancestor directory and not the cwd's config file
    assert_eq!(environment.read_file(&file_path).unwrap(), "text_other");
  }

  #[test]
  fn should_not_error_nested_config_no_matching_files_in_scope_cli_args() {
    let file_path1 = "/sub_dir/file.txt";
    let file_path2 = "/sub_dir/sub_dir/file.txt";
    let file_path3 = "/sub_dir/more/ignored.txt_ps";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub_dir/more/dprint.json", |config| {
        config.add_remote_process_plugin();
      })
      .write_file(&file_path1, "here1")
      .write_file(&file_path2, "here2")
      .write_file(&file_path3, "here3")
      .build();
    // previously this was erroring in the sub directory
    run_test_cli(vec!["fmt", "**/*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "here1_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "here2_formatted");
    assert_eq!(environment.read_file(&file_path3).unwrap(), "here3");

    // now try with a pattern that doesn't match any file in any scope and it should error
    let err = run_test_cli(vec!["fmt", "**/*.no_matching"], &environment).unwrap_err();
    assert_no_files_found(&err, &environment);
  }

  #[test]
  fn should_format_specified_file_using_sub_dir_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted" }"#);
      })
      .write_file("/sub_dir/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "sub_dir/file.txt"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    // formatted with the sub directory config's settings
    assert_eq!(environment.read_file("/sub_dir/file.txt").unwrap(), "text_custom-formatted");
  }

  #[test]
  fn should_format_files_under_nested_config_when_dir_arg_specified() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/dir/sub/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted" }"#);
      })
      .write_file("/dir/file1.txt", "text1")
      .write_file("/dir/sub/file2.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "dir"], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/dir/file1.txt").unwrap(), "text1_formatted");
    // must not be silently skipped by the nested config's scope
    assert_eq!(environment.read_file("/dir/sub/file2.txt").unwrap(), "text2_custom-formatted");
  }

  #[test]
  fn should_format_files_under_nested_config_when_dot_arg_specified() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub/dprint.json", |config| {
        config
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted" }"#);
      })
      .write_file("/root.txt", "text1")
      .write_file("/sub/file.txt", "text2")
      .build();

    run_test_cli(vec!["fmt", "."], &environment).unwrap();

    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file("/root.txt").unwrap(), "text1_formatted");
    assert_eq!(environment.read_file("/sub/file.txt").unwrap(), "text2_custom-formatted");
  }

  #[test]
  fn should_error_no_files_sub_dir_config() {
    let file_path1 = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.add_remote_wasm_plugin().add_remote_process_plugin();
      })
      .write_file(&file_path1, "format this text")
      .build();
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "No files found to format with the specified plugins at /sub_dir. You may want to try using `dprint output-file-paths` to see which files it's finding or run with `--allow-no-files`."
    );
    err.assert_exit_code(14);
  }

  #[test]
  fn should_error_format_to_empty() {
    // this is to prevent a plugin accidentally formatting a file to an empty file
    let file_path1 = "/file.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_local_config("/dprint.json", |config| {
        config.add_remote_wasm_plugin();
      })
      .write_file(&file_path1, &format!("format_to_empty {}", "a".repeat(400)))
      .build();
    let err = run_test_cli(vec!["fmt"], &environment).err().unwrap();
    assert_eq!(err.to_string(), "Had 1 error formatting.");
    err.assert_exit_code(1);
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        concat!(
          "Error formatting /file.txt. Message: The original file text was greater than 300 characters, ",
          "but the formatted text was empty. Most likely this is a bug in the plugin and the dprint CLI has ",
          "prevented the plugin from formatting the file to an empty file. Please report this scenario."
        )
        .to_string()
      ]
    );
  }

  #[test]
  fn wasm_log_stderr() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/file2.txt";
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      // these will both go to stderr actually
      .write_file(&file_path1, "stdout: hi stdout")
      .write_file(&file_path2, "stderr: hi stderr")
      .build();
    run_test_cli(vec!["fmt", "*.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "stdout: hi stdout_formatted");
    assert_eq!(environment.read_file(&file_path2).unwrap(), "stderr: hi stderr_formatted");
    assert_eq!(
      {
        let mut messages = environment.take_stderr_messages();
        messages.sort();
        messages
      },
      // everything goes to stderr
      vec![" hi stderr", " hi stderr_formatted", " hi stdout", " hi stdout_formatted"]
    );
  }

  #[test]
  fn should_disable_config_discovery() {
    let file_path1 = "/file1.txt";
    {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
        .write_file(&file_path1, "hello")
        .build();
      environment.set_env_var("DPRINT_CONFIG_DISCOVERY", Some("false"));
      {
        let err = run_test_cli(vec!["fmt"], &environment).unwrap_err();
        err.assert_exit_code(11);
        assert_eq!(
          err.to_string(),
          concat!("Config discovery was disabled and no plugins (--plugins <url/path>) and/or config (--config <path>) was specified.",)
        );
      }
      // override env
      {
        run_test_cli(vec!["fmt", "--config-discovery=default"], &environment).unwrap();
        assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      }
    }
    // specified config
    {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
        .write_file(&file_path1, "hello")
        .build();
      run_test_cli(vec!["fmt", "--config-discovery=false", "--config", "dprint.json"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    }
    // specified plugins
    {
      let environment = TestEnvironmentBuilder::new()
        .add_remote_wasm_plugin()
        .with_default_config(|config_file| {
          config_file
            .add_remote_wasm_plugin()
            .add_config_section("test-plugin", r#"{ "ending": "custom-formatted1" }"#);
        })
        .initialize()
        .write_file(&file_path1, "hello")
        .build();
      run_test_cli(
        vec!["fmt", "--config-discovery=false", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"],
        &environment,
      )
      .unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      // should ignore the test-plugin config
      assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
    }
  }

  #[test]
  fn should_disable_discovering_descendants() {
    let file_path1 = "/file1.txt";
    let file_path2 = "/sub/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_default_config(|config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .with_local_config("sub/dprint.json", |config_file| {
        config_file
          .add_remote_wasm_plugin()
          .add_config_section("test-plugin", r#"{ "ending": "custom-formatted1" }"#);
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .write_file(&file_path2, "hello2")
      .build();
    environment.set_env_var("DPRINT_CONFIG_DISCOVERY", Some("ignore-descendants"));
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_plural_formatted_text(2)]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
    // should ignore the config in this sub folder
    assert_eq!(environment.read_file(&file_path2).unwrap(), "hello2_formatted");

    // now try via cli flag
    environment.set_env_var("DPRINT_CONFIG_DISCOVERY", None);
    run_test_cli(vec!["fmt", "--config-discovery=ignore-descendants"], &environment).unwrap();

    environment.write_file(&file_path2, "hello2").unwrap();
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path2).unwrap(), "hello2_custom-formatted1");
  }

  #[test]
  fn should_format_with_global_config_discovery() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    run_test_cli(vec!["fmt", "--config-discovery=global"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
  }

  #[test]
  fn should_error_when_global_config_not_found() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    let err = run_test_cli(vec!["fmt", "--config-discovery=global"], &environment).unwrap_err();
    err.assert_exit_code(11);
    assert_eq!(
      err.to_string(),
      "Could not find global dprint.json file. Create one with `dprint init --global`"
    );
  }

  #[test]
  fn should_prompt_when_fmt_no_args_with_global_config_and_user_accepts() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin().add_includes("**/*.txt");
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    environment.set_confirm_results(vec![Ok(Some(true))]);
    run_test_cli(vec!["fmt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
    let stderr_messages = environment.take_stderr_messages();
    let prompt_message = stderr_messages.iter().find(|msg| msg.contains("You're not in a dprint project"));
    assert!(prompt_message.is_some(), "Expected prompt message not found in stderr");
    let prompt = prompt_message.unwrap();
    assert!(prompt.contains("Format '/' anyway?"));
    assert!(prompt.contains(" Y"));
  }

  #[test]
  fn should_prompt_when_fmt_no_args_with_global_config_and_user_rejects() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin().add_includes("**/*.txt");
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    environment.set_confirm_results(vec![Ok(Some(false))]);
    let err = run_test_cli(vec!["fmt"], &environment).unwrap_err();
    err.assert_exit_code(11);
    assert_eq!(err.to_string(), "Confirmation cancelled.");
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello");
    let stderr_messages = environment.take_stderr_messages();
    let prompt_message = stderr_messages.iter().find(|msg| msg.contains("You're not in a dprint project"));
    assert!(prompt_message.is_some(), "Expected prompt message not found in stderr");
    let prompt = prompt_message.unwrap();
    assert!(prompt.contains("Format '/' anyway?"));
    assert!(prompt.contains(" N"));
  }

  #[test]
  fn should_not_prompt_when_fmt_with_dot_directory_arg_and_global_config() {
    let file_path1 = "/dir/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    run_test_cli(vec!["fmt", "."], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
  }

  #[test]
  fn should_not_prompt_when_fmt_with_directory_arg_and_global_config() {
    let file_path1 = "/dir/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    run_test_cli(vec!["fmt", "**"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
  }

  #[test]
  fn should_error_when_fmt_no_args_with_global_config_in_non_interactive_terminal() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    environment.set_terminal_interactive(false);
    let err = run_test_cli(vec!["fmt"], &environment).unwrap_err();
    err.assert_exit_code(11);
    assert_eq!(
      err.to_string(),
      "Did not format directory without configuration file. Run `dprint fmt .` or `dprint fmt --config-discovery=global` to bypass this error."
    );
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello");
  }

  #[test]
  fn should_not_prompt_when_fmt_no_args_with_global_config_and_config_discovery_flag() {
    let file_path1 = "/file1.txt";
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_local_config("/config/dprint/dprint.json", |config_file| {
        config_file.add_remote_wasm_plugin();
      })
      .initialize()
      .write_file(&file_path1, "hello")
      .build();
    run_test_cli(vec!["fmt", "--config-discovery=global"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file(&file_path1).unwrap(), "hello_formatted");
  }

  // ---- npm: plugin specifiers ----

  #[test]
  fn should_format_with_versioned_npm_wasm_plugin() {
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-plugin@1.0.0");
      })
      .write_file("/file.txt", "text")
      .build();

    // mock the npm registry: packument + tarball
    let packument = serde_json::json!({
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/test-plugin/-/test-plugin-1.0.0.tgz" } }
      }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-plugin", packument.to_string().into_bytes());
    environment.add_remote_file_bytes(
      "https://registry.npmjs.org/test-plugin/-/test-plugin-1.0.0.tgz",
      create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]),
    );

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");

    // tarball should be extracted under the registry-scoped cache dir
    let extract_dir = environment.get_cache_dir().join("npm").join("registry.npmjs.org").join("test-plugin@1.0.0");
    assert!(environment.path_exists(&extract_dir.join("plugin.wasm")));

    let _ = environment.take_stderr_messages(); // drain wasm-compile progress
  }

  #[test]
  fn should_format_with_unversioned_npm_wasm_plugin_from_node_modules() {
    use crate::test_helpers::WASM_PLUGIN_BYTES;

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-plugin");
      })
      .write_file("/node_modules/test-plugin/plugin.wasm", WASM_PLUGIN_BYTES)
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");

    let _ = environment.take_stderr_messages(); // drain wasm-compile progress
  }

  #[test]
  fn should_resolve_unversioned_npm_plugin_from_config_dir_node_modules() {
    // dprint.json lives below the workspace root and the dependency is
    // installed beside it. The npm resolver must start at the config
    // directory itself, not at the config directory's parent.
    use crate::test_helpers::WASM_PLUGIN_BYTES;

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/repo/packages/web/dprint.json", |c| {
        c.add_plugin("npm:test-plugin");
      })
      .write_file("/repo/packages/web/node_modules/test-plugin/plugin.wasm", WASM_PLUGIN_BYTES)
      .write_file("/repo/packages/web/file.txt", "text")
      .set_cwd("/repo/packages/web")
      .build();

    run_test_cli(vec!["fmt", "/repo/packages/web/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/repo/packages/web/file.txt").unwrap(), "text_formatted");

    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn should_walk_past_child_node_modules_lacking_plugin_to_reach_workspace_root() {
    // monorepo layout: dprint.json lives in a child workspace whose own
    // node_modules doesn't have the plugin (only a different package). The
    // resolver must walk past it and pick up the plugin from the workspace
    // root's node_modules, matching how npm itself resolves dependencies.
    use crate::test_helpers::WASM_PLUGIN_BYTES;

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/repo/packages/web/dprint.json", |c| {
        c.add_plugin("npm:test-plugin");
      })
      // child node_modules exists but lacks the plugin — must not stop the walk here
      .write_file("/repo/packages/web/node_modules/other-package/index.js", "// noise")
      .write_file("/repo/node_modules/test-plugin/plugin.wasm", WASM_PLUGIN_BYTES)
      .write_file("/repo/packages/web/file.txt", "text")
      .set_cwd("/repo/packages/web")
      .build();

    run_test_cli(vec!["fmt", "/repo/packages/web/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/repo/packages/web/file.txt").unwrap(), "text_formatted");

    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn should_format_with_versioned_npm_process_plugin() {
    run_versioned_npm_process_plugin_test(|checksum| checksum);
  }

  #[test]
  fn should_format_with_versioned_npm_process_plugin_with_uppercase_checksums() {
    run_versioned_npm_process_plugin_test(|checksum| checksum.to_ascii_uppercase());
  }

  fn run_versioned_npm_process_plugin_test(map_checksum: impl Fn(String) -> String) {
    // a self-contained npm-published process plugin: the npm tarball ships
    // both `plugin.json` and `bin.zip`; the manifest references the zip with
    // a relative path that resolves against the extracted package dir.
    use crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let zip_bytes: &[u8] = &PROCESS_PLUGIN_ZIP_BYTES;
    let zip_checksum = map_checksum(get_sha256_checksum(zip_bytes));
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64":    {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "linux-aarch64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-x86_64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-aarch64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-x86_64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-aarch64": {{ "reference": "./bin.zip", "checksum": "{0}" }}
}}"#,
      zip_checksum
    );
    let tarball = create_test_npm_tarball(&[("package/plugin.json", plugin_json.as_bytes()), ("package/bin.zip", zip_bytes)]);
    let tarball_checksum = map_checksum(get_sha256_checksum(&tarball));

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin(&format!("npm:test-process@1.0.0/plugin.json@{}", tarball_checksum));
      })
      .write_file("/file.txt_ps", "text")
      .build();

    let packument = serde_json::json!({
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz" } }
      }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process", packument.to_string().into_bytes());
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz", tarball);

    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_formatted_process");

    let _ = environment.take_stderr_messages(); // drain process-plugin extract progress
  }

  #[test]
  fn should_format_with_versioned_npm_process_plugin_with_npm_per_platform_reference() {
    // a versioned (registry) top-level process plugin whose plugin.json
    // points each per-platform entry at another versioned npm package via
    // `npm:`. Exercises the per-platform tarball fetch flow from the
    // registry top-level path (not just the node_modules path).
    use crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::test_helpers::process_plugin_binary_filename;
    use crate::utils::get_sha256_checksum;

    let binary_bytes: &[u8] = &PROCESS_PLUGIN_BINARY_BYTES;
    let binary_filename = process_plugin_binary_filename();
    let per_platform_tarball = create_test_npm_tarball(&[(&format!("package/{}", binary_filename), binary_bytes)]);
    let per_platform_checksum = get_sha256_checksum(&per_platform_tarball);

    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64":    {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "linux-aarch64":   {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "darwin-x86_64":   {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "darwin-aarch64":  {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "windows-x86_64":  {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "windows-aarch64": {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }}
}}"#,
      per_platform_checksum, binary_filename,
    );
    let top_tarball = create_test_npm_tarball(&[("package/plugin.json", plugin_json.as_bytes())]);
    let top_checksum = get_sha256_checksum(&top_tarball);

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin(&format!("npm:test-process@1.0.0/plugin.json@{}", top_checksum));
      })
      .write_file("/file.txt_ps", "text")
      .build();

    let top_packument = serde_json::json!({
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz" } }
      }
    });
    let per_platform_packument = serde_json::json!({
      "versions": {
        "0.1.0": { "dist": { "tarball": "https://registry.npmjs.org/test-process-bin/-/test-process-bin-0.1.0.tgz" } }
      }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process", top_packument.to_string().into_bytes());
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz", top_tarball.clone());
    let add_per_platform_package = || {
      environment.add_remote_file_bytes("https://registry.npmjs.org/test-process-bin", per_platform_packument.to_string().into_bytes());
      environment.add_remote_file_bytes(
        "https://registry.npmjs.org/test-process-bin/-/test-process-bin-0.1.0.tgz",
        per_platform_tarball.clone(),
      );
    };
    add_per_platform_package();
    let format_file = || {
      environment.write_file("/file.txt_ps", "text").unwrap();
      run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
      assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
      assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_formatted_process");
      let _ = environment.take_stderr_messages();
    };

    format_file();

    // the executable is run in place from the npm cache
    let per_platform_dir = environment.get_cache_dir().join("npm/registry.npmjs.org/test-process-bin@0.1.0");
    assert!(environment.path_exists(per_platform_dir.join(binary_filename)));

    // nothing is downloaded the next time
    for url in [
      "https://registry.npmjs.org/test-process",
      "https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz",
      "https://registry.npmjs.org/test-process-bin",
      "https://registry.npmjs.org/test-process-bin/-/test-process-bin-0.1.0.tgz",
    ] {
      environment.add_remote_file_error(url, "must not be fetched again");
    }
    format_file();

    // sets the plugin up again when the per-platform package is no longer in the npm cache
    environment.remove_dir_all(&per_platform_dir).unwrap();
    add_per_platform_package();
    format_file();
    assert!(environment.path_exists(per_platform_dir.join(binary_filename)));

    // never runs the executable when the package in the npm cache isn't the
    // one that was verified (ex. something else caused it to be replaced)
    let per_platform_tarball_url = "https://registry.npmjs.org/test-process-bin/-/test-process-bin-0.1.0.tgz";
    let request_count = environment.remote_file_request_count(per_platform_tarball_url);
    environment
      .write_file(per_platform_dir.join(".dprint-npm-meta.json"), r#"{ "tarballChecksum": "other" }"#)
      .unwrap();
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process", top_packument.to_string().into_bytes());
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz", top_tarball.clone());
    // it's downloaded and verified again instead
    format_file();
    assert_eq!(environment.remote_file_request_count(per_platform_tarball_url), request_count + 1);
  }

  #[test]
  fn should_reject_versioned_npm_process_plugin_with_https_reference() {
    // mirror of the test above, except the manifest references the platform
    // binary over the network — must be rejected before any http fetch.
    use crate::test_helpers::TestProcessPluginFile;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let plugin_file = TestProcessPluginFile::default(); // uses an https:// reference
    let tarball = create_test_npm_tarball(&[("package/plugin.json", plugin_file.text().as_bytes())]);
    let tarball_checksum = get_sha256_checksum(&tarball);

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin(&format!("npm:test-process@1.0.0/plugin.json@{}", tarball_checksum));
      })
      .write_file("/file.txt_ps", "text")
      .build();

    let packument = serde_json::json!({
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz" } }
      }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process", packument.to_string().into_bytes());
    environment.add_remote_file_bytes("https://registry.npmjs.org/test-process/-/test-process-1.0.0.tgz", tarball);

    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().expect("expected an error");
    err.assert_exit_code(12);
    let msg = format!("{err:#}");
    assert!(msg.contains("Network references aren't allowed"), "got: {msg}");
    // file should not have been formatted
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text");

    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn should_format_with_npm_process_plugin_using_relative_zip_reference() {
    // a self-contained npm-installed process plugin: a single package ships
    // both `plugin.json` and `bin.zip`, with the manifest referencing the zip
    // by relative path. Must resolve against the package directory in
    // node_modules (no separate per-arch npm package needed).
    use crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    use crate::utils::get_sha256_checksum;

    let zip_bytes: &[u8] = &PROCESS_PLUGIN_ZIP_BYTES;
    let zip_checksum = get_sha256_checksum(zip_bytes);

    // every-platform reference is `./bin.zip` (resolved against
    // /node_modules/test-process/ where plugin.json lives)
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64":    {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "linux-aarch64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-x86_64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-aarch64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-x86_64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-aarch64": {{ "reference": "./bin.zip", "checksum": "{0}" }}
}}"#,
      zip_checksum
    );

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-process/plugin.json");
      })
      .write_file("/node_modules/test-process/plugin.json", plugin_json.as_bytes())
      .write_file("/node_modules/test-process/bin.zip", zip_bytes)
      .write_file("/file.txt_ps", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_formatted_process");

    let _ = environment.take_stderr_messages(); // drain process-plugin extract progress
  }

  /// A manifest whose only entry is a Wasm plugin for any platform.
  fn wasm_fallback_plugin_json(reference: &str, checksum: &str) -> String {
    serde_json::json!({
      "schemaVersion": 2,
      "name": "test-plugin",
      "version": "0.2.0",
      "any": { "reference": reference, "checksum": checksum },
    })
    .to_string()
  }

  fn add_npm_package(environment: &TestEnvironment, name: &str, version: &str, tarball: Vec<u8>) {
    let packument = serde_json::json!({
      "versions": {
        version: { "dist": { "tarball": format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz") } }
      }
    });
    environment.add_remote_file_bytes(&format!("https://registry.npmjs.org/{name}"), packument.to_string().into_bytes());
    environment.add_remote_file_bytes(&format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"), tarball);
  }

  #[test]
  fn should_format_with_versioned_npm_process_plugin_with_npm_wasm_reference() {
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let wasm_tarball = create_test_npm_tarball(&[("package/plugin.wasm", test_helpers::WASM_PLUGIN_BYTES)]);
    let plugin_json = wasm_fallback_plugin_json("npm:test-plugin-wasm@0.2.0/plugin.wasm", &get_sha256_checksum(&wasm_tarball));
    let top_tarball = create_test_npm_tarball(&[("package/plugin.json", plugin_json.as_bytes())]);
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin(&format!("npm:test-plugin@1.0.0/plugin.json@{}", get_sha256_checksum(&top_tarball)));
      })
      .write_file("/file.txt", "text")
      .build();
    add_npm_package(&environment, "test-plugin", "1.0.0", top_tarball);
    add_npm_package(&environment, "test-plugin-wasm", "0.2.0", wasm_tarball);

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
    let wasm_dir = environment.get_cache_dir().join("npm/registry.npmjs.org/test-plugin-wasm@0.2.0");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![format!(
        "Compiling {}",
        environment.canonicalize(wasm_dir.join("plugin.wasm")).unwrap().display()
      )]
    );

    // it's cached as a Wasm plugin
    environment.write_file("/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_format_with_versioned_npm_process_plugin_with_relative_wasm_reference() {
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let plugin_json = wasm_fallback_plugin_json("./plugin.wasm", &test_helpers::get_test_wasm_plugin_checksum());
    let tarball = create_test_npm_tarball(&[
      ("package/plugin.json", plugin_json.as_bytes()),
      ("package/plugin.wasm", test_helpers::WASM_PLUGIN_BYTES),
    ]);
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin(&format!("npm:test-plugin@1.0.0/plugin.json@{}", get_sha256_checksum(&tarball)));
      })
      .write_file("/file.txt", "text")
      .build();
    add_npm_package(&environment, "test-plugin", "1.0.0", tarball);

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn should_format_with_unversioned_npm_process_plugin_with_npm_wasm_reference() {
    // the checksum isn't verified for what's in node_modules
    let plugin_json = wasm_fallback_plugin_json("npm:test-plugin-wasm@0.2.0/plugin.wasm", "unverified");
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-plugin/plugin.json");
      })
      .write_file("/node_modules/test-plugin/plugin.json", plugin_json.as_bytes())
      .write_file("/node_modules/test-plugin-wasm/plugin.wasm", test_helpers::WASM_PLUGIN_BYTES)
      .write_file("/file.txt", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt").unwrap(), "text_formatted");
    let _ = environment.take_stderr_messages();

    // a change to the Wasm file sets it up again
    environment
      .write_file_bytes("/node_modules/test-plugin-wasm/plugin.wasm", test_helpers::WASM_PLUGIN_0_1_0_BYTES)
      .unwrap();
    environment.write_file("/file.txt", "text").unwrap();
    run_test_cli(vec!["fmt", "/file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.take_stderr_messages().len(), 1, "compiles again");
  }

  #[test]
  fn should_format_with_unversioned_npm_process_plugin_from_node_modules() {
    // unversioned top-level process plugin: plugin.json lives in node_modules,
    // and each per-platform entry references a versioned `npm:` package, which is
    // resolved from node_modules too without using the registry or verifying the
    // checksum.
    use crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES;
    use crate::test_helpers::process_plugin_binary_filename;

    let binary_bytes: &[u8] = &PROCESS_PLUGIN_BINARY_BYTES;
    let binary_filename = process_plugin_binary_filename();

    // craft a plugin.json whose every-platform reference is `npm:` and points
    // at the same dep package (so this test is platform-independent)
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64":    {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "linux-aarch64":   {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "darwin-x86_64":   {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "darwin-aarch64":  {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "windows-x86_64":  {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }},
  "windows-aarch64": {{ "reference": "npm:test-process-bin@0.1.0/{1}", "checksum": "{0}" }}
}}"#,
      "not-verified", binary_filename,
    );

    let binary_path = format!("/node_modules/test-process-bin/{}", binary_filename);
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-process/plugin.json");
      })
      .write_file("/node_modules/test-process/plugin.json", plugin_json.as_bytes())
      .write_file(&binary_path, binary_bytes)
      .write_file("/file.txt_ps", "text")
      .build();

    run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![get_singular_formatted_text()]);
    assert_eq!(environment.read_file("/file.txt_ps").unwrap(), "text_formatted_process");

    assert_eq!(environment.remote_file_request_count("https://registry.npmjs.org/test-process-bin"), 0);

    // it's only set up once
    let installed = || {
      run_test_cli(vec!["install"], &environment).unwrap();
      let text = environment.take_stdout_messages().remove(0);
      environment.clear_logs();
      text.contains("Already installed")
    };
    assert!(installed());
    // set up again when the package manager changes the executable
    environment.write_file_bytes(&binary_path, &[binary_bytes, b"\0"].concat()).unwrap();
    assert!(!installed());
    assert!(installed());
    // or when it resolves elsewhere
    environment.mk_dir_all("/node_modules/test-process/node_modules/test-process-bin").unwrap();
    let nested_path = format!("/node_modules/test-process/node_modules/test-process-bin/{}", binary_filename);
    environment.write_file_bytes(&nested_path, binary_bytes).unwrap();
    assert!(!installed());
    assert!(installed());
    // never removes what's in node_modules, even when it can't be used
    environment.remove_file(&nested_path).unwrap();
    let err = run_test_cli(vec!["fmt", "/file.txt_ps"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert!(environment.path_exists(&binary_path));
    assert!(environment.path_exists("/node_modules/test-process/plugin.json"));
    environment.clear_logs();
  }

  fn get_node_modules_incremental_file_path(environment: &TestEnvironment, node_modules_parent_dir: &str, relative_path: &str) -> String {
    format!(
      "{}/node_modules/.cache/dprint/incremental-{}-v2{}",
      node_modules_parent_dir.trim_end_matches('/'),
      crate::utils::get_bytes_hash(relative_path.as_bytes()),
      if should_use_file_stats(IncrementalMode::Auto, environment) {
        "-stats"
      } else {
        ""
      }
    )
  }

  fn get_dir_file_paths(environment: &TestEnvironment, dir_path: &str) -> Vec<String> {
    let file_paths = collect_dir_entries(environment, dir_path.as_ref())
      .unwrap()
      .into_iter()
      .map(|entry| match entry {
        DirEntry::File { path, .. } => path.to_string_lossy().replace('\\', "/"),
        entry => panic!("Expected a file: {:?}", entry),
      })
      .collect();
    sorted(file_paths)
  }

  fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
  }
}

use anyhow::Result;
use anyhow::bail;
use dprint_core::async_runtime::FutureExt;
use dprint_core::async_runtime::future;
use dprint_core::communication::AtomicFlag;
use dprint_core::configuration::ConfigKeyMap;
use dprint_core::plugins::CancellationToken as FormatCancellationToken;
use dprint_core::plugins::FormatRange;
use dprint_core::plugins::NullCancellationToken;
use dprint_core::plugins::process::HostFormatCallback;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;
use thiserror::Error;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::arg_parser::LineRange;
use crate::environment::Environment;
use crate::incremental::IncrementalFile;
use crate::plugins::FormatThreadFormatter;
use crate::plugins::ThreadHostFormat;
use crate::resolution::GetPluginResult;
use crate::resolution::InitializedPluginWithConfig;
use crate::resolution::InitializedPluginWithConfigFormatRequest;
use crate::resolution::InitializedPluginWithConfigFormatThreadRequest;
use crate::resolution::PluginWithConfig;
use crate::resolution::PluginsScope;
use crate::resolution::PluginsScopeAndPaths;
use crate::utils::AtomicCounter;
use crate::utils::ErrorCountLogger;
use crate::utils::LARGE_FILE_SIZE;
use crate::utils::Semaphore;

struct TaskWork {
  semaphore: Rc<Semaphore>,
  plugins: Vec<Rc<PluginWithConfig>>,
  file_paths: Vec<PathBuf>,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub struct EnsureStableFormat(pub bool);

impl EnsureStableFormat {
  /// Stable formatting in editors (the editor service and lsp) is opt-in via the
  /// `DPRINT_EDITOR_STABLE_FORMAT` environment variable being set to `1` or `true`
  /// because it may double the time it takes to format a large file.
  pub fn for_editor(environment: &impl Environment) -> Self {
    let enabled = environment.env_var("DPRINT_EDITOR_STABLE_FORMAT").is_some_and(|value| {
      let value = value.to_string_lossy();
      let value = value.trim();
      value == "1" || value.eq_ignore_ascii_case("true")
    });
    EnsureStableFormat(enabled)
  }
}

/// The lines to limit the formatting of a file to. A file that's
/// not in here is formatted in its entirety.
pub type LineRangesByPath = HashMap<PathBuf, Vec<LineRange>>;

/// What's shared by all the files a task formats.
struct FormatContext<TEnvironment: Environment> {
  environment: TEnvironment,
  scope: Rc<PluginsScope<TEnvironment>>,
  plugins: Vec<(Rc<PluginWithConfig>, InitializedPluginWithConfig)>,
  on_host_format: HostFormatCallback,
  /// Does the same as `on_host_format` on the thread of the plugin.
  thread_host_format: Arc<dyn ThreadHostFormat>,
  /// For when the plugins skip formatting the file until it's stable (see
  /// `PluginsScope::create_host_format_callback`).
  on_stable_host_format: HostFormatCallback,
  token: Arc<dyn FormatCancellationToken>,
}

impl<TEnvironment: Environment> FormatContext<TEnvironment> {
  /// Gets whether every plugin that formats the files says formatting its
  /// output again never changes it (see `ReceivedPluginInfo::skip_stable_format`).
  fn plugins_skip_stable_format(&self) -> bool {
    self.plugins.iter().all(|(plugin, _)| plugin.info().skip_stable_format)
  }
}

enum FileFormatKind {
  EntireFile(EnsureStableFormat),
  LineRanges(Vec<LineRange>),
}

struct FormatFilePaths {
  /// The path of the file on disk.
  real: Arc<PathBuf>,
  /// The path to give to the plugins when it's different than the real path,
  /// which is for a file that's formatted because of its shebang line.
  plugin: Option<PathBuf>,
}

impl FormatFilePaths {
  /// The path to give to the plugins.
  fn plugin(&self) -> &Path {
    self.plugin.as_deref().unwrap_or(&self.real)
  }
}

#[derive(Debug, Error)]
pub enum RunForFilePathError {
  #[error("")]
  Stop,
  #[error(transparent)]
  TokioJoin(#[from] tokio::task::JoinError),
  #[error(transparent)]
  Any(#[from] anyhow::Error),
  #[error(transparent)]
  Io(#[from] std::io::Error),
}

#[derive(Debug, Error)]
#[error("Had {} error{} formatting.", error_count, if *error_count == 1 { "" } else { "s" })]
pub struct RunParallelizedFailedError {
  pub error_count: usize,
}

#[derive(Debug, Error)]
pub enum RunParallelizedError {
  #[error(transparent)]
  Any(#[from] anyhow::Error),
  #[error(transparent)]
  Failed(#[from] RunParallelizedFailedError),
  #[error(transparent)]
  Io(#[from] std::io::Error),
}

/// Formats the files, calling `f` with each file's path, original text and
/// formatted text.
///
/// `f` is called on this thread when formatting didn't change the text, so it
/// shouldn't block in that case (ex. by writing to a file).
pub async fn run_parallelized<F, TEnvironment: Environment>(
  scope_and_paths: PluginsScopeAndPaths<TEnvironment>,
  environment: &TEnvironment,
  incremental_file: Option<Arc<IncrementalFile<TEnvironment>>>,
  ensure_stable_format: EnsureStableFormat,
  line_ranges: Rc<LineRangesByPath>,
  f: F,
) -> Result<(), RunParallelizedError>
where
  F: Fn(&Path, &[u8], &[u8], Instant, TEnvironment) -> Result<(), RunForFilePathError> + 'static + Clone + Send + Sync,
{
  if let Some(config) = &scope_and_paths.scope.config {
    log_debug!(environment, "Running for config: {}", config.source.display());
  }

  let max_threads = environment.max_threads();
  let number_process_plugins = scope_and_paths.scope.process_plugin_count();
  let reduction_count = number_process_plugins + 1; // + 1 for each process plugin's possible runtime thread and this runtime's thread
  let number_threads = if max_threads > reduction_count { max_threads - reduction_count } else { 1 };
  log_debug!(environment, "Max threads: {}\nThread count: {}", max_threads, number_threads,);

  let error_logger = ErrorCountLogger::from_environment(environment);

  let scope = Rc::new(scope_and_paths.scope);
  let mut file_paths_by_plugins = scope_and_paths.file_paths_by_plugins.into_vec();
  if let Some(incremental_file) = &incremental_file {
    for (_, file_paths) in &mut file_paths_by_plugins {
      remove_known_formatted(file_paths, incremental_file, environment).await;
    }
    file_paths_by_plugins.retain(|(_, file_paths)| !file_paths.is_empty());
    if file_paths_by_plugins.is_empty() {
      return Ok(());
    }
  }
  // favour giving semaphore permits to ones with more items at the start
  file_paths_by_plugins.sort_by_key(|(_, file_paths)| 0i32 - file_paths.len() as i32);
  let collection_count = file_paths_by_plugins.len();
  let mut semaphores = Vec::with_capacity(collection_count);
  let mut task_works = Vec::with_capacity(collection_count);
  for (i, (plugin_names, file_paths)) in file_paths_by_plugins.into_iter().enumerate() {
    let plugins = plugin_names.names().map(|plugin_name| scope.get_plugin(plugin_name)).collect();
    let additional_thread = i < number_threads % collection_count;
    let permits = number_threads / collection_count + if additional_thread { 1 } else { 0 };
    let semaphore = Rc::new(Semaphore::new(permits));
    semaphores.push(semaphore.clone());
    task_works.push(TaskWork {
      semaphore,
      plugins,
      file_paths,
    });
  }

  let semaphores = Rc::new(semaphores);
  let cpu_task_token = CancellationToken::new();

  dprint_core::async_runtime::spawn({
    let semaphores = semaphores.clone();
    let environment = environment.clone();
    let cpu_task_token = cpu_task_token.clone();
    async move { run_cpu_throttling_task(&environment, number_threads, &semaphores, cpu_task_token).await }
  });

  let handles = task_works.into_iter().enumerate().map(|(index, task_work)| {
    dprint_core::async_runtime::spawn({
      let error_logger = error_logger.clone();
      let environment = environment.clone();
      let incremental_file = incremental_file.clone();
      let f = f.clone();
      let semaphores = semaphores.clone();
      let scope = scope.clone();
      let line_ranges = line_ranges.clone();
      async move {
        let _semaphore_permits = SemaphorePermitReleaser { index, semaphores };
        // resolve the plugins
        let mut plugins = Vec::with_capacity(task_work.plugins.len());
        for plugin in task_work.plugins {
          let result = match plugin.get_or_create_checking_config_diagnostics(&environment).await {
            Ok(result) => result,
            Err(err) => {
              error_logger.log_error(&format!("Error creating plugin {}. Message: {}", plugin.name(), err));
              return;
            }
          };
          plugins.push(match result {
            GetPluginResult::HadDiagnostics(diagnostics) => {
              error_logger.add_error_count(diagnostics.len());
              return;
            }
            GetPluginResult::Success(initialized_plugin) => (plugin, initialized_plugin),
          })
        }

        let context = Rc::new(FormatContext {
          on_host_format: scope.create_host_format_callback(EnsureStableFormat(false)),
          thread_host_format: scope.create_thread_host_format(),
          on_stable_host_format: scope.create_host_format_callback(EnsureStableFormat(true)),
          token: Arc::new(NullCancellationToken),
          environment,
          plugins,
          scope,
        });
        let (batch_files, file_paths) = take_batch_files(&context, &line_ranges, task_work.file_paths);
        let mut format_handles = Vec::with_capacity(file_paths.len() + 1);
        if !batch_files.is_empty() {
          format_handles.push(dprint_core::async_runtime::spawn(run_batches(
            context.clone(),
            task_work.semaphore.clone(),
            error_logger.clone(),
            BatchOptions {
              incremental_file: incremental_file.clone(),
              ensure_stable_format,
              files: batch_files,
            },
            f.clone(),
          )));
        }
        for file_path in file_paths.into_iter() {
          let permit = match task_work.semaphore.acquire().await {
            Ok(permit) => permit,
            Err(_) => break, // semaphore was closed, so stop working
          };
          let semaphore = task_work.semaphore.clone();
          let context = context.clone();
          let incremental_file = incremental_file.clone();
          let f = f.clone();
          let error_logger = error_logger.clone();
          let line_ranges = line_ranges.clone();
          format_handles.push(dprint_core::async_runtime::spawn(async move {
            let file_path = Arc::new(file_path);
            let format_kind = match line_ranges.get(file_path.as_ref()) {
              Some(line_ranges) => FileFormatKind::LineRanges(line_ranges.clone()),
              None => FileFormatKind::EntireFile(ensure_stable_format),
            };
            let format_future = run_for_file_path(&context, incremental_file, file_path.clone(), format_kind, f);
            tokio::pin!(format_future);
            let result = tokio::select! {
              biased;
              result = &mut format_future => result,
              _ = tokio::time::sleep(SLOW_FORMAT_DURATION) => {
                log_slow_format_warning(&context.environment, &file_path);
                format_future.await
              }
            };
            if let Err(err) = result {
              handle_file_error(&error_logger, &semaphore, &file_path, err);
            }
            // drop the semaphore permit when we're all done
            drop(permit);
          }));
        }
        future::join_all(format_handles).await;
      }
    })
  });
  future::join_all(handles).await;

  cpu_task_token.cancel();

  let error_count = error_logger.get_error_count();
  return if error_count == 0 {
    Ok(())
  } else {
    Err(RunParallelizedError::Failed(RunParallelizedFailedError { error_count }))
  };

  #[inline]
  async fn run_for_file_path<F, TEnvironment: Environment>(
    context: &FormatContext<TEnvironment>,
    incremental_file: Option<Arc<IncrementalFile<TEnvironment>>>,
    file_path: Arc<PathBuf>,
    format_kind: FileFormatKind,
    f: F,
  ) -> Result<(), RunForFilePathError>
  where
    F: Fn(&Path, &[u8], &[u8], Instant, TEnvironment) -> Result<(), RunForFilePathError> + 'static + Clone + Send + Sync,
  {
    // it's a big perf improvement to do this work on a blocking thread
    let result = dprint_core::async_runtime::spawn_blocking({
      let environment = context.environment.clone();
      let file_path = file_path.clone();
      move || {
        let file_text = environment.read_file_bytes(file_path.as_ref())?;

        if let Some(incremental_file) = &incremental_file
          && incremental_file.is_file_known_formatted(&file_path, &file_text)
        {
          log_debug!(environment, "No change: {}", file_path.display());
          return Ok::<_, std::io::Error>(None);
        }
        Ok(Some((file_text, environment)))
      }
    })
    .await??;

    let Some((file_text, environment)) = result else {
      return Ok(());
    };

    // shared with the plugins so the original text can be kept without copying it
    let file_text = Arc::new(file_text);
    // this is decided once from the file's original text because that's what
    // the plugins formatting the file were decided from
    let file_paths = FormatFilePaths {
      plugin: match context.scope.plugin_name_maps.get_plugin_file_path(&file_path, &file_text) {
        Cow::Borrowed(_) => None,
        Cow::Owned(plugin_file_path) => Some(plugin_file_path),
      },
      real: file_path,
    };
    let (start_instant, formatted_text) = match format_kind {
      // the ranges wouldn't apply to the formatted text, so only format them once
      FileFormatKind::LineRanges(line_ranges) => run_line_ranges_for_file_path(context, &file_paths, &file_text, &line_ranges).await?,
      FileFormatKind::EntireFile(ensure_stable_format) => {
        let skip_stable_format = ensure_stable_format.0 && context.plugins_skip_stable_format();
        // the plugins' output isn't made stable, so make what they format with other plugins stable instead
        let on_host_format = if skip_stable_format {
          &context.on_stable_host_format
        } else {
          &context.on_host_format
        };
        let (start_instant, formatted_text) = run_single_pass_for_file_path(context, &file_paths, &file_text, None, on_host_format).await?;
        let formatted_text = if ensure_stable_format.0 && formatted_text != file_text && !skip_stable_format {
          get_stabilized_format_text(context, &file_paths, formatted_text).await?
        } else {
          formatted_text
        };
        (start_instant, formatted_text)
      }
    };

    if formatted_text == file_text {
      // this is the case for most files and there's little to do for them, so
      // it's faster to do it here than to send it to another thread and back
      f(&file_paths.real, &file_text, &formatted_text, start_instant, environment)?;
    } else {
      dprint_core::async_runtime::spawn_blocking(move || f(&file_paths.real, &file_text, &formatted_text, start_instant, environment)).await??;
    }

    Ok(())
  }

  async fn get_stabilized_format_text<TEnvironment: Environment>(
    context: &FormatContext<TEnvironment>,
    file_paths: &FormatFilePaths,
    formatted_text: Arc<Vec<u8>>,
  ) -> Result<Arc<Vec<u8>>> {
    stabilize_format_text(&context.environment, &file_paths.real, formatted_text, |text| async move {
      run_single_pass_for_file_path(context, file_paths, &text, None, &context.on_host_format)
        .await
        .map(|(_, text)| text)
    })
    .await
  }

  /// Formats only the provided lines of the file.
  async fn run_line_ranges_for_file_path<TEnvironment: Environment>(
    context: &FormatContext<TEnvironment>,
    file_paths: &FormatFilePaths,
    file_text: &Arc<Vec<u8>>,
    line_ranges: &[LineRange],
  ) -> Result<(Instant, Arc<Vec<u8>>)> {
    let start_instant = Instant::now();
    let mut file_text = file_text.clone();
    // go from the last range to the first so that formatting a range
    // doesn't shift the lines of the ranges that are still to be formatted
    for line_range in merge_line_ranges(line_ranges).into_iter().rev() {
      let Some(range) = get_line_range_byte_range(&file_text, line_range) else {
        continue; // past the end of the text
      };
      let (_, formatted_text) = run_single_pass_for_file_path(context, file_paths, &file_text, Some(range), &context.on_host_format).await?;
      file_text = formatted_text;
    }
    Ok((start_instant, file_text))
  }

  async fn run_single_pass_for_file_path<TEnvironment: Environment>(
    context: &FormatContext<TEnvironment>,
    file_paths: &FormatFilePaths,
    original_text: &Arc<Vec<u8>>,
    range: FormatRange,
    on_host_format: &HostFormatCallback,
  ) -> Result<(Instant, Arc<Vec<u8>>)> {
    let start_instant = Instant::now();
    let mut file_text = original_text.clone();
    let file_path = file_paths.real.as_path();
    let plugins_len = context.plugins.len();
    for (i, (plugin, initialized_plugin)) in context.plugins.iter().enumerate() {
      let start_instant = Instant::now();
      let format_text_result = initialized_plugin
        .format_text(InitializedPluginWithConfigFormatRequest {
          file_path: file_paths.plugin().to_path_buf(),
          file_bytes: file_text.clone(),
          range: range.clone(),
          override_config: plugin.get_config_file_overrides_for_path(file_path),
          on_host_format: on_host_format.clone(),
          token: context.token.clone(),
        })
        .await;
      log_debug!(
        context.environment,
        "Formatted file: {} in {}ms{}",
        file_path.display(),
        start_instant.elapsed().as_millis(),
        if plugins_len > 1 {
          format!(" (Plugin {}/{})", i + 1, plugins_len)
        } else {
          String::new()
        },
      );
      if let Some(text) = format_text_result? {
        file_text = Arc::new(text)
      }
    }

    ensure_not_formatted_to_empty(original_text, &file_text)?;
    Ok((start_instant, file_text))
  }
}

/// The most threads to stat files on. Using more than this isn't faster, and is
/// slower on macOS.
const MAX_STAT_THREADS: usize = 4;

/// The amount of files that's worth using another thread for.
const MIN_FILES_PER_STAT_THREAD: usize = 256;

/// Removes the files that are known to be formatted without reading them.
async fn remove_known_formatted<TEnvironment: Environment>(
  file_paths: &mut Vec<PathBuf>,
  incremental_file: &Arc<IncrementalFile<TEnvironment>>,
  environment: &TEnvironment,
) {
  if !incremental_file.has_file_stats() {
    return;
  }
  let thread_count = (file_paths.len() / MIN_FILES_PER_STAT_THREAD).clamp(1, MAX_STAT_THREADS.min(environment.max_threads().max(1)));
  let chunk_size = file_paths.len().div_ceil(thread_count).max(1);
  let all_file_paths = std::mem::take(file_paths);
  let mut remaining = all_file_paths.into_iter();
  let mut handles = Vec::with_capacity(thread_count);
  loop {
    let chunk = remaining.by_ref().take(chunk_size).collect::<Vec<_>>();
    if chunk.is_empty() {
      break;
    }
    let incremental_file = incremental_file.clone();
    handles.push(dprint_core::async_runtime::spawn_blocking(move || {
      let known_formatted = incremental_file.are_files_known_formatted(&chunk);
      (chunk, known_formatted)
    }));
  }
  for handle in handles {
    let (chunk, known_formatted) = handle.await.unwrap();
    for (file_path, is_known_formatted) in chunk.into_iter().zip(known_formatted) {
      if is_known_formatted {
        log_debug!(environment, "No change: {}", file_path.display());
      } else {
        file_paths.push(file_path);
      }
    }
  }
}

/// Sorts the line ranges and combines the ones that overlap or are adjacent.
pub fn merge_line_ranges(line_ranges: &[LineRange]) -> Vec<LineRange> {
  let mut sorted_ranges = line_ranges.to_vec();
  sorted_ranges.sort_by_key(|r| (r.first, r.last));
  let mut result: Vec<LineRange> = Vec::with_capacity(sorted_ranges.len());
  for range in sorted_ranges {
    match result.last_mut() {
      Some(previous) if range.first <= previous.last.saturating_add(1) => {
        previous.last = previous.last.max(range.last);
      }
      _ => result.push(range),
    }
  }
  result
}

/// Gets the byte range from the start of the first line to the end of the
/// last line (excluding its newline), clamping to the end of the text.
/// Returns `None` when the first line is past the end of the text.
pub fn get_line_range_byte_range(text: &[u8], line_range: LineRange) -> Option<std::ops::Range<usize>> {
  let mut line_starts = std::iter::once(0).chain(text.iter().enumerate().filter(|(_, byte)| **byte == b'\n').map(|(i, _)| i + 1));
  let start = line_starts.nth(line_range.first - 1).filter(|start| *start < text.len())?;
  let end = match line_starts.nth(line_range.last - line_range.first) {
    Some(next_line_start) => {
      let end = next_line_start - 1;
      if end > start && text[end - 1] == b'\r' { end - 1 } else { end }
    }
    None => text.len(),
  };
  Some(start..end)
}

/// Formats the already formatted text again until the output doesn't change.
///
/// This should only take one more pass unless a plugin has a bug where it
/// formats the text differently each time.
///
/// The text is shared so that a pass can keep it without copying it.
pub async fn stabilize_format_text<TFuture: Future<Output = Result<Arc<Vec<u8>>>>>(
  environment: &impl Environment,
  file_path: &Path,
  mut formatted_text: Arc<Vec<u8>>,
  mut format_pass: impl FnMut(Arc<Vec<u8>>) -> TFuture,
) -> Result<Arc<Vec<u8>>> {
  log_debug!(environment, "Ensuring stable format: {}", file_path.display());
  let mut count = 0;
  loop {
    match format_pass(formatted_text.clone()).await {
      Ok(next_pass_text) => {
        if next_pass_text == formatted_text {
          return Ok(formatted_text);
        } else {
          formatted_text = next_pass_text;
          log_debug!(environment, "Ensuring stable format failed on try {}: {}", count + 1, file_path.display());
        }
      }
      Err(err) => {
        bail!(
          concat!(
            "Formatting succeeded initially, but failed when ensuring a stable format. ",
            "This is most likely a bug in the plugin where the text it produces is not syntatically correct. ",
            "Please report this as a bug to the plugin that formatted this file.\n\n{:#}"
          ),
          err,
        )
      }
    }
    count += 1;
    if count == 5 {
      bail!(
        concat!(
          "Formatting not stable. Bailed after {} tries. This indicates a bug in the ",
          "plugin where it formats the file differently each time."
        ),
        count
      );
    }
  }
}

/// How long formatting a file can take before a warning says it's slow.
const SLOW_FORMAT_DURATION: Duration = Duration::from_secs(10);

/// How long a batch formats files for before it gives back its permit, which
/// keeps the permits meaningful (ex. when they're reduced to throttle the cpu).
const MAX_BATCH_DURATION: Duration = Duration::from_millis(100);

/// How many batches to run at the same time when most of their time is spent
/// reading files.
///
/// On macOS, threads opening files contend with each other to the point where
/// more of them than this is slower.
const MAX_READ_BOUND_BATCHES: Option<usize> = if cfg!(target_os = "macos") { Some(4) } else { None };

/// The amount of files to read before deciding what most of the time is spent on.
const MIN_READ_BOUND_FILES: usize = 64;

/// The amount of files there need to be to look for the large ones.
const MIN_FILES_TO_STAT: usize = 64;

/// A file to format in a batch (see `run_batches`).
#[derive(Clone)]
struct BatchFile {
  path: Arc<PathBuf>,
  override_config: ConfigKeyMap,
}

struct BatchOptions<TEnvironment: Environment> {
  incremental_file: Option<Arc<IncrementalFile<TEnvironment>>>,
  ensure_stable_format: EnsureStableFormat,
  files: Vec<BatchFile>,
}

/// Takes the files that can be formatted in batches out of the file paths,
/// which are the ones formatted in their entirety by a single plugin that
/// formats on a thread of its own (ex. a Wasm plugin).
fn take_batch_files<TEnvironment: Environment>(
  context: &FormatContext<TEnvironment>,
  line_ranges: &LineRangesByPath,
  file_paths: Vec<PathBuf>,
) -> (Vec<BatchFile>, Vec<PathBuf>) {
  let [(plugin, initialized_plugin)] = context.plugins.as_slice() else {
    return (Vec::new(), file_paths);
  };
  if !initialized_plugin.has_format_thread() {
    return (Vec::new(), file_paths);
  }
  let mut batch_files = Vec::with_capacity(file_paths.len());
  let mut other_file_paths = Vec::new();
  for file_path in file_paths {
    // the ranges of a file are formatted one at a time, and the path given to
    // the plugin for a file that might be formatted because of its shebang
    // line depends on the file's text
    if line_ranges.contains_key(&file_path) || context.scope.plugin_name_maps.may_match_shebang(&file_path) {
      other_file_paths.push(file_path);
    } else {
      batch_files.push(BatchFile {
        override_config: plugin.get_config_file_overrides_for_path(&file_path),
        path: Arc::new(file_path),
      });
    }
  }
  (batch_files, other_file_paths)
}

/// Formats the files in batches that read, format and handle them on the
/// threads the plugin formats on, which saves going between those threads and
/// this one for each file. This thread is otherwise what limits how fast files
/// are formatted with fast plugins.
async fn run_batches<F, TEnvironment: Environment>(
  context: Rc<FormatContext<TEnvironment>>,
  semaphore: Rc<Semaphore>,
  error_logger: ErrorCountLogger<TEnvironment>,
  options: BatchOptions<TEnvironment>,
  f: F,
) where
  F: Fn(&Path, &[u8], &[u8], Instant, TEnvironment) -> Result<(), RunForFilePathError> + 'static + Clone + Send + Sync,
{
  let queue = Arc::new(BatchQueue {
    files: Mutex::new(options.files.into()),
    stop: AtomicFlag::default(),
    error_count: AtomicCounter::default(),
    max_read_bound_batches: MAX_READ_BOUND_BATCHES,
    running_count: AtomicUsize::new(0),
    file_count: AtomicUsize::new(0),
    read_nanos: AtomicU64::new(0),
    total_nanos: AtomicU64::new(0),
  });
  // globbing already did this on Windows
  if cfg!(not(windows)) && queue.len() >= MIN_FILES_TO_STAT {
    dprint_core::async_runtime::spawn_blocking({
      let queue = queue.clone();
      let environment = context.environment.clone();
      move || queue.move_large_files_first(|path| Some(environment.fs_metadata(path).ok()?.len()))
    });
  }
  let skip_stable_format = options.ensure_stable_format.0 && context.plugins_skip_stable_format();
  let mut handles = Vec::new();
  let running_count = Rc::new(Cell::new(0));
  let batch_finished = Rc::new(Notify::new());
  loop {
    let Ok(permit) = semaphore.acquire().await else {
      break; // semaphore was closed, so stop working
    };
    let remaining_count = queue.len();
    if remaining_count == 0 {
      break;
    }
    if running_count.get() >= remaining_count || queue.has_enough_batches(running_count.get()) {
      // there's a batch for each file that's left (ex. when there are only a
      // few files), so wait for one to finish instead of creating another
      // instance of the plugin
      drop(permit);
      batch_finished.notified().await;
      continue;
    }
    running_count.set(running_count.get() + 1);
    let job = Arc::new(BatchJob {
      environment: context.environment.clone(),
      incremental_file: options.incremental_file.clone(),
      ensure_stable_format: options.ensure_stable_format,
      skip_stable_format,
      f: f.clone(),
      queue: queue.clone(),
      current: Default::default(),
    });
    let context = context.clone();
    let semaphore = semaphore.clone();
    let error_logger = error_logger.clone();
    let running_count = running_count.clone();
    let batch_finished = batch_finished.clone();
    handles.push(dprint_core::async_runtime::spawn(async move {
      run_batch(&context, &semaphore, &error_logger, job).await;
      drop(permit);
      running_count.set(running_count.get() - 1);
      batch_finished.notify_one();
    }));
  }
  future::join_all(handles).await;
  error_logger.add_error_count(queue.error_count.get());
}

async fn run_batch<F, TEnvironment: Environment>(
  context: &FormatContext<TEnvironment>,
  semaphore: &Semaphore,
  error_logger: &ErrorCountLogger<TEnvironment>,
  job: Arc<BatchJob<TEnvironment, F>>,
) where
  F: Fn(&Path, &[u8], &[u8], Instant, TEnvironment) -> Result<(), RunForFilePathError> + 'static + Clone + Send + Sync,
{
  let (_, initialized_plugin) = &context.plugins[0];
  // the plugin's output isn't made stable, so make what it formats with other plugins stable instead
  let (on_host_format, thread_host_format) = if job.skip_stable_format {
    (context.on_stable_host_format.clone(), None)
  } else {
    (context.on_host_format.clone(), Some(context.thread_host_format.clone()))
  };
  let future = initialized_plugin.run_on_format_thread(InitializedPluginWithConfigFormatThreadRequest {
    on_host_format,
    thread_host_format,
    token: context.token.clone(),
    job: {
      let job = job.clone();
      Arc::new(move |format| job.run(format))
    },
  });
  tokio::pin!(future);
  let mut warned_file_path = None;
  let result = loop {
    tokio::select! {
      biased;
      result = &mut future => break result,
      _ = tokio::time::sleep(Duration::from_secs(1)) => {
        if let Some(file_path) = job.slow_file_path()
          && warned_file_path.as_ref() != Some(&file_path)
        {
          log_slow_format_warning(&context.environment, &file_path);
          warned_file_path = Some(file_path);
        }
      }
    }
  };
  if let Err(err) = result {
    // the batch stops at the file it failed on
    let current = job.current.lock().take();
    match current {
      Some(current) => handle_file_error(error_logger, semaphore, &current.file.path, anyhow_to_run_for_file_path_error(err)),
      // ex. the instance couldn't be created
      None => match crate::plugins::maybe_critical_format_error(&err) {
        Some(err) => {
          error_logger.log_error(&format!(
            "Critical error formatting. Cannot continue. Message: {}",
            dprint_core::plugins::error_to_string(err)
          ));
          semaphore.close(); // stop formatting
        }
        None => error_logger.log_error(&format!("Error formatting. Message: {:#}", err)),
      },
    }
  }
  if job.queue.stop.is_raised() {
    semaphore.close(); // stop formatting
  }
}

/// The files left to format in batches.
struct BatchQueue {
  /// See `MAX_READ_BOUND_BATCHES`.
  max_read_bound_batches: Option<usize>,
  /// The number of batches taking files.
  running_count: AtomicUsize,
  file_count: AtomicUsize,
  /// The time all the batches spent reading files.
  read_nanos: AtomicU64,
  /// The time all the batches spent on files, including reading them.
  total_nanos: AtomicU64,
  files: Mutex<VecDeque<BatchFile>>,
  /// Raised when a file says to stop formatting (see `RunForFilePathError::Stop`).
  stop: AtomicFlag,
  /// The errors the batches logged.
  error_count: AtomicCounter,
}

impl BatchQueue {
  fn len(&self) -> usize {
    self.files.lock().len()
  }

  /// Moves the large files to the front, because otherwise formatting could
  /// end with every thread waiting on a single one that's formatting a large
  /// file. This is done while the files are being formatted.
  fn move_large_files_first(&self, get_file_size: impl Fn(&Path) -> Option<u64>) {
    // start with the files that would be formatted last
    let paths = self.files.lock().iter().rev().map(|file| file.path.clone()).collect::<Vec<_>>();
    for (i, path) in paths.into_iter().enumerate() {
      if i % 16 == 0 && (self.stop.is_raised() || self.len() == 0) {
        return;
      }
      if get_file_size(&path).is_some_and(|size| size >= LARGE_FILE_SIZE) {
        let mut files = self.files.lock();
        // it's rare for a file to be large, so this doesn't need to be fast
        if let Some(index) = files.iter().rposition(|file| Arc::ptr_eq(&file.path, &path))
          && let Some(file) = files.remove(index)
        {
          files.push_front(file);
        }
      }
    }
  }

  /// Gets whether more batches would only slow down the others.
  fn has_enough_batches(&self, batch_count: usize) -> bool {
    self.max_read_bound_batches.is_some_and(|max| batch_count >= max)
      && self.file_count.load(Ordering::Relaxed) >= MIN_READ_BOUND_FILES
      && self.read_nanos.load(Ordering::Relaxed) * 2 > self.total_nanos.load(Ordering::Relaxed)
  }

  /// Gets whether a batch should stop so that fewer of them are running, which
  /// is no longer counted as running when this is `true`.
  fn try_leave(&self) -> bool {
    let mut count = self.running_count.load(Ordering::Relaxed);
    while count > 0 && self.has_enough_batches(count - 1) {
      match self.running_count.compare_exchange(count, count - 1, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => return true,
        Err(current) => count = current,
      }
    }
    false
  }

  fn pop(&self) -> Option<BatchFile> {
    self.files.lock().pop_front()
  }
}

/// A batch of files, which is run on the thread the plugin formats on.
struct BatchJob<TEnvironment: Environment, F> {
  environment: TEnvironment,
  incremental_file: Option<Arc<IncrementalFile<TEnvironment>>>,
  ensure_stable_format: EnsureStableFormat,
  skip_stable_format: bool,
  f: F,
  queue: Arc<BatchQueue>,
  /// The file being formatted, which stays set when formatting it failed in
  /// a way that has the plugin restarted and the job run again.
  current: Mutex<Option<CurrentBatchFile>>,
}

struct CurrentBatchFile {
  file: BatchFile,
  start_instant: Instant,
}

impl<TEnvironment: Environment, F> BatchJob<TEnvironment, F>
where
  F: Fn(&Path, &[u8], &[u8], Instant, TEnvironment) -> Result<(), RunForFilePathError> + 'static + Clone + Send + Sync,
{
  fn run(&self, format: &mut FormatThreadFormatter) -> Result<()> {
    // this is the job being run again on a new instance of the plugin after
    // it failed on a file, so only format that file again in order for a
    // later file that fails to get the same chance
    let retry_file = self.current.lock().as_ref().map(|current| current.file.clone());
    if let Some(file) = retry_file {
      self.run_file(format, file)?;
      return Ok(());
    }

    self.queue.running_count.fetch_add(1, Ordering::Relaxed);
    let mut left = false;
    let end_instant = Instant::now() + MAX_BATCH_DURATION;
    while !self.queue.stop.is_raised() && Instant::now() < end_instant {
      if self.queue.try_leave() {
        left = true;
        break;
      }
      let Some(file) = self.queue.pop() else {
        break;
      };
      let start_instant = Instant::now();
      let result = self.run_file(format, file);
      if self.queue.max_read_bound_batches.is_some() {
        self.queue.file_count.fetch_add(1, Ordering::Relaxed);
        self.queue.total_nanos.fetch_add(start_instant.elapsed().as_nanos() as u64, Ordering::Relaxed);
      }
      if result.is_err() {
        self.queue.running_count.fetch_sub(1, Ordering::Relaxed);
        return result;
      }
    }
    if !left {
      self.queue.running_count.fetch_sub(1, Ordering::Relaxed);
    }
    Ok(())
  }

  /// Gets the path of the file being formatted when it's taking long.
  fn slow_file_path(&self) -> Option<Arc<PathBuf>> {
    let current = self.current.lock();
    let current = current.as_ref()?;
    (current.start_instant.elapsed() >= SLOW_FORMAT_DURATION).then(|| current.file.path.clone())
  }

  /// Formats the file, only returning an error when the plugin has to be
  /// restarted because of it.
  fn run_file(&self, format: &mut FormatThreadFormatter, file: BatchFile) -> Result<()> {
    *self.current.lock() = Some(CurrentBatchFile {
      file: file.clone(),
      start_instant: Instant::now(),
    });
    if let Err(err) = self.format_file(format, &file) {
      match anyhow_to_run_for_file_path_error(err) {
        RunForFilePathError::Stop => {
          self.queue.stop.raise();
        }
        RunForFilePathError::Any(err) if crate::plugins::maybe_critical_format_error(&err).is_some() => {
          return Err(err); // keep it as the current file for the retry
        }
        err => {
          log_error!(self.environment, "Error formatting {}. Message: {:#}", file.path.display(), err);
          self.queue.error_count.inc();
        }
      }
    }
    *self.current.lock() = None;
    Ok(())
  }

  fn format_file(&self, format: &mut FormatThreadFormatter, file: &BatchFile) -> Result<()> {
    let file_path = file.path.as_path();
    let start_instant = Instant::now();
    let file_text = self.environment.read_file_bytes(file_path)?;
    if self.queue.max_read_bound_batches.is_some() {
      self.queue.read_nanos.fetch_add(start_instant.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    if let Some(incremental_file) = &self.incremental_file
      && incremental_file.is_file_known_formatted(file_path, &file_text)
    {
      log_debug!(self.environment, "No change: {}", file_path.display());
      return Ok(());
    }

    let start_instant = Instant::now();
    let mut format_pass = |text: Arc<Vec<u8>>| -> Result<Arc<Vec<u8>>> {
      let start_instant = Instant::now();
      let result = format(file_path, &text, &file.override_config);
      log_debug!(
        self.environment,
        "Formatted file: {} in {}ms",
        file_path.display(),
        start_instant.elapsed().as_millis()
      );
      match result? {
        Some(formatted_text) => {
          ensure_not_formatted_to_empty(&text, &formatted_text)?;
          Ok(Arc::new(formatted_text))
        }
        None => Ok(text),
      }
    };
    let file_text = Arc::new(file_text);
    let formatted_text = format_pass(file_text.clone())?;
    let formatted_text = if self.ensure_stable_format.0 && formatted_text != file_text && !self.skip_stable_format {
      // the passes are done synchronously, so this is already done once polled
      stabilize_format_text(&self.environment, file_path, formatted_text, |text| std::future::ready(format_pass(text)))
        .now_or_never()
        .expect("stabilizing the format synchronously didn't finish")?
    } else {
      formatted_text
    };
    (self.f)(file_path, &file_text, &formatted_text, start_instant, self.environment.clone()).map_err(run_for_file_path_error_to_anyhow)
  }
}

fn handle_file_error<TEnvironment: Environment>(
  error_logger: &ErrorCountLogger<TEnvironment>,
  semaphore: &Semaphore,
  file_path: &Path,
  err: RunForFilePathError,
) {
  match err {
    RunForFilePathError::Stop => {
      semaphore.close(); // stop formatting
    }
    RunForFilePathError::Any(err) => {
      if let Some(err) = crate::plugins::maybe_critical_format_error(&err) {
        error_logger.log_error(&format!(
          "Critical error formatting {}. Cannot continue. Message: {}",
          file_path.display(),
          dprint_core::plugins::error_to_string(err)
        ));
        semaphore.close(); // stop formatting
      } else {
        error_logger.log_error(&format!("Error formatting {}. Message: {:#}", file_path.display(), err));
      }
    }
    RunForFilePathError::TokioJoin(_) | RunForFilePathError::Io(_) => {
      error_logger.log_error(&format!("Error formatting {}. Message: {:#}", file_path.display(), err));
    }
  }
}

fn log_slow_format_warning(environment: &impl Environment, file_path: &Path) {
  log_warn!(environment, "WARNING: Formatting is slow for {}", file_path.display());
}

fn target_cpu_decrease_bound(number_threads: usize) -> u8 {
  if number_threads < 3 {
    100 // never decrease
  } else if number_threads >= 50 {
    97
  } else {
    std::cmp::max((100f64 - 100f64 / (number_threads as f64)) as u8, 50)
  }
}

fn target_cpu_increase_bound(number_threads: usize) -> u8 {
  if number_threads < 3 {
    0 // never increase
  } else if number_threads >= 50 {
    95
  } else {
    let target_cpu = target_cpu_decrease_bound(number_threads);
    let ratio = number_threads as f64 / 60f64;
    let target_cpu = target_cpu - std::cmp::min((5f64 * (1f64 - ratio)) as u8, target_cpu);
    target_cpu - std::cmp::min(target_cpu, (100f64 / number_threads as f64) as u8)
  }
}

async fn run_cpu_throttling_task(environment: &impl Environment, number_threads: usize, semaphores: &[Rc<Semaphore>], cpu_task_token: CancellationToken) {
  if environment.is_ci() {
    // don't bother doing this on the CI as we should be the only thing running
    return;
  }

  // It's ok to go full out for a few seconds on the person's machine
  // when they initially start formatting, but as they take a few seconds
  // to switch to do something else, we should then start throttling the CPU
  tokio::select! {
    _ = cpu_task_token.cancelled() => {
      return; // exit
    }
    _ = tokio::time::sleep(Duration::from_secs(5)) => {
    }
  }

  let mut throttled_times = 0;
  let decrease_bound = target_cpu_decrease_bound(number_threads);
  let increase_bound = target_cpu_increase_bound(number_threads);
  let mut last_cpu_usage = 0;

  // now check the CPU usage every few seconds and throttle
  // the amount of work being done so that we don't completely
  // takeover someone's computer
  loop {
    let cpu_usage = environment.cpu_usage().await;
    log_debug!(environment, "CPU usage: {}%", cpu_usage);
    if cpu_usage > decrease_bound {
      if throttle_cpu(semaphores) {
        log_debug!(environment, "High CPU. Reducing parallelism.");
        throttled_times += 1;
      }
    } else if throttled_times > 0 && last_cpu_usage < increase_bound && cpu_usage < increase_bound {
      // Whatever was running in the background might
      // not be using as much CPU at this point, so increase
      // the permits
      add_permits(semaphores, 1);
      throttled_times -= 1;
      log_debug!(environment, "Low CPU. Increasing parallelism.");
    }
    last_cpu_usage = cpu_usage;

    // wait a couple seconds before re-checking cpu usage
    tokio::select! {
      _ = cpu_task_token.cancelled() => {
        return; // exit
      }
      _ = tokio::time::sleep(Duration::from_secs(2)) => {
      }
    }
  }
}

fn throttle_cpu(semaphores: &[Rc<Semaphore>]) -> bool {
  let mut best_match: Option<&Rc<Semaphore>> = None;
  let mut total_max_permits = 0;
  for semaphore in semaphores.iter() {
    if semaphore.closed() || semaphore.max_permits() == 0 {
      continue;
    }
    if semaphore.acquired_permits() > semaphore.max_permits() {
      // The previous adjustment hasn't yet been applied. Wait for that
      // to complete so we don't over scale down.
      best_match = None;
      break;
    }
    total_max_permits += semaphore.max_permits();

    match &best_match {
      Some(current_best_match) => {
        if current_best_match.max_permits() < semaphore.max_permits() {
          best_match = Some(semaphore);
        }
      }
      None => {
        best_match = Some(semaphore);
      }
    }
  }

  // always ensure there will be at least 1 permit running
  if total_max_permits <= 1 {
    return false;
  }

  match best_match {
    Some(best_match) => {
      best_match.remove_permits(1);
      true
    }
    None => false,
  }
}

/// Ensures all semaphores are released on drop
/// so that other threads can do more work.
struct SemaphorePermitReleaser {
  index: usize,
  semaphores: Rc<Vec<Rc<Semaphore>>>,
}

impl Drop for SemaphorePermitReleaser {
  fn drop(&mut self) {
    // release the permits to other semaphores so other tasks start doing more work
    self.semaphores[self.index].close();
    let amount = self.semaphores[self.index].max_permits();
    add_permits(&self.semaphores, amount)
  }
}

fn add_permits(semaphores: &[Rc<Semaphore>], amount: usize) {
  let mut remaining_semaphores = semaphores.iter().filter(|s| !s.closed()).collect::<Vec<_>>();
  // favour giving permits to tasks with less permits... this should more ideally
  // give permits to batches that look like they will take the longest to complete
  remaining_semaphores.sort_by_key(|s| s.max_permits());
  let remaining_len = remaining_semaphores.len();
  for (i, semaphore) in remaining_semaphores.iter_mut().enumerate() {
    let additional_permit = i < amount % remaining_len;
    let new_permits = amount / remaining_len + if additional_permit { 1 } else { 0 };
    if new_permits > 0 {
      semaphore.add_permits(new_permits);
    }
  }
}

/// A heuristic to stop plugins accidentally formatting a file to empty.
fn ensure_not_formatted_to_empty(original_text: &[u8], formatted_text: &[u8]) -> Result<()> {
  const MIN_CHARS_TO_EMPTY: usize = 300;
  if formatted_text.len() < 100 && original_text.len() > MIN_CHARS_TO_EMPTY {
    let original_text = String::from_utf8_lossy(original_text);
    let new_text = String::from_utf8_lossy(formatted_text);
    if original_text.trim().len() > MIN_CHARS_TO_EMPTY && new_text.trim().is_empty() {
      bail!(
        concat!(
          "The original file text was greater than {} characters, but the formatted text was empty. ",
          "Most likely this is a bug in the plugin and the dprint CLI has prevented the plugin from ",
          "formatting the file to an empty file. Please report this scenario.",
        ),
        MIN_CHARS_TO_EMPTY
      )
    }
  }
  Ok(())
}

/// Converts the error so it can be given back from a `FormatThreadJob`.
fn run_for_file_path_error_to_anyhow(err: RunForFilePathError) -> anyhow::Error {
  match err {
    RunForFilePathError::Any(err) => err,
    err => err.into(),
  }
}

/// Gets back the error a `FormatThreadJob` gave (see `run_for_file_path_error_to_anyhow`).
fn anyhow_to_run_for_file_path_error(err: anyhow::Error) -> RunForFilePathError {
  match err.downcast::<RunForFilePathError>() {
    Ok(err) => err,
    Err(err) => RunForFilePathError::Any(err),
  }
}

#[cfg(test)]
mod test {
  use std::rc::Rc;

  use super::*;
  use crate::utils::Semaphore;

  #[test]
  fn moves_large_files_first() {
    let names = ["a", "large1", "b", "large2", "missing", "c"];
    let queue = BatchQueue {
      max_read_bound_batches: None,
      running_count: AtomicUsize::new(0),
      file_count: AtomicUsize::new(0),
      read_nanos: AtomicU64::new(0),
      total_nanos: AtomicU64::new(0),
      files: Mutex::new(
        names
          .iter()
          .map(|name| BatchFile {
            path: Arc::new(PathBuf::from(name)),
            override_config: Default::default(),
          })
          .collect(),
      ),
      stop: AtomicFlag::default(),
      error_count: AtomicCounter::default(),
    };
    queue.move_large_files_first(|path| match path.to_str().unwrap() {
      "missing" => None,
      name if name.starts_with("large") => Some(LARGE_FILE_SIZE),
      // a file that was taken to be formatted in the meantime isn't added again
      "b" => {
        queue.files.lock().retain(|file| !file.path.ends_with("large1"));
        Some(LARGE_FILE_SIZE - 1)
      }
      _ => Some(0),
    });
    let result = std::iter::from_fn(|| queue.pop())
      .map(|file| file.path.to_string_lossy().into_owned())
      .collect::<Vec<_>>();
    assert_eq!(result, vec!["large2", "a", "b", "missing", "c"]);
  }

  #[test]
  fn batches_leave_only_when_bound_by_reading() {
    let new_queue = |max_read_bound_batches: Option<usize>, file_count: usize, read_nanos: u64| BatchQueue {
      max_read_bound_batches,
      running_count: AtomicUsize::new(6),
      file_count: AtomicUsize::new(file_count),
      read_nanos: AtomicU64::new(read_nanos),
      total_nanos: AtomicU64::new(100),
      files: Default::default(),
      stop: AtomicFlag::default(),
      error_count: AtomicCounter::default(),
    };
    let leave_count = |queue: BatchQueue| (0..10).filter(|_| queue.try_leave()).count();
    // leaves until only the max are left
    assert_eq!(leave_count(new_queue(Some(4), MIN_READ_BOUND_FILES, 51)), 2);
    // mostly formatting
    assert_eq!(leave_count(new_queue(Some(4), MIN_READ_BOUND_FILES, 50)), 0);
    // doesn't know yet
    assert_eq!(leave_count(new_queue(Some(4), MIN_READ_BOUND_FILES - 1, 51)), 0);
    // not limited on this platform
    assert_eq!(leave_count(new_queue(None, MIN_READ_BOUND_FILES, 51)), 0);
    // another batch isn't started when there are enough
    let queue = new_queue(Some(4), MIN_READ_BOUND_FILES, 51);
    assert!(queue.has_enough_batches(4));
    assert!(!queue.has_enough_batches(3));
  }

  #[test]
  fn should_get_line_range_byte_range() {
    fn get(text: &str, first: usize, last: usize) -> Option<std::ops::Range<usize>> {
      get_line_range_byte_range(text.as_bytes(), LineRange { first, last })
    }

    assert_eq!(get("a\nbb\nccc", 1, 1), Some(0..1));
    assert_eq!(get("a\nbb\nccc", 2, 3), Some(2..8));
    assert_eq!(get("a\nbb\nccc", 2, 100), Some(2..8));
    assert_eq!(get("a\nbb\nccc", 4, 4), None);
    assert_eq!(get("a\n", 1, 1), Some(0..1));
    assert_eq!(get("a\n", 2, 2), None);
    assert_eq!(get("", 1, 1), None);
    assert_eq!(get("\n\n", 2, 2), Some(1..1));
    assert_eq!(get("a\r\nb\r\n", 1, 1), Some(0..1));
    assert_eq!(get("a\r\nb\r\n", 1, 2), Some(0..4));
    assert_eq!(get("\r\n\r\n", 1, 1), Some(0..0));
  }

  #[test]
  fn should_merge_line_ranges() {
    fn merge(ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
      let ranges = ranges.iter().map(|&(first, last)| LineRange { first, last }).collect::<Vec<_>>();
      merge_line_ranges(&ranges).into_iter().map(|r| (r.first, r.last)).collect()
    }

    assert_eq!(merge(&[(5, 6), (1, 2)]), vec![(1, 2), (5, 6)]);
    assert_eq!(merge(&[(1, 2), (3, 4), (10, 12), (11, 11), (12, 20)]), vec![(1, 4), (10, 20)]);
    assert_eq!(merge(&[(1, usize::MAX), (2, 3)]), vec![(1, usize::MAX)]);
  }

  #[test]
  fn target_cpu_calc() {
    run_test(0, 0..100);
    run_test(1, 0..100);
    run_test(2, 0..100);
    run_test(3, 29..66);
    run_test(4, 46..75);
    run_test(5, 56..80);
    run_test(8, 71..87);
    run_test(10, 76..90);
    run_test(20, 87..95);
    run_test(30, 91..96);
    run_test(40, 94..97);
    run_test(49, 95..97);
    run_test(50, 95..97);
    run_test(100, 95..97);
    run_test(200, 95..97);

    #[track_caller]
    fn run_test(input: usize, bound: std::ops::Range<u8>) {
      let increase_bound = target_cpu_increase_bound(input);
      let decrease_bound = target_cpu_decrease_bound(input);
      assert_eq!(increase_bound..decrease_bound, bound);
    }
  }

  #[tokio::test]
  async fn test_throttle_cpu() {
    let semaphore1 = Rc::new(Semaphore::new(1));
    let semaphore2 = Rc::new(Semaphore::new(2));
    let permit1 = semaphore1.acquire().await;
    let permit2 = semaphore2.acquire().await;
    let permit3 = semaphore2.acquire().await;
    let semaphores = vec![semaphore1, semaphore2];
    assert!(throttle_cpu(&semaphores));
    assert_eq!(semaphores[1].max_permits(), 1);
    // still a pending removal
    assert!(!throttle_cpu(&semaphores));
    drop(permit2);
    assert!(throttle_cpu(&semaphores));
    assert_eq!(semaphores[0].max_permits(), 0);
    assert_eq!(semaphores[1].max_permits(), 1);
    // still a pending removal
    assert!(!throttle_cpu(&semaphores));
    drop(permit3);
    // only one permit remaining
    assert!(!throttle_cpu(&semaphores));
    drop(permit1);
    assert!(!throttle_cpu(&semaphores));
  }

  #[test]
  fn ensure_stable_format_for_editor() {
    let environment = crate::environment::TestEnvironment::new();
    assert!(!EnsureStableFormat::for_editor(&environment).0);
    for (value, expected) in [
      ("1", true),
      ("true", true),
      ("TRUE", true),
      (
        " 1
", true,
      ),
      ("0", false),
      ("false", false),
      ("", false),
    ] {
      environment.set_env_var("DPRINT_EDITOR_STABLE_FORMAT", Some(value));
      assert_eq!(EnsureStableFormat::for_editor(&environment).0, expected, "{:?}", value);
    }
  }
}

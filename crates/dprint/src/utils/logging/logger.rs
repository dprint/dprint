#[cfg(feature = "cli")]
use console_static_text::ConsoleSize;
#[cfg(feature = "cli")]
use console_static_text::ConsoleStaticText;
#[cfg(feature = "cli")]
use crossterm::QueueableCommand;
#[cfg(feature = "cli")]
use crossterm::cursor;
#[cfg(feature = "cli")]
use crossterm::style;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::io::stderr;
use std::io::stdout;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use parking_lot::RwLock;

use super::OutputSink;

#[cfg(feature = "cli")]
use crate::utils::terminal::get_terminal_size;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LogLevel {
  Error = 0,
  Warn = 1,
  Info = 2,
  Debug = 3,
  Silent = 4,
}

impl LogLevel {
  #[inline]
  pub fn is_debug(&self) -> bool {
    use LogLevel::*;
    matches!(self, Debug)
  }

  #[inline]
  pub fn is_info(&self) -> bool {
    use LogLevel::*;
    matches!(self, Debug | Info)
  }

  #[inline]
  pub fn is_warn(&self) -> bool {
    use LogLevel::*;
    matches!(self, Debug | Info | Warn)
  }

  #[inline]
  pub fn is_error(&self) -> bool {
    use LogLevel::*;
    matches!(self, Debug | Info | Warn | Error)
  }
}

#[cfg(feature = "cli")]
pub enum LoggerTextItem {
  Text(String),
  HangingText { text: String, indent: u16 },
}

#[cfg(feature = "cli")]
impl LoggerTextItem {
  pub fn as_static_text_item(&self) -> console_static_text::TextItem<'_> {
    match self {
      LoggerTextItem::Text(text) => console_static_text::TextItem::Text(Cow::Borrowed(text.as_str())),
      LoggerTextItem::HangingText { text, indent } => console_static_text::TextItem::HangingText {
        text: Cow::Borrowed(text.as_str()),
        indent: *indent,
      },
    }
  }
}

#[cfg(feature = "cli")]
#[derive(PartialOrd, Ord, PartialEq, Eq)]
pub(crate) enum LoggerRefreshItemKind {
  // numbered by display order
  ProgressBars = 0,
  Selection = 1,
}

#[cfg(feature = "cli")]
struct LoggerRefreshItem {
  kind: LoggerRefreshItemKind,
  text_items: Vec<LoggerTextItem>,
}

#[derive(Clone)]
pub struct LoggerOptions {
  pub initial_context_name: String,
  /// Whether stdout will be read by a program.
  pub is_stdout_machine_readable: bool,
  /// Code to exit with in the middle of the work when stdout is closed. Should
  /// be `None` when the work has side effects or when running as a library.
  pub closed_stdout_exit_code: Option<i32>,
  pub log_level: LogLevel,
}

pub struct Logger {
  output_lock: Mutex<LoggerState>,
  is_stdout_machine_readable: bool,
  /// The `LogLevel` as a number so it can be changed while logging (see
  /// `Logger::set_log_level`).
  log_level: AtomicU8,
  /// Where to log instead of stderr.
  sink: RwLock<Option<Arc<dyn OutputSink>>>,
  /// Whether an error other than a closed pipe occurred writing to stdout or stderr.
  had_write_error: Arc<AtomicBool>,
  /// Called the first time writing to a stream fails.
  on_write_error: Box<dyn Fn(LoggerWriteError) + Send + Sync>,
}

struct LoggerState {
  last_context_name: String,
  std_out: LoggerStream,
  std_err: LoggerStream,
  #[cfg(feature = "cli")]
  refresh_items: Vec<LoggerRefreshItem>,
  #[cfg(feature = "cli")]
  static_text: ConsoleStaticText,
}

impl Logger {
  pub fn new(options: &LoggerOptions) -> Self {
    let closed_stdout_exit_code = options.closed_stdout_exit_code;
    let had_write_error = Arc::new(AtomicBool::new(false));
    let std_out = stdout();
    let std_err = stderr();
    Self::with_streams(
      options,
      LoggerStream::new(LoggerStreamKind::Stdout, std_out.is_terminal(), Box::new(std_out)),
      LoggerStream::new(LoggerStreamKind::Stderr, std_err.is_terminal(), Box::new(std_err)),
      had_write_error.clone(),
      Box::new(move |err| handle_write_error(err, closed_stdout_exit_code, &had_write_error)),
    )
  }

  /// Whether some output was lost for a reason other than the reader closing the pipe.
  pub fn had_write_error(&self) -> bool {
    self.had_write_error.load(Ordering::Relaxed)
  }

  fn with_streams(
    options: &LoggerOptions,
    std_out: LoggerStream,
    std_err: LoggerStream,
    had_write_error: Arc<AtomicBool>,
    on_write_error: Box<dyn Fn(LoggerWriteError) + Send + Sync>,
  ) -> Self {
    Logger {
      output_lock: Mutex::new(LoggerState {
        last_context_name: options.initial_context_name.clone(),
        std_out,
        std_err,
        #[cfg(feature = "cli")]
        refresh_items: Vec::new(),
        #[cfg(feature = "cli")]
        static_text: ConsoleStaticText::new(|| {
          let size = get_terminal_size();
          ConsoleSize {
            cols: size.map(|s| s.cols),
            rows: size.map(|s| s.rows),
          }
        }),
      }),
      is_stdout_machine_readable: options.is_stdout_machine_readable,
      log_level: AtomicU8::new(options.log_level as u8),
      sink: Default::default(),
      had_write_error,
      on_write_error,
    }
  }

  /// Logs to the sink instead of stderr from now on.
  pub fn set_sink(&self, sink: Arc<dyn OutputSink>) {
    *self.sink.write() = Some(sink);
  }

  #[inline]
  pub fn log_level(&self) -> LogLevel {
    match self.log_level.load(Ordering::Relaxed) {
      0 => LogLevel::Error,
      1 => LogLevel::Warn,
      2 => LogLevel::Info,
      3 => LogLevel::Debug,
      _ => LogLevel::Silent,
    }
  }

  /// Changes the log level (ex. when an editor's setting for it changes).
  pub fn set_log_level(&self, log_level: LogLevel) {
    self.log_level.store(log_level as u8, Ordering::Relaxed);
  }

  pub fn log(&self, text: &str, context_name: &str) {
    if self.is_stdout_machine_readable {
      return;
    }
    let mut state = self.output_lock.lock();
    self.inner_log(&mut state, true, text, context_name);
  }

  pub fn log_machine_readable(&self, text_bytes: &[u8]) {
    let mut state = self.output_lock.lock();
    // This should clear stderr before outputting stdout,
    // but it's never used in a situation where it matters
    // so for simplicitly that hasn't been implemented here
    let result = state.std_out.write(|writer| writer.write_all(text_bytes));
    self.handle_write_result(result);
  }

  /// Don't ever call this directly. It's only used by the macro, which
  /// is why it has this name to discourage its accidental use.
  pub fn __log_stderr__(&self, text: &str) {
    self.__log_stderr_with_level__(LogLevel::Info, text);
  }

  /// Don't ever call this directly. It's only used by the macro, which
  /// is why it has this name to discourage its accidental use.
  pub fn __log_stderr_with_level__(&self, level: LogLevel, text: &str) {
    self.log_stderr_with_context(level, text, "dprint");
  }

  pub fn log_stderr_with_context(&self, level: LogLevel, text: &str, context_name: &str) {
    if let Some(sink) = &*self.sink.read() {
      sink.log(level, &get_sink_text(text, context_name));
      return;
    }
    let text = get_stderr_text(level, text);
    let mut state = self.output_lock.lock();
    self.inner_log(&mut state, false, &text, context_name);
  }

  #[cfg(feature = "cli")]
  pub fn log_text_items(&self, text_items: &[LoggerTextItem], context_name: &str) {
    let terminal_width = get_terminal_size().map(|s| s.cols);
    let text = render_text_items_with_width(text_items, terminal_width);
    self.log(&text, context_name);
  }

  fn inner_log(&self, state: &mut LoggerState, is_std_out: bool, text: &str, context_name: &str) {
    let mut stderr_text = String::new();

    #[cfg(feature = "cli")]
    let terminal_size = if state.refresh_items.is_empty() {
      None
    } else {
      Some(state.static_text.console_size())
    };
    #[cfg(feature = "cli")]
    if let Some(terminal_size) = terminal_size
      && let Some(text) = state.static_text.render_clear_with_size(terminal_size)
    {
      stderr_text = text;
    }

    let mut output_text = String::new();
    if state.last_context_name != context_name {
      // don't output this if stdout is machine readable
      if !is_std_out || !self.is_stdout_machine_readable {
        output_text.push_str(&format!("[{}]\n", context_name));
      }
      state.last_context_name = context_name.to_string();
    }

    output_text.push_str(text);

    // only add a newline if the logged text does not end with one
    if !output_text.ends_with('\n') {
      output_text.push('\n');
    }
    let is_terminal = if is_std_out { state.std_out.is_terminal } else { state.std_err.is_terminal };
    // only check for raw mode when the stream is a terminal because that check
    // opens the console on windows, which is slow to do for every line
    let is_raw_terminal = is_terminal && is_raw_mode_enabled();
    if is_raw_terminal {
      output_text = output_text.replace("\r\n", "\n").replace('\n', "\r\n");
    }

    if is_std_out {
      if !output_text.is_empty() {
        // render the stderr clear first
        if !stderr_text.is_empty() {
          let result = state.std_err.write(|writer| writer.write_all(stderr_text.as_bytes()));
          self.handle_write_result(result);
          stderr_text.clear();
        }
        // now output stdout
        let result = state.std_out.write(|writer| writer.write_all(output_text.as_bytes()));
        self.handle_write_result(result);
      }
    } else {
      stderr_text.push_str(&output_text);
    }

    // finally render stderr
    #[cfg(feature = "cli")]
    if let Some(terminal_size) = terminal_size
      && let Some(text) = self.render_draw_items(state, terminal_size)
    {
      stderr_text.push_str(&text);
    }

    if !stderr_text.is_empty() {
      let result = state.std_err.write(|writer| writer.write_all(stderr_text.as_bytes()));
      self.handle_write_result(result);
    }
  }

  #[cfg(feature = "cli")]
  pub(crate) fn set_refresh_item(&self, kind: LoggerRefreshItemKind, text_items: Vec<LoggerTextItem>) {
    self.with_update_refresh_items(move |refresh_items| match refresh_items.binary_search_by(|i| i.kind.cmp(&kind)) {
      Ok(pos) => {
        let refresh_item = refresh_items.get_mut(pos).unwrap();
        refresh_item.text_items = text_items;
      }
      Err(pos) => {
        let refresh_item = LoggerRefreshItem { kind, text_items };
        refresh_items.insert(pos, refresh_item);
      }
    });
  }

  #[cfg(feature = "cli")]
  pub(crate) fn remove_refresh_item(&self, kind: LoggerRefreshItemKind) {
    self.with_update_refresh_items(move |refresh_items| {
      if let Ok(pos) = refresh_items.binary_search_by(|i| i.kind.cmp(&kind)) {
        refresh_items.remove(pos);
      } else {
        // already removed
      }
    });
  }

  #[cfg(feature = "cli")]
  fn with_update_refresh_items(&self, update_refresh_items: impl FnOnce(&mut Vec<LoggerRefreshItem>)) {
    let mut state = self.output_lock.lock();

    // hide the cursor if showing a refresh item for the first time
    let hide_cursor = state.refresh_items.is_empty();

    update_refresh_items(&mut state.refresh_items);

    let size = state.static_text.console_size();
    let text = self.render_draw_items(&mut state, size);

    // show the cursor if no longer showing a refresh item
    let show_cursor = state.refresh_items.is_empty();

    let result = state.std_err.write(|writer| {
      if hide_cursor {
        writer.queue(cursor::Hide)?;
      }
      if let Some(text) = text {
        writer.queue(style::Print(text))?;
      }
      if show_cursor {
        writer.queue(cursor::Show)?;
      }
      Ok(())
    });
    self.handle_write_result(result);
  }

  #[cfg(feature = "cli")]
  fn render_draw_items(&self, state: &mut LoggerState, size: ConsoleSize) -> Option<String> {
    let text_items = state.refresh_items.iter().flat_map(|item| item.text_items.iter());
    let text_items = text_items.map(|i| i.as_static_text_item()).collect::<Vec<_>>();
    state.static_text.render_items_with_size(text_items.iter(), size)
  }

  fn handle_write_result(&self, result: Result<(), LoggerWriteError>) {
    if let Err(err) = result {
      (self.on_write_error)(err);
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoggerStreamKind {
  Stdout,
  Stderr,
}

impl std::fmt::Display for LoggerStreamKind {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      LoggerStreamKind::Stdout => f.write_str("stdout"),
      LoggerStreamKind::Stderr => f.write_str("stderr"),
    }
  }
}

/// An error writing to stdout or stderr.
#[derive(Debug)]
struct LoggerWriteError {
  stream: LoggerStreamKind,
  err: io::Error,
}

impl LoggerWriteError {
  /// The code to exit the process with right now, or `None` to keep going.
  ///
  /// Losing stderr never stops the work because it's not the command's output.
  fn exit_code(&self, closed_stdout_exit_code: Option<i32>) -> Option<i32> {
    match self.stream {
      LoggerStreamKind::Stdout if self.is_closed() => closed_stdout_exit_code,
      LoggerStreamKind::Stdout => closed_stdout_exit_code.map(|_| 1),
      LoggerStreamKind::Stderr => None,
    }
  }

  /// The message to report, which is `None` when the reader closed the pipe.
  fn message(&self) -> Option<String> {
    if self.is_closed() {
      None
    } else {
      Some(format!("Error writing to {}: {:#}", self.stream, self.err))
    }
  }

  /// Whether nothing reads the output anymore.
  fn is_closed(&self) -> bool {
    match self.err.kind() {
      io::ErrorKind::BrokenPipe => true,
      // a socket that's closed before everything was read (ex. Node.js uses
      // sockets for the output of its child processes on unix)
      io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => true,
      // ERROR_PIPE_NOT_CONNECTED, which is when the reader disconnects a named
      // pipe and has no error kind
      _ => cfg!(windows) && self.err.raw_os_error() == Some(233),
    }
  }
}

/// Reports the error, then exits when that's safe in order to stop work that
/// only exists to produce output (ex. `dprint check --list-different | head -1`).
/// Otherwise, the work continues without the stream because exiting could leave
/// a file that's being written on another thread truncated.
fn handle_write_error(err: LoggerWriteError, closed_stdout_exit_code: Option<i32>, had_write_error: &AtomicBool) {
  if let Some(message) = err.message() {
    had_write_error.store(true, Ordering::Relaxed);
    // stderr might be what failed, so ignore an error writing this
    let _ = writeln!(stderr(), "{}", message);
  }
  if let Some(exit_code) = err.exit_code(closed_stdout_exit_code) {
    std::process::exit(exit_code);
  }
}

/// Stdout or stderr, which ignores writes after one fails.
struct LoggerStream {
  kind: LoggerStreamKind,
  /// Stored because checking this for every line is slow when lots of lines
  /// are logged.
  is_terminal: bool,
  is_failed: bool,
  writer: Box<dyn Write + Send>,
}

impl LoggerStream {
  fn new(kind: LoggerStreamKind, is_terminal: bool, writer: Box<dyn Write + Send>) -> Self {
    Self {
      kind,
      is_terminal,
      is_failed: false,
      writer,
    }
  }

  /// Writes with the provided function, then flushes.
  fn write(&mut self, write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<(), LoggerWriteError> {
    if self.is_failed {
      return Ok(());
    }
    let result = write(&mut self.writer).and_then(|_| self.writer.flush());
    result.map_err(|err| {
      self.is_failed = true;
      LoggerWriteError { stream: self.kind, err }
    })
  }
}

/// Whether the terminal is in raw mode, which happens when something is logged
/// while a key is read (ex. a prompt waiting on a download). A newline doesn't
/// go back to the start of the line there on unix, so it needs a carriage
/// return.
#[cfg(feature = "cli")]
fn is_raw_mode_enabled() -> bool {
  crossterm::terminal::is_raw_mode_enabled().unwrap_or(false)
}

#[cfg(not(feature = "cli"))]
fn is_raw_mode_enabled() -> bool {
  false
}

/// Renders the text items with the specified width.
#[cfg(feature = "cli")]
pub fn render_text_items_with_width(text_items: &[LoggerTextItem], terminal_width: Option<u16>) -> String {
  let mut static_text = ConsoleStaticText::new(move || ConsoleSize {
    cols: terminal_width,
    rows: None,
  });
  static_text.keep_cursor_zero_column(false);
  let text_items = text_items.iter().map(|i| i.as_static_text_item()).collect::<Vec<_>>();
  static_text
    .render_items_with_size(
      text_items.iter(),
      ConsoleSize {
        cols: terminal_width,
        rows: None,
      },
    )
    .unwrap_or_default()
}

/// Gets the text to log to stderr, which says when it's debug information.
pub fn get_stderr_text(level: LogLevel, text: &str) -> Cow<'_, str> {
  if level == LogLevel::Debug {
    Cow::Owned(format!("[DEBUG] {}", text))
  } else {
    Cow::Borrowed(text)
  }
}

/// Gets the text to log to a sink, which says where it's from when that's not
/// dprint (ex. a plugin).
pub fn get_sink_text<'a>(text: &'a str, context_name: &str) -> Cow<'a, str> {
  if context_name == "dprint" {
    Cow::Borrowed(text)
  } else {
    Cow::Owned(format!("[{}] {}", context_name, text))
  }
}

#[cfg(test)]
mod test {
  use std::io;
  use std::io::Write;
  use std::sync::Arc;

  use parking_lot::Mutex;

  use super::*;

  #[test]
  fn stops_writing_stdout_after_broken_pipe() {
    let stdout = FailingWriter::new(io::ErrorKind::BrokenPipe);
    let stderr = FailingWriter::new(io::ErrorKind::Other);
    let (logger, errors) = create_logger(stdout.clone(), stderr.clone());

    logger.log("first", "dprint");
    logger.log("second", "dprint");
    logger.log_machine_readable(b"third");

    // only the first write was attempted and stderr wasn't used
    assert_eq!(stdout.write_count(), 1);
    assert_eq!(stderr.write_count(), 0);
    let errors = errors.lock();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].stream, LoggerStreamKind::Stdout);
    // exits quietly
    assert_eq!(errors[0].exit_code(Some(20)), Some(20));
    assert_eq!(errors[0].message(), None);
    // a command that writes files needs to finish
    assert_eq!(errors[0].exit_code(None), None);
  }

  #[test]
  fn reports_other_write_errors() {
    let stdout = FailingWriter::new(io::ErrorKind::BrokenPipe);
    let stderr = FailingWriter::new(io::ErrorKind::PermissionDenied);
    let (logger, errors) = create_logger(stdout.clone(), stderr.clone());

    logger.log_stderr_with_context(LogLevel::Info, "first", "dprint");
    logger.log_stderr_with_context(LogLevel::Info, "second", "dprint");
    #[cfg(feature = "cli")]
    logger.set_refresh_item(LoggerRefreshItemKind::ProgressBars, vec![LoggerTextItem::Text("progress".to_string())]);

    assert_eq!(stdout.write_count(), 0);
    assert_eq!(stderr.write_count(), 1);
    let errors = errors.lock();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].stream, LoggerStreamKind::Stderr);
    assert_eq!(errors[0].exit_code(Some(20)), None);
    assert_eq!(errors[0].message(), Some("Error writing to stderr: failed".to_string()));
  }

  #[test]
  fn closed_output_errors() {
    fn is_closed(err: io::Error) -> bool {
      let stream = LoggerStreamKind::Stdout;
      LoggerWriteError { stream, err }.is_closed()
    }

    assert!(is_closed(io::ErrorKind::BrokenPipe.into()));
    assert!(is_closed(io::ErrorKind::ConnectionReset.into()));
    assert!(is_closed(io::ErrorKind::ConnectionAborted.into()));
    assert_eq!(is_closed(io::Error::from_raw_os_error(233)), cfg!(windows));
    assert!(!is_closed(io::ErrorKind::StorageFull.into()));
  }

  #[test]
  fn exit_code_for_other_stdout_error() {
    let err = LoggerWriteError {
      stream: LoggerStreamKind::Stdout,
      err: io::ErrorKind::StorageFull.into(),
    };
    assert_eq!(err.exit_code(Some(20)), Some(1));
    assert_eq!(err.exit_code(None), None);
  }

  fn create_logger(stdout: FailingWriter, stderr: FailingWriter) -> (Logger, Arc<Mutex<Vec<LoggerWriteError>>>) {
    let errors: Arc<Mutex<Vec<LoggerWriteError>>> = Default::default();
    let logger = Logger::with_streams(
      &LoggerOptions {
        initial_context_name: "dprint".to_string(),
        is_stdout_machine_readable: false,
        closed_stdout_exit_code: None,
        log_level: LogLevel::Info,
      },
      LoggerStream::new(LoggerStreamKind::Stdout, false, Box::new(stdout)),
      LoggerStream::new(LoggerStreamKind::Stderr, false, Box::new(stderr)),
      Arc::new(AtomicBool::new(false)),
      Box::new({
        let errors = errors.clone();
        move |err| errors.lock().push(err)
      }),
    );
    (logger, errors)
  }

  /// A writer that fails every write with the provided error kind.
  #[derive(Clone)]
  struct FailingWriter {
    kind: io::ErrorKind,
    write_count: Arc<Mutex<usize>>,
  }

  impl FailingWriter {
    fn new(kind: io::ErrorKind) -> Self {
      Self {
        kind,
        write_count: Default::default(),
      }
    }

    fn write_count(&self) -> usize {
      *self.write_count.lock()
    }
  }

  impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
      *self.write_count.lock() += 1;
      Err(io::Error::new(self.kind, "failed"))
    }

    fn flush(&mut self) -> io::Result<()> {
      Ok(())
    }
  }
}

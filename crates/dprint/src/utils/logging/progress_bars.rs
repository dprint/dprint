#[cfg(feature = "cli")]
use deno_terminal::colors;
#[cfg(feature = "cli")]
use parking_lot::Mutex;
use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
#[cfg(feature = "cli")]
use std::time::Duration;
#[cfg(feature = "cli")]
use std::time::SystemTime;

#[cfg(feature = "cli")]
use crate::utils::get_terminal_size;
use crate::utils::is_terminal_interactive;

use super::Logger;
#[cfg(feature = "cli")]
use super::LoggerRefreshItemKind;
#[cfg(feature = "cli")]
use super::LoggerTextItem;
use super::OutputSink;

// Inspired by Indicatif, but this custom implementation allows for more control over
// what's going on under the hood and it works better with the multi-threading model
// going on in dprint.

/// Maximum width the bar section (elapsed text + bar) may take up.
#[cfg(feature = "cli")]
const MAX_BAR_SECTION_WIDTH: usize = 50;
/// Width to assume when the terminal size can't be determined.
#[cfg(feature = "cli")]
const DEFAULT_TERMINAL_WIDTH: u16 = 80;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProgressBarStyle {
  Download,
  Action,
}

pub struct ProgressBar {
  id: usize,
  inner: ProgressBarInner,
}

enum ProgressBarInner {
  #[cfg(feature = "cli")]
  Terminal {
    logger: Arc<Logger>,
    state: Arc<Mutex<InternalState>>,
    pos: Arc<RwLock<usize>>,
  },
  Sink {
    sink: Arc<dyn OutputSink>,
    total_size: usize,
    is_finished: AtomicBool,
  },
}

impl Drop for ProgressBar {
  fn drop(&mut self) {
    self.finish();
  }
}

impl ProgressBar {
  pub fn set_position(&self, new_pos: usize) {
    match &self.inner {
      #[cfg(feature = "cli")]
      ProgressBarInner::Terminal { pos, .. } => {
        let mut pos = pos.write();
        *pos = new_pos;
      }
      ProgressBarInner::Sink { sink, total_size, .. } => sink.update_progress(self.id, new_pos, *total_size),
    }
  }

  pub fn finish(&self) {
    match &self.inner {
      #[cfg(feature = "cli")]
      ProgressBarInner::Terminal { logger, state, .. } => {
        let mut internal_state = state.lock();

        if let Some(index) = internal_state.progress_bars.iter().position(|p| p.id == self.id) {
          internal_state.progress_bars.remove(index);

          if internal_state.progress_bars.is_empty() {
            logger.remove_refresh_item(LoggerRefreshItemKind::ProgressBars);
            internal_state.drawer_id += 1;
          }
        }
      }
      ProgressBarInner::Sink { sink, is_finished, .. } => {
        if !is_finished.swap(true, Ordering::Relaxed) {
          sink.finish_progress(self.id);
        }
      }
    }
  }
}

/// The progress bars, which are shared by what shows progress so that they
/// can be replaced (ex. to send the progress to an editor).
#[derive(Clone, Default)]
pub struct ProgressBarsCell(Arc<RwLock<Option<Arc<ProgressBars>>>>);

impl ProgressBarsCell {
  pub fn new(progress_bars: Option<Arc<ProgressBars>>) -> Self {
    Self(Arc::new(RwLock::new(progress_bars)))
  }

  pub fn get(&self) -> Option<Arc<ProgressBars>> {
    self.0.read().clone()
  }

  pub fn set(&self, progress_bars: Option<Arc<ProgressBars>>) {
    *self.0.write() = progress_bars;
  }
}

pub struct ProgressBars {
  backend: ProgressBarsBackend,
}

enum ProgressBarsBackend {
  #[cfg(feature = "cli")]
  Terminal { logger: Arc<Logger>, state: Arc<Mutex<InternalState>> },
  /// Sends the progress to the sink instead (ex. to an editor).
  Sink { sink: Arc<dyn OutputSink>, next_id: AtomicUsize },
}

#[cfg(feature = "cli")]
struct ProgressBarState {
  id: usize,
  start_time: SystemTime,
  message: String,
  size: usize,
  style: ProgressBarStyle,
  pos: Arc<RwLock<usize>>,
}

#[cfg(feature = "cli")]
struct InternalState {
  // this ensures only one draw thread is running
  drawer_id: usize,
  progress_bar_counter: usize,
  progress_bars: Vec<ProgressBarState>,
}

impl ProgressBars {
  /// Checks if progress bars are supported
  pub fn are_supported() -> bool {
    is_terminal_interactive()
  }

  /// Creates a new ProgressBars or returns None when not supported.
  #[cfg(feature = "cli")]
  pub fn new(logger: &Arc<Logger>) -> Option<Self> {
    if ProgressBars::are_supported() {
      Some(ProgressBars {
        backend: ProgressBarsBackend::Terminal {
          logger: logger.clone(),
          state: Arc::new(Mutex::new(InternalState {
            drawer_id: 0,
            progress_bar_counter: 0,
            progress_bars: Vec::new(),
          })),
        },
      })
    } else {
      None
    }
  }

  /// Creates a new ProgressBars or returns None when not supported.
  #[cfg(not(feature = "cli"))]
  pub fn new(_logger: &Arc<Logger>) -> Option<Self> {
    None
  }

  /// Creates progress bars that send the progress to the sink instead of
  /// drawing them.
  pub fn with_sink(sink: Arc<dyn OutputSink>) -> Self {
    ProgressBars {
      backend: ProgressBarsBackend::Sink {
        sink,
        next_id: Default::default(),
      },
    }
  }

  pub fn add_progress(&self, message: String, _style: ProgressBarStyle, total_size: usize) -> ProgressBar {
    match &self.backend {
      #[cfg(feature = "cli")]
      ProgressBarsBackend::Terminal { logger, state } => {
        let mut internal_state = state.lock();
        let id = internal_state.progress_bar_counter;
        let pos = Arc::new(RwLock::new(0));
        let pb_state = ProgressBarState {
          id,
          start_time: SystemTime::now(),
          message,
          size: total_size,
          style: _style,
          pos: pos.clone(),
        };
        let pb = ProgressBar {
          id,
          inner: ProgressBarInner::Terminal {
            logger: logger.clone(),
            state: state.clone(),
            pos,
          },
        };
        internal_state.progress_bars.push(pb_state);
        internal_state.progress_bar_counter += 1;

        if internal_state.progress_bars.len() == 1 {
          Self::start_draw_thread(logger, state, &mut internal_state);
        }

        pb
      }
      ProgressBarsBackend::Sink { sink, next_id } => {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        sink.start_progress(id, &message, total_size);
        ProgressBar {
          id,
          inner: ProgressBarInner::Sink {
            sink: sink.clone(),
            total_size,
            is_finished: Default::default(),
          },
        }
      }
    }
  }

  #[cfg(feature = "cli")]
  fn start_draw_thread(logger: &Arc<Logger>, state: &Arc<Mutex<InternalState>>, internal_state: &mut InternalState) {
    internal_state.drawer_id += 1;
    let drawer_id = internal_state.drawer_id;
    let internal_state = state.clone();
    let logger = logger.clone();
    dprint_core::async_runtime::spawn_blocking(move || {
      loop {
        {
          let internal_state = internal_state.lock();
          // exit if not the current draw thread or there are no more progress bars
          if internal_state.drawer_id != drawer_id || internal_state.progress_bars.is_empty() {
            break;
          }

          let terminal_width = get_terminal_size().map(|s| s.cols).unwrap_or(DEFAULT_TERMINAL_WIDTH);
          let mut text = String::new();
          for (i, progress_bar) in internal_state.progress_bars.iter().enumerate() {
            if i > 0 {
              text.push('\n');
            }
            text.push_str(&progress_bar.message);
            text.push('\n');
            text.push_str(&get_progress_bar_text(
              terminal_width,
              *progress_bar.pos.read(),
              progress_bar.size,
              progress_bar.style,
              progress_bar.start_time.elapsed().unwrap(),
            ));
          }

          logger.set_refresh_item(LoggerRefreshItemKind::ProgressBars, vec![LoggerTextItem::Text(text)]);
        }

        std::thread::sleep(Duration::from_millis(120));
      }
    });
  }
}

#[cfg(feature = "cli")]
fn get_progress_bar_text(terminal_width: u16, pos: usize, total: usize, pb_style: ProgressBarStyle, duration: Duration) -> String {
  let total = std::cmp::max(pos, total); // increase the total when pos > total
  let bytes_text = if pb_style == ProgressBarStyle::Download {
    format!(" {}/{}", get_bytes_text(pos, total), get_bytes_text(total, total))
  } else {
    String::new()
  };

  let elapsed_text = get_elapsed_text(duration);
  let mut text = String::new();
  text.push_str(&elapsed_text);
  // get progress bar
  let percent = pos as f32 / total as f32;
  // don't include the bytes text in this because a string going from X.XXMB to XX.XXMB should not adjust the progress bar
  let total_bars = get_total_bars(terminal_width, elapsed_text.len());
  if total_bars == 0 {
    // the terminal is too narrow to draw a bar
    text.push_str(&bytes_text);
    return text;
  }
  let completed_bars = (total_bars as f32 * percent).floor() as usize;
  text.push_str(" [");
  if completed_bars != total_bars {
    if completed_bars > 0 {
      text.push_str(&format!("{}", colors::cyan(format!("{}{}", "#".repeat(completed_bars - 1), ">"))))
    }
    text.push_str(&format!("{}", colors::intense_blue("-".repeat(total_bars - completed_bars))))
  } else {
    text.push_str(&format!("{}", colors::cyan("#".repeat(completed_bars))))
  }
  text.push(']');

  // bytes text
  text.push_str(&bytes_text);

  text
}

#[cfg(feature = "cli")]
fn get_total_bars(terminal_width: u16, elapsed_text_len: usize) -> usize {
  // reserve some space at the end for the bytes text
  let available_width = (terminal_width.saturating_sub(15) as usize).min(MAX_BAR_SECTION_WIDTH);
  // the bar is surrounded by ` [` and `]`, which the elapsed text is not
  available_width.saturating_sub(elapsed_text_len + 3)
}

#[cfg(feature = "cli")]
fn get_bytes_text(byte_count: usize, total_bytes: usize) -> String {
  let bytes_to_kb = 1_000;
  let bytes_to_mb = 1_000_000;
  return if total_bytes < bytes_to_mb {
    get_in_format(byte_count, bytes_to_kb, "KB")
  } else {
    get_in_format(byte_count, bytes_to_mb, "MB")
  };

  fn get_in_format(byte_count: usize, conversion: usize, suffix: &str) -> String {
    let converted_value = byte_count / conversion;
    let decimal = (byte_count % conversion) * 100 / conversion;
    format!("{}.{:0>2}{}", converted_value, decimal, suffix)
  }
}

#[cfg(feature = "cli")]
fn get_elapsed_text(elapsed: Duration) -> String {
  let elapsed_secs = elapsed.as_secs();
  let seconds = elapsed_secs % 60;
  let minutes = elapsed_secs / 60;
  format!("[{:0>2}:{:0>2}]", minutes, seconds)
}

#[cfg(all(test, feature = "cli"))]
mod test {
  use super::*;
  use std::time::Duration;

  #[test]
  fn should_get_total_bars() {
    // "[00:00]".len() == 7
    assert_eq!(get_total_bars(80, 7), 40);
    assert_eq!(get_total_bars(65, 7), 40);
    assert_eq!(get_total_bars(64, 7), 39);
    assert_eq!(get_total_bars(40, 7), 15);
    assert_eq!(get_total_bars(26, 7), 1);
    assert_eq!(get_total_bars(25, 7), 0);
    // these used to underflow and panic with a capacity overflow (#1222)
    assert_eq!(get_total_bars(24, 7), 0);
    assert_eq!(get_total_bars(15, 7), 0);
    assert_eq!(get_total_bars(14, 7), 0);
    assert_eq!(get_total_bars(0, 7), 0);
    // "[5940:00]".len() == 9
    assert_eq!(get_total_bars(80, 9), 38);
    assert_eq!(get_total_bars(27, 9), 0);
  }

  #[test]
  fn should_not_draw_bar_when_terminal_too_narrow() {
    let text = get_progress_bar_text(20, 0, 10, ProgressBarStyle::Action, Duration::from_secs(1));
    assert_eq!(text, "[00:01]");
    let text = get_progress_bar_text(20, 5, 10, ProgressBarStyle::Download, Duration::from_secs(1));
    assert_eq!(text, "[00:01] 0.00KB/0.01KB");
  }

  #[test]
  fn should_get_progress_bar_text_for_any_terminal_width() {
    for terminal_width in 0..=200u16 {
      for style in [ProgressBarStyle::Action, ProgressBarStyle::Download] {
        for (pos, total) in [(0, 0), (0, 10), (1, 10), (5, 10), (10, 10), (20, 10)] {
          for duration in [Duration::from_secs(0), Duration::from_secs(60 * 60 * 99)] {
            get_progress_bar_text(terminal_width, pos, total, style, duration);
          }
        }
      }
    }
  }

  #[test]
  fn should_get_bytes_text() {
    assert_eq!(get_bytes_text(9, 999), "0.00KB");
    assert_eq!(get_bytes_text(10, 999), "0.01KB");
    assert_eq!(get_bytes_text(100, 999), "0.10KB");
    assert_eq!(get_bytes_text(200, 999), "0.20KB");
    assert_eq!(get_bytes_text(520, 999), "0.52KB");
    assert_eq!(get_bytes_text(1000, 10_000), "1.00KB");
    assert_eq!(get_bytes_text(10_000, 10_000), "10.00KB");
    assert_eq!(get_bytes_text(999_999, 990_999), "999.99KB");
    assert_eq!(get_bytes_text(1_000_000, 1_000_000), "1.00MB");
    assert_eq!(get_bytes_text(9_524_102, 10_000_000), "9.52MB");
  }

  #[test]
  fn should_get_elapsed_text() {
    assert_eq!(get_elapsed_text(Duration::from_secs(1)), "[00:01]");
    assert_eq!(get_elapsed_text(Duration::from_secs(20)), "[00:20]");
    assert_eq!(get_elapsed_text(Duration::from_secs(59)), "[00:59]");
    assert_eq!(get_elapsed_text(Duration::from_secs(60)), "[01:00]");
    assert_eq!(get_elapsed_text(Duration::from_secs(60 * 5 + 23)), "[05:23]");
    assert_eq!(get_elapsed_text(Duration::from_secs(60 * 59 + 59)), "[59:59]");
    assert_eq!(get_elapsed_text(Duration::from_secs(60 * 60)), "[60:00]");
    assert_eq!(get_elapsed_text(Duration::from_secs(60 * 60 * 3 + 20 * 60 + 2)), "[200:02]");
    assert_eq!(get_elapsed_text(Duration::from_secs(60 * 60 * 99)), "[5940:00]");
  }
}

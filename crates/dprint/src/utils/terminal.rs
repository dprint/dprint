use std::io;
#[cfg(feature = "cli")]
use std::io::IsTerminal;
#[cfg(feature = "cli")]
use std::time::Duration;

#[cfg(feature = "cli")]
use crossterm::event::Event;
#[cfg(feature = "cli")]
use crossterm::event::KeyCode;
#[cfg(feature = "cli")]
use crossterm::event::KeyEvent;
#[cfg(feature = "cli")]
use crossterm::event::KeyEventKind;
#[cfg(feature = "cli")]
use crossterm::event::KeyModifiers;
#[cfg(feature = "cli")]
use crossterm::event::poll;
#[cfg(feature = "cli")]
use crossterm::event::read;
#[cfg(feature = "cli")]
use crossterm::terminal;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TerminalReadError {
  #[error(transparent)]
  Io(#[from] io::Error),
  #[cfg(unix)]
  #[error("The terminal was closed.")]
  Closed,
  #[cfg(unix)]
  #[error("Panicked reading the terminal.")]
  Panicked,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct TerminalSize {
  pub cols: u16,
  pub rows: u16,
}

/// Gets the terminal size.
#[cfg(feature = "cli")]
pub fn get_terminal_size() -> Option<TerminalSize> {
  match crossterm::terminal::size() {
    Ok(size) => Some(TerminalSize { cols: size.0, rows: size.1 }),
    Err(_) => None,
  }
}

/// Gets the terminal size.
#[cfg(not(feature = "cli"))]
pub fn get_terminal_size() -> Option<TerminalSize> {
  None
}

/// If the terminal is interactive.
#[cfg(feature = "cli")]
pub fn is_terminal_interactive() -> bool {
  std::io::stderr().is_terminal() && get_terminal_size().is_some()
}

/// If the terminal is interactive.
#[cfg(not(feature = "cli"))]
pub fn is_terminal_interactive() -> bool {
  false
}

/// Replaces the control characters (other than newlines and tabs) in text
/// from somewhere untrusted, such as a message a plugin's publisher wrote, so
/// it can't send escape sequences to the terminal.
pub fn replace_control_chars(text: &str) -> String {
  text
    .chars()
    .map(|c| if c.is_control() && !matches!(c, '\n' | '\t') { '\u{FFFD}' } else { c })
    .collect()
}

/// How long the terminal's size has to stay the same for a resize to be
/// reported, so dragging its edge is a single resize instead of many.
#[cfg(feature = "cli")]
const RESIZE_SETTLE_TIME: Duration = Duration::from_millis(75);

/// Waits for a key to be pressed. This also returns once the terminal was
/// resized, so what's shown can be drawn again for its new size.
#[cfg(feature = "cli")]
pub(crate) fn read_terminal_key_press() -> Result<Event, TerminalReadError> {
  // https://github.com/crossterm-rs/crossterm/issues/521
  let was_raw_mode_enabled = terminal::is_raw_mode_enabled()?;
  if !was_raw_mode_enabled {
    terminal::enable_raw_mode()?;
  }

  let result = read_unless_terminal_closed(|| read_key_press_or_resize(&mut CrosstermEvents));
  if !was_raw_mode_enabled {
    let disable_result = terminal::disable_raw_mode();
    // prefer the error from reading because this also fails when the terminal is closed
    if result.is_ok() {
      disable_result?;
    }
  }
  match result {
    Ok(Event::Key(KeyEvent {
      code: KeyCode::Char('c'),
      modifiers: KeyModifiers::CONTROL,
      kind,
      state,
    })) => Ok(Event::Key(KeyEvent {
      code: KeyCode::Esc,
      modifiers: KeyModifiers::NONE,
      kind,
      state,
    })),
    _ => Ok(result?),
  }
}

#[cfg(all(feature = "cli", not(unix)))]
fn read_unless_terminal_closed(read: impl FnOnce() -> Result<Event, TerminalReadError>) -> Result<Event, TerminalReadError> {
  read()
}

/// Reads on another thread in order to error when the terminal is closed.
///
/// Crossterm ignores the end of the input and errors reading it, so its read
/// never returns and uses all of a core once the terminal is closed. Usually
/// SIGHUP ends the process then, but that can be ignored (ex. `nohup`) or not
/// be sent because it's not the process' controlling terminal.
#[cfg(all(feature = "cli", unix))]
fn read_unless_terminal_closed(read: impl FnOnce() -> Result<Event, TerminalReadError> + Send + 'static) -> Result<Event, TerminalReadError> {
  use std::os::fd::AsFd;

  let stdin = io::stdin();
  if stdin.is_terminal() {
    unix::read_unless_closed(stdin.as_fd(), read)
  } else {
    // this is what crossterm reads from in this case
    #[allow(clippy::disallowed_methods)]
    let tty = std::fs::File::open("/dev/tty")?;
    unix::read_unless_closed(tty.as_fd(), read)
  }
}

#[cfg(all(feature = "cli", unix))]
mod unix {
  use std::io;
  use std::io::Write;
  use std::os::fd::AsRawFd;
  use std::os::fd::BorrowedFd;

  use super::TerminalReadError;

  /// Runs the read on another thread, which is abandoned when the terminal is
  /// closed before it's done because there's no way to interrupt it.
  pub fn read_unless_closed<T: Send + 'static>(
    terminal: BorrowedFd,
    read: impl FnOnce() -> Result<T, TerminalReadError> + Send + 'static,
  ) -> Result<T, TerminalReadError> {
    // don't start a read that would never finish
    if is_closed(poll(&mut [poll_fd(terminal.as_raw_fd(), libc::POLLHUP)], 0)?[0]) {
      return Err(TerminalReadError::Closed);
    }

    let (done_reader, mut done_writer) = io::pipe()?;
    let thread = std::thread::Builder::new().spawn(move || {
      let result = read();
      // not left to dropping the writer because a process started at the same
      // time could have inherited it on platforms that can't prevent that
      let _ = done_writer.write_all(&[0]);
      result
    })?;
    let mut fds = [poll_fd(done_reader.as_raw_fd(), libc::POLLIN), poll_fd(terminal.as_raw_fd(), libc::POLLHUP)];
    loop {
      let [done, terminal] = poll(&mut fds, -1)?;
      if done != 0 {
        return thread.join().map_err(|_| TerminalReadError::Panicked)?;
      }
      if is_closed(terminal) {
        return Err(TerminalReadError::Closed);
      }
      if terminal != 0 {
        // some platforms can't poll a terminal device (ex. /dev/tty on macOS),
        // so stop watching it, which a negative file descriptor does
        fds[1].fd = -1;
      }
    }
  }

  fn is_closed(events: libc::c_short) -> bool {
    events & (libc::POLLHUP | libc::POLLERR) != 0
  }

  fn poll_fd(fd: libc::c_int, events: libc::c_short) -> libc::pollfd {
    libc::pollfd { fd, events, revents: 0 }
  }

  /// Gets what happened to each of the file descriptors. Ask for `POLLHUP` even
  /// though POSIX says it's always included, because macOS doesn't watch a file
  /// descriptor that nothing is asked for of.
  fn poll<const N: usize>(fds: &mut [libc::pollfd; N], timeout_ms: libc::c_int) -> io::Result<[libc::c_short; N]> {
    loop {
      // SAFETY: the pointer and length are of an array that outlives the call
      let result = unsafe { libc::poll(fds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) };
      if result >= 0 {
        return Ok(fds.map(|fd| fd.revents));
      }
      let err = io::Error::last_os_error();
      // ex. the terminal was resized
      if err.kind() != io::ErrorKind::Interrupted {
        return Err(err);
      }
    }
  }

  #[cfg(test)]
  mod test {
    use std::os::fd::AsFd;
    use std::os::fd::FromRawFd;
    use std::os::fd::OwnedFd;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn returns_what_was_read() {
      let (_controller, terminal) = open_terminal();
      assert_eq!(read_unless_closed(terminal.as_fd(), || Ok(1)).unwrap(), 1);
      let result = read_unless_closed::<()>(terminal.as_fd(), || Err(io::Error::other("failed").into()));
      assert_eq!(result.unwrap_err().to_string(), "failed");
    }

    #[test]
    fn errors_when_closed_while_reading() {
      let (controller, terminal) = open_terminal();
      let (started_sender, started_receiver) = mpsc::channel();
      let close_thread = std::thread::spawn(move || {
        started_receiver.recv().unwrap();
        // give it time to start waiting
        std::thread::sleep(Duration::from_millis(50));
        drop(controller);
      });
      // like crossterm, this never returns
      let (_sender, receiver) = mpsc::channel::<()>();
      let (result_sender, result_receiver) = mpsc::channel();
      std::thread::spawn(move || {
        let result = read_unless_closed(terminal.as_fd(), move || {
          started_sender.send(()).unwrap();
          receiver.recv().map_err(|err| io::Error::other(err).into())
        });
        result_sender.send(result).unwrap();
      });
      // fail instead of hanging when it doesn't notice
      let result = result_receiver.recv_timeout(Duration::from_secs(30)).unwrap();
      assert_eq!(result.unwrap_err().to_string(), "The terminal was closed.");
      close_thread.join().unwrap();
    }

    #[test]
    fn does_not_read_when_already_closed() {
      let (controller, terminal) = open_terminal();
      drop(controller);
      let result = read_unless_closed::<()>(terminal.as_fd(), || unreachable!());
      assert_eq!(result.unwrap_err().to_string(), "The terminal was closed.");
    }

    fn open_terminal() -> (OwnedFd, OwnedFd) {
      let mut controller = -1;
      let mut terminal = -1;
      // SAFETY: the out pointers are valid and the other arguments may be null
      let result = unsafe { libc::openpty(&mut controller, &mut terminal, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
      assert_eq!(result, 0, "{}", io::Error::last_os_error());
      for fd in [controller, terminal] {
        // SAFETY: the file descriptor is open. This prevents processes other
        // tests start from keeping the terminal open
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
      }
      // SAFETY: nothing else owns these
      unsafe { (OwnedFd::from_raw_fd(controller), OwnedFd::from_raw_fd(terminal)) }
    }
  }
}

/// Where the terminal's events are read from, which tests provide their own of.
#[cfg(feature = "cli")]
trait TerminalEvents {
  /// Waits for the next event.
  fn read(&mut self) -> io::Result<Event>;
  /// Whether there's an event to read before the time is up.
  fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
}

#[cfg(feature = "cli")]
struct CrosstermEvents;

#[cfg(feature = "cli")]
impl TerminalEvents for CrosstermEvents {
  fn read(&mut self) -> io::Result<Event> {
    read()
  }

  fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
    poll(timeout)
  }
}

#[cfg(feature = "cli")]
fn read_key_press_or_resize(events: &mut impl TerminalEvents) -> Result<Event, TerminalReadError> {
  loop {
    match events.read()? {
      Event::Key(e) if e.kind == KeyEventKind::Press => return Ok(Event::Key(e)),
      event @ Event::Resize(..) => return read_until_resize_settles(events, event),
      _ => {}
    }
  }
}

#[cfg(feature = "cli")]
fn read_until_resize_settles(events: &mut impl TerminalEvents, mut resize_event: Event) -> Result<Event, TerminalReadError> {
  while events.poll(RESIZE_SETTLE_TIME)? {
    match events.read()? {
      // handling the key draws for the new size anyway
      Event::Key(e) if e.kind == KeyEventKind::Press => return Ok(Event::Key(e)),
      event @ Event::Resize(..) => resize_event = event,
      _ => {}
    }
  }
  Ok(resize_event)
}

#[cfg(all(test, feature = "cli"))]
mod test {
  use std::collections::VecDeque;

  use pretty_assertions::assert_eq;

  use super::*;

  /// Events that each arrive some time after the one before them.
  struct TestEvents {
    events: VecDeque<(Duration, io::Result<Event>)>,
    /// How long was waited on events in total.
    waited: Duration,
  }

  impl TestEvents {
    fn new(events: Vec<(u64, io::Result<Event>)>) -> Self {
      TestEvents {
        events: events.into_iter().map(|(delay, event)| (Duration::from_millis(delay), event)).collect(),
        waited: Duration::ZERO,
      }
    }
  }

  impl TerminalEvents for TestEvents {
    fn read(&mut self) -> io::Result<Event> {
      let (delay, event) = self.events.pop_front().expect("nothing was left to read");
      self.waited += delay;
      event
    }

    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
      match self.events.front_mut() {
        Some((delay, _)) if *delay <= timeout => Ok(true),
        Some((delay, _)) => {
          // it arrives that much sooner the next time it's waited on
          *delay -= timeout;
          self.waited += timeout;
          Ok(false)
        }
        None => {
          self.waited += timeout;
          Ok(false)
        }
      }
    }
  }

  fn key(code: KeyCode, kind: KeyEventKind) -> io::Result<Event> {
    Ok(Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind)))
  }

  fn press(code: KeyCode) -> io::Result<Event> {
    key(code, KeyEventKind::Press)
  }

  fn resize(cols: u16, rows: u16) -> io::Result<Event> {
    Ok(Event::Resize(cols, rows))
  }

  #[test]
  fn reads_the_next_key_press() {
    let mut events = TestEvents::new(vec![
      // only a key going down counts, which is all some terminals report
      (0, key(KeyCode::Char('a'), KeyEventKind::Release)),
      (0, Ok(Event::FocusGained)),
      (0, press(KeyCode::Char('b'))),
      (0, press(KeyCode::Char('c'))),
    ]);
    assert_eq!(read_key_press_or_resize(&mut events).unwrap(), press(KeyCode::Char('b')).unwrap());
    assert_eq!(events.events.len(), 1);
    assert_eq!(events.waited, Duration::ZERO);
  }

  #[test]
  fn reports_a_resize_once_the_size_stops_changing() {
    let settle_time = RESIZE_SETTLE_TIME.as_millis() as u64;
    let mut events = TestEvents::new(vec![
      (0, resize(80, 24)),
      (10, resize(79, 24)),
      // just in time to still be the same resize
      (settle_time, resize(78, 24)),
      // not something that says the size is still changing
      (10, key(KeyCode::Char('a'), KeyEventKind::Release)),
      // too late, so it's a resize of its own
      (settle_time + 1, resize(60, 24)),
      (500, press(KeyCode::Enter)),
    ]);
    assert_eq!(read_key_press_or_resize(&mut events).unwrap(), Event::Resize(78, 24));
    // it waited for the size to settle after the last of them
    assert_eq!(events.waited, Duration::from_millis(10 + settle_time + 10 + settle_time));
    assert_eq!(events.events.len(), 2);

    // which isn't held up by the key that's pressed long after it
    assert_eq!(read_key_press_or_resize(&mut events).unwrap(), Event::Resize(60, 24));
    assert_eq!(events.events.len(), 1);
    assert_eq!(read_key_press_or_resize(&mut events).unwrap(), press(KeyCode::Enter).unwrap());
  }

  #[test]
  fn reads_a_key_pressed_while_the_size_is_changing_right_away() {
    let mut events = TestEvents::new(vec![(0, resize(80, 24)), (10, press(KeyCode::Down)), (0, resize(70, 24))]);
    assert_eq!(read_key_press_or_resize(&mut events).unwrap(), press(KeyCode::Down).unwrap());
    assert_eq!(events.waited, Duration::from_millis(10));
    assert_eq!(events.events.len(), 1);
  }

  #[test]
  fn fails_when_the_terminal_can_not_be_read() {
    let mut events = TestEvents::new(vec![(0, Err(io::Error::other("closed")))]);
    assert_eq!(read_key_press_or_resize(&mut events).unwrap_err().to_string(), "closed");
    let mut events = TestEvents::new(vec![(0, resize(80, 24)), (0, Err(io::Error::other("closed")))]);
    assert_eq!(read_key_press_or_resize(&mut events).unwrap_err().to_string(), "closed");
  }
}

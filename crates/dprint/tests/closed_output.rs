// runs the built dprint binary with an output that can't be written to. this
// can't be a unit test because it's about the process's output and exit code.
#![allow(clippy::disallowed_methods)] // standalone test binary; no Environment available

use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

// generous for a busy machine because the plugin is compiled
const TIMEOUT: Duration = Duration::from_secs(120);
const FILE_COUNT: usize = 20;

#[test]
fn check_fails_quietly_when_stdout_is_closed() {
  let project = Project::new();
  for args in [&["check"][..], &["check", "--list-different"], &["check", "--json"]] {
    let output = project.run(args, closed_pipe(), Stdio::piped());
    assert_output(&output, 20, "");
  }
}

#[test]
fn output_only_command_exits_quietly_when_stdout_is_closed() {
  let project = Project::new();
  for args in [&["output-file-paths"][..], &["output-resolved-config"], &["license"], &["completions", "bash"]] {
    let output = project.run(args, closed_pipe(), Stdio::piped());
    assert_output(&output, 0, "");
  }
}

#[test]
fn fmt_finishes_when_stdout_is_closed() {
  let project = Project::new();
  let output = project.run(&["fmt", "--diff"], closed_pipe(), Stdio::piped());
  assert_output(&output, 0, "");
  project.assert_all_formatted();
}

#[test]
fn ignores_logs_when_stderr_is_closed() {
  let project = Project::new();
  // the debug logs mean stderr is written to throughout
  let output = project.run(&["check", "--list-different", "--log-level", "debug"], Stdio::piped(), closed_pipe());
  assert_eq!(output.status.code(), Some(20));
  assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), FILE_COUNT);

  let output = project.run(&["fmt", "--log-level", "debug"], Stdio::piped(), closed_pipe());
  assert_eq!(output.status.code(), Some(0));
  project.assert_all_formatted();

  // the error is written to stderr outside the logger
  let output = project.run(&["fmt", "no-match-*.txt"], Stdio::piped(), closed_pipe());
  assert_eq!(output.status.code(), Some(14));
}

#[cfg(unix)]
#[test]
fn handles_closed_socket_with_unread_data() {
  let project = Project::new();
  let output = project.run_with_socket_reset(&["check", "--list-different"], Stream::Stdout);
  assert_output(&output, 20, "");

  let output = project.run_with_socket_reset(&["fmt", "--diff"], Stream::Stdout);
  assert_output(&output, 0, "");
  project.assert_all_formatted();

  project.write_files();
  let output = project.run_with_socket_reset(&["fmt", "--log-level", "debug"], Stream::Stderr);
  assert_eq!(output.status.code(), Some(0));
  project.assert_all_formatted();
}

#[cfg(target_os = "linux")]
#[test]
fn fails_when_output_can_not_be_written() {
  const MESSAGE: &str = "Error writing to stdout: No space left on device (os error 28)\n";
  let project = Project::new();
  let output = project.run(&["check", "--list-different"], full_device(), Stdio::piped());
  assert_output(&output, 1, MESSAGE);

  // still finishes the work
  let output = project.run(&["fmt", "--diff"], full_device(), Stdio::piped());
  assert_output(&output, 1, MESSAGE);
  project.assert_all_formatted();

  // exits after its stdin is closed
  let parent_pid = std::process::id().to_string();
  let output = project.run(
    &["editor-service", "--parent-pid", &parent_pid, "--log-level", "debug"],
    Stdio::piped(),
    full_device(),
  );
  assert_eq!(output.status.code(), Some(1));
}

#[cfg(unix)]
enum Stream {
  Stdout,
  Stderr,
}

struct Project {
  _temp_dir: tempfile::TempDir,
  cwd: PathBuf,
  cache_dir: PathBuf,
}

impl Project {
  fn new() -> Self {
    let temp_dir = tempfile::tempdir().unwrap();
    let cwd = temp_dir.path().join("cwd");
    let cache_dir = temp_dir.path().join("cache");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    let plugin_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-plugin/test_plugin.wasm");
    std::fs::copy(plugin_path, cwd.join("plugin.wasm")).unwrap();
    std::fs::write(cwd.join("dprint.json"), r#"{ "plugins": ["./plugin.wasm"], "incremental": false }"#).unwrap();
    let project = Project {
      _temp_dir: temp_dir,
      cwd,
      cache_dir,
    };
    project.write_files();
    // set up the plugin now so nothing is logged about it later
    let output = project.run(&["output-file-paths"], Stdio::piped(), Stdio::piped());
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    project
  }

  fn write_files(&self) {
    for i in 0..FILE_COUNT {
      std::fs::write(self.file_path(i), "text").unwrap();
    }
  }

  fn assert_all_formatted(&self) {
    for i in 0..FILE_COUNT {
      assert_eq!(std::fs::read_to_string(self.file_path(i)).unwrap(), "text_formatted");
    }
  }

  fn file_path(&self, index: usize) -> PathBuf {
    self.cwd.join(format!("file{}.txt", index))
  }

  fn run(&self, args: &[&str], stdout: Stdio, stderr: Stdio) -> Output {
    wait_with_output(self.spawn(args, stdout, stderr))
  }

  /// Closes the other end of the socket while the process is blocked writing
  /// to it, which is when the system says the connection was reset instead of
  /// that the pipe is broken.
  #[cfg(unix)]
  fn run_with_socket_reset(&self, args: &[&str], stream: Stream) -> Output {
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    while writer.write(&[b' '; 1024]).is_ok() {}
    while writer.write(b" ").is_ok() {}
    writer.set_nonblocking(false).unwrap();
    let socket = Stdio::from(OwnedFd::from(writer));
    let child = match stream {
      Stream::Stdout => self.spawn(args, socket, Stdio::piped()),
      Stream::Stderr => self.spawn(args, Stdio::piped(), socket),
    };
    // enough to reach the write, but this can only make the test miss the
    // reset and not fail when it's not
    std::thread::sleep(Duration::from_secs(3));
    drop(reader);
    wait_with_output(child)
  }

  fn spawn(&self, args: &[&str], stdout: Stdio, stderr: Stdio) -> Child {
    Command::new(env!("CARGO_BIN_EXE_dprint"))
      .args(args)
      .current_dir(&self.cwd)
      .env("DPRINT_CACHE_DIR", &self.cache_dir)
      .stdin(Stdio::null())
      .stdout(stdout)
      .stderr(stderr)
      .spawn()
      .unwrap()
  }
}

/// Waits for the process, which only outputs a little to what's captured.
fn wait_with_output(mut child: Child) -> Output {
  let deadline = Instant::now() + TIMEOUT;
  while child.try_wait().unwrap().is_none() {
    if Instant::now() >= deadline {
      let _ = child.kill();
      panic!("the process was still running after {}s", TIMEOUT.as_secs());
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  child.wait_with_output().unwrap()
}

#[track_caller]
fn assert_output(output: &Output, exit_code: i32, stderr: &str) {
  assert_eq!(String::from_utf8_lossy(&output.stderr), stderr);
  assert_eq!(output.status.code(), Some(exit_code));
}

/// A pipe that's closed from the start so that every write fails.
fn closed_pipe() -> Stdio {
  let (_reader, writer) = std::io::pipe().unwrap();
  Stdio::from(writer)
}

#[cfg(target_os = "linux")]
fn full_device() -> Stdio {
  Stdio::from(std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap())
}

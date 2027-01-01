// runs the built dprint binary in a git repository. this can't be a unit test
// because git is run in the current directory of the process.
#![allow(clippy::disallowed_methods)] // standalone test binary; no Environment available

use std::path::Path;
use std::process::Command;

// git quotes and escapes the last two by default
const FILE_NAMES: [&str; 3] = ["file.txt", "café.txt", "日本語.txt"];

#[test]
fn formats_staged_files_with_non_ascii_names() {
  let project = Project::new();
  project.run_git(&["add", "."]);
  project.assert_formats("--staged");
}

#[test]
fn formats_dirty_files_with_non_ascii_names() {
  let project = Project::new();
  // untracked
  project.assert_formats("--dirty");
  // staged
  project.write_files();
  project.run_git(&["add", "."]);
  project.assert_formats("--dirty");
  // unstaged
  project.run_git(&["add", "."]);
  project.run_git(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-q", "-m", "test"]);
  project.write_files();
  project.assert_formats("--dirty");
}

struct Project {
  temp_dir: tempfile::TempDir,
}

impl Project {
  fn new() -> Self {
    let project = Project {
      temp_dir: tempfile::tempdir().unwrap(),
    };
    let plugin_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-plugin/test_plugin.wasm");
    std::fs::create_dir(project.cwd()).unwrap();
    std::fs::copy(plugin_path, project.cwd().join("plugin.wasm")).unwrap();
    std::fs::write(project.cwd().join("dprint.json"), r#"{ "plugins": ["./plugin.wasm"] }"#).unwrap();
    project.write_files();
    project.run_git(&["init", "-q"]);
    project
  }

  fn cwd(&self) -> std::path::PathBuf {
    self.temp_dir.path().join("cwd")
  }

  fn write_files(&self) {
    for name in FILE_NAMES {
      std::fs::write(self.cwd().join(name), "text").unwrap();
    }
  }

  fn run_git(&self, args: &[&str]) {
    let output = Command::new("git").args(args).current_dir(self.cwd()).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  }

  #[track_caller]
  fn assert_formats(&self, flag: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_dprint"))
      .args(["fmt", flag])
      .current_dir(self.cwd())
      .env("DPRINT_CACHE_DIR", self.temp_dir.path().join("cache"))
      .output()
      .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    for name in FILE_NAMES {
      assert_eq!(std::fs::read_to_string(self.cwd().join(name)).unwrap(), "text_formatted", "{}", name);
    }
  }
}

use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::environment::Environment;
use crate::utils::FastInsecureHasher;
use crate::utils::has_fast_file_stat;

use super::IncrementalMode;

/// A file that was changed this recently could be changed again without its
/// times changing, because of how precise they are on some file systems and
/// because the time of the last change is only provided in seconds.
const MIN_AGE: Duration = Duration::from_secs(2);

/// Whether to use the stats of files by default, which is only done on macOS.
///
/// Opening a file there takes many times longer than a stat and doesn't scale to
/// many threads. A change to a file's contents always changes its stats as well,
/// because the change time gets updated.
///
/// On Linux, a change to a file's contents also always changes its stats, but
/// opening a file is fast enough that this saves little when nothing changed and
/// makes it slower when nothing is cached.
///
/// IMPORTANT: Don't enable this by default on Windows, even though it would be
/// faster there as well. A changed file could then be considered formatted, which
/// is something to opt in to with `IncrementalMode::Metadata`, because (tried on
/// Windows 11 with both NTFS and ReFS):
///
/// - Writing to a file that's mapped into memory doesn't change its modified time
///   or its change time (the one from `FILE_BASIC_INFO`), not even seconds after
///   the mapping and file were closed. Its size and id stay the same too, so
///   nothing that a stat provides says that the file changed.
/// - The size and modified time in a directory listing, which are there without
///   doing a stat, aren't updated when a file is changed through another hard
///   link, not even once it's closed, or while a file that was written to is
///   still open. This is why the listing isn't used even when opting in.
const USE_FILE_STATS: bool = cfg!(target_os = "macos");

/// Whether the stats of files should be used for this run.
pub fn should_use_file_stats(mode: IncrementalMode, environment: &impl Environment) -> bool {
  match mode {
    IncrementalMode::Disabled | IncrementalMode::Content => false,
    // the files are usually newly created on the CI, and the incremental file's bytes
    // should stay the same there when no file's contents changed in case it's cached
    IncrementalMode::Auto => USE_FILE_STATS && !environment.is_ci(),
    IncrementalMode::Metadata => {
      let can_use = has_fast_file_stat();
      if !can_use {
        // not an error because the configuration file could be shared between systems
        log_debug!(
          environment,
          "Using the content of files for incremental because getting their metadata is not fast on this version of Windows."
        );
      }
      can_use
    }
  }
}

/// The stats of files, which are for knowing that a file wasn't changed without
/// having to open it.
pub struct FileStats<TEnvironment: Environment> {
  environment: TEnvironment,
  start_time: SystemTime,
  /// The stats the files had before they were read this run.
  found_stats: Mutex<HashMap<PathHash, StatHash>>,
}

pub type PathHash = u64;
pub type StatHash = u64;

impl<TEnvironment: Environment> FileStats<TEnvironment> {
  pub fn new(environment: &TEnvironment) -> Self {
    Self {
      start_time: environment.sys_time_now(),
      environment: environment.clone(),
      found_stats: Default::default(),
    }
  }

  /// Remembers the stats a file had before it was read, for when it's later
  /// found to be formatted.
  pub fn set_found(&self, path_hash: PathHash, stat_hash: StatHash) {
    self.found_stats.lock().insert(path_hash, stat_hash);
  }

  /// Takes the stats a file had before it was read.
  pub fn take_found(&self, path_hash: PathHash) -> Option<StatHash> {
    self.found_stats.lock().remove(&path_hash)
  }

  /// Gets the hash of a file's stats, which needs to be done before the file is
  /// read. `None` when the stats can't be trusted to change when the file does.
  pub fn get_stat_hash(&self, path: &Path) -> Option<StatHash> {
    // not trusting the stats on an error means the file gets read, which surfaces
    // the error when it's a problem with the file
    let stat = self.environment.file_stat(path).ok()?;
    if !stat.is_file {
      return None; // what a symlink points at could change
    }
    if self.start_time.duration_since(stat.modified.max(stat.changed)).ok()? < MIN_AGE {
      return None;
    }
    let mut hasher = FastInsecureHasher::default();
    hasher.write_u64(stat.size);
    hasher.write_u128(stat.modified.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos());
    hasher.write_u128(stat.changed.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos());
    // for a file that's replaced by another one
    hasher.write_u128(stat.file_id);
    hasher.write_u64(stat.device_id);
    Some(hasher.finish())
  }
}

// these use the real file system because what it does is what's relied on
#[cfg(test)]
mod test {
  use std::io::Write;

  use super::*;
  use crate::environment::RealEnvironment;
  use crate::environment::RealEnvironmentOptions;
  use crate::utils::LogLevel;

  #[test]
  fn sees_changes_to_a_file() {
    if !has_fast_file_stat() {
      return;
    }
    type Action = fn(&Path) -> Option<std::fs::File>;
    fn set_old_time(path: &Path) {
      let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
      std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }
    let actions: Vec<(&str, bool, Action)> = vec![
      ("nothing", false, |_| None),
      ("read", false, |path| {
        std::fs::read(path).unwrap();
        None
      }),
      ("same size and time set back", true, |path| {
        std::fs::write(path, "ORIGINAL").unwrap();
        set_old_time(path);
        None
      }),
      ("replaced", true, |path| {
        let other_path = path.with_extension("other");
        std::fs::write(&other_path, "ORIGINAL").unwrap();
        set_old_time(&other_path);
        std::fs::rename(&other_path, path).unwrap();
        None
      }),
      ("hard link", true, |path| {
        let link_path = path.with_extension("link");
        std::fs::hard_link(path, &link_path).unwrap();
        std::fs::write(&link_path, "ORIGINAL").unwrap();
        std::fs::remove_file(&link_path).unwrap();
        set_old_time(path);
        None
      }),
      ("still open", true, |path| {
        let mut file = std::fs::File::options().write(true).open(path).unwrap();
        file.write_all(b"ORIGINAL").unwrap();
        Some(file)
      }),
      ("removed", true, |path| {
        std::fs::remove_file(path).unwrap();
        None
      }),
      #[cfg(unix)]
      ("changed to a symlink", true, |path| {
        let target_path = path.with_extension("target");
        std::fs::rename(path, &target_path).unwrap();
        std::os::unix::fs::symlink(&target_path, path).unwrap();
        None
      }),
    ];
    let temp_dir = tempfile::tempdir().unwrap();
    let paths = (0..actions.len()).map(|i| temp_dir.path().join(format!("{i}.txt"))).collect::<Vec<_>>();
    for path in &paths {
      std::fs::write(path, "original").unwrap();
      set_old_time(path);
    }
    // wait for the files to be trusted
    std::thread::sleep(MIN_AGE + Duration::from_millis(1_100));
    let stats = new_stats();
    for (path, (name, is_change, action)) in paths.iter().zip(actions) {
      let before = stats.get_stat_hash(path);
      assert!(before.is_some(), "{name}");
      let _open_file = action(path);
      // a run that's long enough after for the file to be trusted again
      let mut later_stats = new_stats();
      later_stats.start_time += Duration::from_secs(100);
      assert_eq!(later_stats.get_stat_hash(path) != before, is_change, "{name}");
      // a new run doesn't trust what was just changed
      if is_change {
        assert_eq!(new_stats().get_stat_hash(path), None, "{name}");
      }
    }
  }

  #[test]
  fn does_not_trust_recently_changed_files() {
    if !has_fast_file_stat() {
      return;
    }
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("file.txt");
    std::fs::write(&path, "text").unwrap();
    let mut stats = new_stats();
    assert_eq!(stats.get_stat_hash(&path), None);
    stats.start_time += MIN_AGE + Duration::from_secs(1);
    assert!(stats.get_stat_hash(&path).is_some());
    // in the future
    stats.start_time -= Duration::from_secs(1_000);
    assert_eq!(stats.get_stat_hash(&path), None);
  }

  #[cfg(unix)]
  #[test]
  fn does_not_trust_symlinks() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("file.txt");
    let link_path = temp_dir.path().join("link.txt");
    std::fs::write(&path, "text").unwrap();
    std::os::unix::fs::symlink(&path, &link_path).unwrap();
    let mut stats = new_stats();
    stats.start_time += Duration::from_secs(100);
    assert!(stats.get_stat_hash(&path).is_some());
    assert_eq!(stats.get_stat_hash(&link_path), None);
    assert_eq!(stats.get_stat_hash(temp_dir.path()), None);
  }

  #[test]
  fn stat_hash_is_same_after_moving_directory() {
    if !has_fast_file_stat() {
      return;
    }
    let temp_dir = tempfile::tempdir().unwrap();
    let dirs = ["a", "b"].map(|name| temp_dir.path().join(name));
    let mut stats = new_stats();
    stats.start_time += Duration::from_secs(100);
    std::fs::create_dir(&dirs[0]).unwrap();
    std::fs::write(dirs[0].join("file"), "text").unwrap();
    let stat_hash = stats.get_stat_hash(&dirs[0].join("file"));
    assert!(stat_hash.is_some());

    std::fs::rename(&dirs[0], &dirs[1]).unwrap();
    assert_eq!(stats.get_stat_hash(&dirs[1].join("file")), stat_hash);

    // a copy has the same relative path, but isn't the same file
    std::fs::create_dir(&dirs[0]).unwrap();
    std::fs::copy(dirs[1].join("file"), dirs[0].join("file")).unwrap();
    assert_ne!(stats.get_stat_hash(&dirs[0].join("file")), stat_hash);
  }

  fn new_stats() -> FileStats<RealEnvironment> {
    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
      ..Default::default()
    })
    .unwrap();
    FileStats {
      start_time: SystemTime::now(),
      environment,
      found_stats: Default::default(),
    }
  }
}

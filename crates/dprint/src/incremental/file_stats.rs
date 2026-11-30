use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::environment::Environment;
use crate::utils::FastInsecureHasher;
use crate::utils::get_bytes_hash;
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

/// The stats of files and the hash of the contents they had, which is for
/// knowing a file's hash without having to open it.
pub struct FileStats<TEnvironment: Environment> {
  environment: TEnvironment,
  base_path: PathBuf,
  start_time: SystemTime,
  read_entries: FileStatEntries,
  /// The stats the files had before they were read this run.
  found_stats: Mutex<HashMap<PathHash, StatHash>>,
  write_entries: Mutex<FileStatEntries>,
}

pub type FileStatEntries = HashMap<PathHash, FileStatEntry>;
type PathHash = u64;
type StatHash = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStatEntry {
  pub stat_hash: StatHash,
  pub content_hash: u64,
}

/// What was found for a file.
pub struct FoundFile {
  path_hash: PathHash,
  /// `None` when the stats can't be trusted to change when the file does.
  stat_hash: Option<StatHash>,
  /// The hash of the file's contents when it's not changed since it was stored.
  pub content_hash: Option<u64>,
}

impl<TEnvironment: Environment> FileStats<TEnvironment> {
  pub fn new(base_path: PathBuf, read_entries: FileStatEntries, environment: &TEnvironment) -> Self {
    Self {
      base_path,
      start_time: environment.sys_time_now(),
      environment: environment.clone(),
      read_entries,
      found_stats: Default::default(),
      write_entries: Default::default(),
    }
  }

  /// Stats a file, which needs to be done before the file is read.
  pub fn find(&self, path: &Path) -> FoundFile {
    let path_hash = self.get_path_hash(path);
    let stat_hash = self.get_stat_hash(path);
    FoundFile {
      path_hash,
      stat_hash,
      content_hash: self
        .read_entries
        .get(&path_hash)
        .filter(|entry| Some(entry.stat_hash) == stat_hash)
        .map(|entry| entry.content_hash),
    }
  }

  /// Remembers what was found for a file, which is kept as-is when it has a content hash.
  pub fn add_found(&self, file: FoundFile) {
    let Some(stat_hash) = file.stat_hash else {
      return;
    };
    match file.content_hash {
      Some(content_hash) => {
        let entry = FileStatEntry { stat_hash, content_hash };
        self.write_entries.lock().insert(file.path_hash, entry);
      }
      None => {
        self.found_stats.lock().insert(file.path_hash, stat_hash);
      }
    }
  }

  /// Stores the hash of the contents that were read for a file.
  pub fn set_content_hash(&self, path: &Path, content_hash: u64) {
    let path_hash = self.get_path_hash(path);
    let stat_hash = self.found_stats.lock().remove(&path_hash);
    if let Some(stat_hash) = stat_hash {
      self.write_entries.lock().insert(path_hash, FileStatEntry { stat_hash, content_hash });
    }
  }

  /// Gets the entries to store, where a partial run keeps the ones it didn't see.
  pub fn entries(&self, is_partial_run: bool) -> FileStatEntries {
    let mut entries = self.write_entries.lock().clone();
    if is_partial_run {
      for (path_hash, entry) in &self.read_entries {
        entries.entry(*path_hash).or_insert(*entry);
      }
    }
    entries
  }

  fn get_stat_hash(&self, path: &Path) -> Option<StatHash> {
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

  fn get_path_hash(&self, path: &Path) -> PathHash {
    // relative so that the stats are still found after the directory is moved, which
    // keeps the stats of the files and could move the incremental file along with it
    let path = path.strip_prefix(&self.base_path).unwrap_or(path);
    get_bytes_hash(path.as_os_str().as_encoded_bytes())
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
  fn keeps_entries() {
    if !has_fast_file_stat() {
      return;
    }
    let temp_dir = tempfile::tempdir().unwrap();
    let paths = ["a", "b", "c"].map(|name| temp_dir.path().join(name));
    for path in &paths {
      std::fs::write(path, "text").unwrap();
    }
    let new_stats = |entries: FileStatEntries| {
      let mut stats = new_stats();
      stats.start_time += Duration::from_secs(100);
      stats.read_entries = entries;
      stats
    };
    let find_hashes = |entries: &FileStatEntries| {
      let stats = new_stats(entries.clone());
      paths.iter().map(|path| stats.find(path).content_hash).collect::<Vec<_>>()
    };
    let add_all = |stats: &FileStats<RealEnvironment>, paths: &[PathBuf]| paths.iter().for_each(|path| stats.add_found(stats.find(path)));

    let stats = new_stats(Default::default());
    stats.set_content_hash(&paths[0], 5); // the stats from before reading it aren't known
    add_all(&stats, &paths);
    stats.set_content_hash(&paths[1], 1);
    stats.set_content_hash(&paths[2], 2);
    let entries = stats.entries(false);
    assert_eq!(find_hashes(&entries), vec![None, Some(1), Some(2)]);

    // partial run
    let stats = new_stats(entries);
    add_all(&stats, &paths[..1]);
    stats.set_content_hash(&paths[0], 3);
    let entries = stats.entries(true);
    assert_eq!(find_hashes(&entries), vec![Some(3), Some(1), Some(2)]);

    // a full run only keeps what it saw
    let stats = new_stats(entries);
    add_all(&stats, &paths[1..]);
    assert_eq!(find_hashes(&stats.entries(false)), vec![None, Some(1), Some(2)]);
  }

  #[test]
  fn finds_entries_after_moving_directory() {
    if !has_fast_file_stat() {
      return;
    }
    let temp_dir = tempfile::tempdir().unwrap();
    let dirs = ["a", "b"].map(|name| temp_dir.path().join(name));
    let new_stats = |dir: &Path, entries: FileStatEntries| {
      let mut stats = new_stats();
      stats.start_time += Duration::from_secs(100);
      stats.base_path = dir.to_path_buf();
      stats.read_entries = entries;
      stats
    };
    std::fs::create_dir(&dirs[0]).unwrap();
    std::fs::write(dirs[0].join("file"), "text").unwrap();
    let stats = new_stats(&dirs[0], Default::default());
    stats.add_found(stats.find(&dirs[0].join("file")));
    stats.set_content_hash(&dirs[0].join("file"), 1);

    std::fs::rename(&dirs[0], &dirs[1]).unwrap();
    let stats = new_stats(&dirs[1], stats.entries(false));
    assert_eq!(stats.find(&dirs[1].join("file")).content_hash, Some(1));

    // a copy has the same relative path, but isn't the same file
    std::fs::create_dir(&dirs[0]).unwrap();
    std::fs::copy(dirs[1].join("file"), dirs[0].join("file")).unwrap();
    let stats = new_stats(&dirs[0], stats.read_entries);
    assert_eq!(stats.find(&dirs[0].join("file")).content_hash, None);
  }

  fn new_stats() -> FileStats<RealEnvironment> {
    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
    })
    .unwrap();
    FileStats {
      base_path: PathBuf::from("/"),
      read_entries: Default::default(),
      start_time: SystemTime::now(),
      environment,
      found_stats: Default::default(),
      write_entries: Default::default(),
    }
  }
}

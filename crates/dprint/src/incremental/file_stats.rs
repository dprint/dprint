use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use parking_lot::Mutex;
use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::utils::FastInsecureHasher;
use crate::utils::get_bytes_hash;

/// The version of the file's format, which is included in its path.
const FILE_STATS_VERSION: u32 = 1;

const ENTRY_SIZE: usize = 3 * std::mem::size_of::<u64>();

/// A file that was changed this recently could be changed again without its
/// times changing, because of how precise they are on some file systems and
/// because the time of the last change is only provided in seconds.
const MIN_AGE: Duration = Duration::from_secs(2);

/// Whether to use the stats of files, which is only done on macOS.
///
/// Opening a file there takes many times longer than a stat and doesn't scale to
/// many threads. A change to a file's contents always changes its stats as well,
/// because the change time gets updated.
///
/// On Linux, a change to a file's contents also always changes its stats, but
/// opening a file is fast enough that this saves little when nothing changed and
/// makes it slower when nothing is cached.
///
/// IMPORTANT: Don't enable this on Windows, even though it would be faster there
/// as well. A changed file could then be considered formatted, because (tried on
/// Windows 11 with both NTFS and ReFS):
///
/// - Writing to a file that's mapped into memory doesn't change its modified time
///   or its change time (the one from `FILE_BASIC_INFO`), not even seconds after
///   the mapping and file were closed. Its size and id stay the same too, so
///   nothing that a stat provides says that the file changed.
/// - The size and modified time in a directory listing, which are there without
///   doing a stat, aren't updated when a file is changed through another hard
///   link, not even once it's closed, or while a file that was written to is
///   still open.
const USE_FILE_STATS: bool = cfg!(target_os = "macos");

/// The stats of files and the hash of the contents they had, which is for
/// knowing a file's hash without having to open it.
///
/// This is stored separately from the incremental file because it's only useful
/// on the same machine, and the incremental file's bytes should stay the same
/// when no file changed.
pub struct FileStats<TEnvironment: Environment> {
  file_path: PathBuf,
  environment: TEnvironment,
  start_time: SystemTime,
  read_entries: HashMap<PathHash, Entry>,
  /// The stats the files had before they were read this run.
  found_stats: Mutex<HashMap<PathHash, StatHash>>,
  write_entries: Mutex<HashMap<PathHash, Entry>>,
}

type PathHash = u64;
type StatHash = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
  stat_hash: StatHash,
  content_hash: u64,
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
  /// Reads the stats for an incremental file. `None` is for when they're not used.
  pub fn maybe_read(incremental_file_path: &CanonicalizedPathBuf, environment: &TEnvironment) -> Option<Self> {
    // the files are usually newly created on the CI, and the cache directory might
    // be stored, which shouldn't be done again because of this when no file changed
    if !USE_FILE_STATS || environment.is_ci() {
      return None;
    }
    let file_path = environment.get_cache_dir().join("incremental-stats").join(format!(
      "{}-v{}",
      get_bytes_hash(incremental_file_path.as_ref().as_os_str().as_encoded_bytes()),
      FILE_STATS_VERSION
    ));
    let read_entries = match environment.read_file_bytes(&file_path) {
      Ok(bytes) => entries_from_bytes(&bytes),
      Err(_) => Default::default(),
    };
    Some(Self {
      file_path,
      start_time: environment.sys_time_now(),
      environment: environment.clone(),
      read_entries,
      found_stats: Default::default(),
      write_entries: Default::default(),
    })
  }

  /// Stats a file, which needs to be done before the file is read.
  pub fn find(&self, path: &Path) -> FoundFile {
    let path_hash = get_path_hash(path);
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

  /// Remembers what was found for the files. The ones with a content hash are kept as-is.
  pub fn add_found(&self, files: Vec<FoundFile>) {
    let mut found_stats = self.found_stats.lock();
    let mut write_entries = self.write_entries.lock();
    for file in files {
      let Some(stat_hash) = file.stat_hash else {
        continue;
      };
      match file.content_hash {
        Some(content_hash) => {
          write_entries.insert(file.path_hash, Entry { stat_hash, content_hash });
        }
        None => {
          found_stats.insert(file.path_hash, stat_hash);
        }
      }
    }
  }

  /// Stores the hash of the contents that were read for a file.
  pub fn set_content_hash(&self, path: &Path, content_hash: u64) {
    let path_hash = get_path_hash(path);
    let stat_hash = self.found_stats.lock().remove(&path_hash);
    if let Some(stat_hash) = stat_hash {
      self.write_entries.lock().insert(path_hash, Entry { stat_hash, content_hash });
    }
  }

  pub fn write(&self, is_partial_run: bool) {
    let mut entries = self.write_entries.lock().clone();
    if is_partial_run {
      for (path_hash, entry) in &self.read_entries {
        entries.entry(*path_hash).or_insert(*entry);
      }
    }
    if entries == self.read_entries {
      return;
    }
    let result = match self.file_path.parent() {
      Some(dir_path) => self.environment.mk_dir_all(dir_path),
      None => Ok(()),
    };
    let result = result.and_then(|()| self.environment.atomic_write_file_bytes(&self.file_path, &entries_to_bytes(&entries)));
    // this only makes the next run faster
    if let Err(err) = result {
      log_debug!(self.environment, "Error saving file stats {}: {:#}", self.file_path.display(), err);
    }
  }

  fn get_stat_hash(&self, path: &Path) -> Option<StatHash> {
    let metadata = self.environment.fs_symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
      return None; // what a symlink points at could change
    }
    let modified = metadata.modified().ok()?;
    // unlike the modified time, this can't be set to a previous time
    let changed = metadata.changed().ok()?;
    if self.start_time.duration_since(modified.max(changed)).ok()? < MIN_AGE {
      return None;
    }
    let mut hasher = FastInsecureHasher::default();
    hasher.write_u64(metadata.len());
    hasher.write_u128(modified.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos());
    hasher.write_u128(changed.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos());
    // for a file that's replaced by another one
    hasher.write_u64(metadata.ino().unwrap_or(0));
    hasher.write_u64(metadata.dev().unwrap_or(0));
    Some(hasher.finish())
  }
}

fn get_path_hash(path: &Path) -> PathHash {
  get_bytes_hash(path.as_os_str().as_encoded_bytes())
}

fn entries_to_bytes(entries: &HashMap<PathHash, Entry>) -> Vec<u8> {
  let mut bytes = Vec::with_capacity(entries.len() * ENTRY_SIZE);
  for (path_hash, entry) in entries {
    for value in [*path_hash, entry.stat_hash, entry.content_hash] {
      bytes.extend_from_slice(&value.to_le_bytes());
    }
  }
  bytes
}

fn entries_from_bytes(bytes: &[u8]) -> HashMap<PathHash, Entry> {
  if !bytes.len().is_multiple_of(ENTRY_SIZE) {
    return Default::default();
  }
  let read_u64 = |bytes: &[u8]| u64::from_le_bytes(bytes.try_into().unwrap());
  bytes
    .chunks_exact(ENTRY_SIZE)
    .map(|chunk| {
      let entry = Entry {
        stat_hash: read_u64(&chunk[8..16]),
        content_hash: read_u64(&chunk[16..]),
      };
      (read_u64(&chunk[..8]), entry)
    })
    .collect()
}

// these use the real file system because what it does is what's relied on
#[cfg(all(test, unix))]
mod test {
  use std::io::Write;

  use super::*;
  use crate::environment::RealEnvironment;
  use crate::environment::RealEnvironmentOptions;
  use crate::utils::LogLevel;

  #[test]
  fn sees_changes_to_a_file() {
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
    let stats = new_stats(temp_dir.path());
    for (path, (name, is_change, action)) in paths.iter().zip(actions) {
      let before = stats.get_stat_hash(path);
      assert!(before.is_some(), "{name}");
      let _open_file = action(path);
      // a run that's long enough after for the file to be trusted again
      let mut later_stats = new_stats(temp_dir.path());
      later_stats.start_time += Duration::from_secs(100);
      assert_eq!(later_stats.get_stat_hash(path) != before, is_change, "{name}");
      // a new run doesn't trust what was just changed
      if is_change {
        assert_eq!(new_stats(temp_dir.path()).get_stat_hash(path), None, "{name}");
      }
    }
  }

  #[test]
  fn does_not_trust_recently_changed_files() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("file.txt");
    std::fs::write(&path, "text").unwrap();
    let mut stats = new_stats(temp_dir.path());
    assert_eq!(stats.get_stat_hash(&path), None);
    stats.start_time += MIN_AGE + Duration::from_secs(1);
    assert!(stats.get_stat_hash(&path).is_some());
    // in the future
    stats.start_time -= Duration::from_secs(1_000);
    assert_eq!(stats.get_stat_hash(&path), None);
  }

  #[test]
  fn does_not_trust_symlinks() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("file.txt");
    let link_path = temp_dir.path().join("link.txt");
    std::fs::write(&path, "text").unwrap();
    std::os::unix::fs::symlink(&path, &link_path).unwrap();
    let mut stats = new_stats(temp_dir.path());
    stats.start_time += Duration::from_secs(100);
    assert!(stats.get_stat_hash(&path).is_some());
    assert_eq!(stats.get_stat_hash(&link_path), None);
    assert_eq!(stats.get_stat_hash(temp_dir.path()), None);
  }

  #[test]
  fn stores_entries() {
    let temp_dir = tempfile::tempdir().unwrap();
    let paths = ["a", "b", "c"].map(|name| temp_dir.path().join(name));
    for path in &paths {
      std::fs::write(path, "text").unwrap();
    }
    let new_stats = || {
      let mut stats = new_stats(temp_dir.path());
      stats.start_time += Duration::from_secs(100);
      stats
    };
    let find_hashes = |stats: &FileStats<RealEnvironment>| paths.iter().map(|path| stats.find(path).content_hash).collect::<Vec<_>>();
    let add_all = |stats: &FileStats<RealEnvironment>, paths: &[PathBuf]| stats.add_found(paths.iter().map(|path| stats.find(path)).collect());

    let stats = new_stats();
    assert_eq!(find_hashes(&stats), vec![None, None, None]);
    stats.set_content_hash(&paths[0], 5); // the stats from before reading it aren't known
    add_all(&stats, &paths);
    stats.set_content_hash(&paths[1], 1);
    stats.set_content_hash(&paths[2], 2);
    stats.write(false);
    assert_eq!(find_hashes(&new_stats()), vec![None, Some(1), Some(2)]);

    // partial run
    let stats = new_stats();
    add_all(&stats, &paths[..1]);
    stats.set_content_hash(&paths[0], 3);
    stats.write(true);
    assert_eq!(find_hashes(&new_stats()), vec![Some(3), Some(1), Some(2)]);

    // a full run only keeps what it saw
    let stats = new_stats();
    add_all(&stats, &paths[1..]);
    stats.write(false);
    let stats = new_stats();
    assert_eq!(find_hashes(&stats), vec![None, Some(1), Some(2)]);

    // corrupt
    std::fs::write(&stats.file_path, "corrupt").unwrap();
    assert_eq!(find_hashes(&new_stats()), vec![None, None, None]);
  }

  fn new_stats(dir_path: &Path) -> FileStats<RealEnvironment> {
    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
    })
    .unwrap();
    let file_path = dir_path.join("stats");
    FileStats {
      read_entries: std::fs::read(&file_path).map(|bytes| entries_from_bytes(&bytes)).unwrap_or_default(),
      file_path,
      start_time: SystemTime::now(),
      environment,
      found_stats: Default::default(),
      write_entries: Default::default(),
    }
  }
}

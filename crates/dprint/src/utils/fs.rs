// Lifted from some Deno code I wrote.
// Copyright the Deno authors. MIT license.

use std::io::Error;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use sys_traits::FsCreateDirAll;
use sys_traits::FsDirEntry;
use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;
use sys_traits::FsOpen;
use sys_traits::FsReadDir;
use sys_traits::FsRemoveFile;
use sys_traits::FsRename;
use sys_traits::OpenOptions;
use sys_traits::SystemRandom;
use sys_traits::ThreadSleep;

#[derive(Debug)]
pub enum DirEntry {
  Directory(PathBuf),
  File {
    path: PathBuf,
    /// The size in bytes when reading the directory provided it.
    ///
    /// This might be out of date on Windows, so it shouldn't be used for knowing
    /// whether a file changed (see `ARE_STATS_RELIABLE` in `incremental`).
    size: Option<u64>,
  },
}

impl DirEntry {
  pub fn from_file_entry(entry: &impl FsDirEntry) -> Self {
    DirEntry::File {
      path: entry.path().into_owned(),
      size: listed_file_size(entry),
    }
  }
}

/// Gets the size of a file in bytes when reading the directory provided it.
pub fn listed_file_size(entry: &impl FsDirEntry) -> Option<u64> {
  // getting the metadata only doesn't do a stat on Windows, where it's what
  // was read along with the name
  if cfg!(windows) { entry.metadata().ok().map(|m| m.len()) } else { None }
}

/// Collects the directories and files in the directory, which is for when all
/// of them are necessary at once. Symlinks are left out.
pub fn collect_dir_entries(sys: &impl FsReadDir, dir_path: &Path) -> std::io::Result<Vec<DirEntry>> {
  let mut entries = Vec::new();
  for entry in sys.fs_read_dir(dir_path)? {
    let entry = entry?;
    let file_type = entry.file_type()?;
    if file_type.is_dir() {
      entries.push(DirEntry::Directory(entry.path().into_owned()));
    } else if file_type.is_file() {
      entries.push(DirEntry::from_file_entry(&entry));
    }
  }
  Ok(entries)
}

pub fn get_atomic_path(sys: &impl SystemRandom, path: &Path) -> PathBuf {
  let rand = gen_rand_path_component(sys);
  let extension = format!("{rand}.tmp");
  path.with_extension(extension)
}

fn gen_rand_path_component(sys: &impl SystemRandom) -> String {
  use std::fmt::Write;
  (0..4).fold(String::with_capacity(8), |mut output, _| {
    write!(&mut output, "{:02x}", sys.sys_random_u8().unwrap()).unwrap();
    output
  })
}

#[sys_traits::auto_impl]
pub trait AtomicWriteFileWithRetriesSys: AtomicWriteFileSys + ThreadSleep {}

pub fn atomic_write_file_with_retries<TSys: AtomicWriteFileWithRetriesSys>(sys: &TSys, file_path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
  atomic_write_file_with_retries_and_temp_paths(sys, file_path, data, mode, || get_atomic_path(sys, file_path))
}

/// Like `atomic_write_file_with_retries`, but with the temporary file of each
/// try at the path `get_temp_file_path` gets (ex. for files whose temporary
/// files need a name of their own).
pub fn atomic_write_file_with_retries_and_temp_paths<TSys: AtomicWriteFileWithRetriesSys>(
  sys: &TSys,
  file_path: &Path,
  data: &[u8],
  mode: u32,
  get_temp_file_path: impl Fn() -> PathBuf,
) -> std::io::Result<()> {
  let mut count = 0;
  loop {
    match atomic_write_file(sys, file_path, &get_temp_file_path(), data, mode) {
      Ok(()) => return Ok(()),
      Err(err) => {
        if count >= 5 {
          // too many retries, return the error
          return Err(err);
        }
        count += 1;
        let sleep_ms = std::cmp::min(50, 10 * count);
        sys.thread_sleep(std::time::Duration::from_millis(sleep_ms));
      }
    }
  }
}

#[sys_traits::auto_impl]
pub trait AtomicWriteFileSys: FsCreateDirAll + FsMetadata + FsOpen + FsRemoveFile + FsRename + SystemRandom {}

/// Writes the file to the file system at a temporary path, then
/// renames it to the destination in a single sys call in order
/// to never leave the file system in a corrupted state.
///
/// This also handles creating the directory if a NotFound error
/// occurs.
pub fn atomic_write_file<TSys: AtomicWriteFileSys>(sys: &TSys, file_path: &Path, temp_file_path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
  fn atomic_write_file_raw<TSys: AtomicWriteFileSys>(sys: &TSys, temp_file_path: &Path, file_path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let mut options = OpenOptions::new_write();
    options.mode = Some(mode);
    let mut file = sys.fs_open(temp_file_path, &options)?;
    file.write_all(data)?;
    sys.fs_rename(temp_file_path, file_path).inspect_err(|_err| {
      // clean up the created temp file on error
      let _ = sys.fs_remove_file(temp_file_path);
    })
  }

  if let Err(write_err) = atomic_write_file_raw(sys, temp_file_path, file_path, data, mode) {
    if write_err.kind() == ErrorKind::NotFound {
      let parent_dir_path = file_path.parent().unwrap();
      match sys.fs_create_dir_all(parent_dir_path) {
        Ok(()) => {
          return atomic_write_file_raw(sys, temp_file_path, file_path, data, mode).map_err(|err| add_file_context_to_err(file_path, err));
        }
        Err(create_err) => {
          if !sys.fs_exists(parent_dir_path).unwrap_or(false) {
            return Err(Error::new(
              create_err.kind(),
              format!("{:#} (for '{}')\nCheck the permission of the directory.", create_err, parent_dir_path.display()),
            ));
          }
        }
      }
    }
    return Err(add_file_context_to_err(file_path, write_err));
  }
  Ok(())
}

fn add_file_context_to_err(file_path: &Path, err: Error) -> Error {
  Error::new(err.kind(), format!("{:#} (for '{}')", err, file_path.display()))
}

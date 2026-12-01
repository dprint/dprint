use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use sys_traits::FsFileSyncAll;
use sys_traits::FsOpen;
use sys_traits::OpenOptions;
use thiserror::Error;

use crate::environment::Environment;
use crate::environment::FilePermissions;
use crate::utils::fs::get_atomic_path;

#[derive(Debug, Error)]
pub enum ReplaceExecutableError<E: std::error::Error + 'static> {
  #[error("Error creating {}. Check the permission of the directory", path.display())]
  CreateTempFile {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
  #[error("Error writing {}", path.display())]
  WriteTempFile {
    path: PathBuf,
    #[source]
    err: std::io::Error,
  },
  #[error("Error validating new executable")]
  Validate(#[source] E),
  #[error(
    "Upgrade error: {err:#}\nError upgrading and then error restoring. The previous executable is at {}: {restore_err}",
    old_path.display()
  )]
  RestoreFailed {
    err: std::io::Error,
    old_path: PathBuf,
    restore_err: std::io::Error,
  },
  #[error(transparent)]
  Io(#[from] std::io::Error),
}

/// Replaces the executable with one that `validate` succeeds for.
///
/// The executable isn't touched until the new one was completely written beside
/// it and validated, so there's a working one at the path when this fails.
pub fn replace_executable<TEnvironment: Environment, E: std::error::Error + 'static>(
  environment: &TEnvironment,
  exe_path: &Path,
  bytes: &[u8],
  permissions: FilePermissions,
  validate: impl FnOnce(&Path) -> Result<(), E>,
) -> Result<(), ReplaceExecutableError<E>> {
  let temp_file = TempFile::create(environment, exe_path, bytes)?;
  environment.set_file_permissions(&temp_file.path, permissions)?;
  validate(&temp_file.path).map_err(ReplaceExecutableError::Validate)?;
  if cfg!(windows) {
    replace_running(environment, &temp_file.path, exe_path)
  } else {
    // this replaces it in a single operation
    environment.rename(&temp_file.path, exe_path)?;
    Ok(())
  }
}

/// Replaces an executable that may be running on Windows, where it can be renamed
/// but not replaced.
fn replace_running<E: std::error::Error + 'static>(environment: &impl Environment, new_path: &Path, exe_path: &Path) -> Result<(), ReplaceExecutableError<E>> {
  let old_path = exe_path.with_extension("old.exe");
  environment.rename(exe_path, &old_path)?;
  if let Err(err) = environment.rename(new_path, exe_path) {
    if let Err(restore_err) = environment.rename(&old_path, exe_path) {
      return Err(ReplaceExecutableError::RestoreFailed { err, old_path, restore_err });
    }
    return Err(err.into());
  }
  // it would be nice if we could delete the old executable here,
  // but we need it in order to keep running the current executable
  Ok(())
}

/// A file that's deleted when dropped, if it's still there.
struct TempFile<'a, TEnvironment: Environment> {
  environment: &'a TEnvironment,
  path: PathBuf,
}

impl<'a, TEnvironment: Environment> TempFile<'a, TEnvironment> {
  pub fn create<E: std::error::Error + 'static>(environment: &'a TEnvironment, exe_path: &Path, bytes: &[u8]) -> Result<Self, ReplaceExecutableError<E>> {
    // in the same directory so that it can be renamed to the executable
    let mut path = get_atomic_path(environment, exe_path);
    if cfg!(windows) {
      path.add_extension("exe");
    }
    // IMPORTANT: Fail when there's already something there, which includes a
    // symlink, instead of writing to what someone else created.
    let mut options = OpenOptions::new();
    options.write = true;
    options.create = true; // only necessary for the in memory file system
    options.create_new = true;
    options.mode = Some(0o700);
    let mut file = environment
      .fs_open(&path, &options)
      .map_err(|err| ReplaceExecutableError::CreateTempFile { path: path.clone(), err })?;
    // created before writing so that it's deleted when that fails
    let temp_file = TempFile { environment, path };
    file
      .write_all(bytes)
      .and_then(|()| file.fs_file_sync_all())
      .map_err(|err| ReplaceExecutableError::WriteTempFile {
        path: temp_file.path.clone(),
        err,
      })?;
    Ok(temp_file)
  }
}

impl<TEnvironment: Environment> Drop for TempFile<'_, TEnvironment> {
  fn drop(&mut self) {
    // it won't be there when it was renamed
    _ = self.environment.remove_file(&self.path);
  }
}

#[cfg(test)]
mod test {
  use crate::environment::TestEnvironment;
  use crate::environment::TestFilePermissions;
  use crate::utils::fs::DirEntry;

  use super::*;

  const EXE_PATH: &str = "/bin/dprint.exe";

  #[test]
  fn replaces_after_validating() {
    let environment = create_environment();
    replace(&environment, |path| {
      // the new one is complete and the old one is still there
      assert_eq!(path.parent(), Path::new(EXE_PATH).parent());
      assert_eq!(environment.read_file(path).unwrap(), "new");
      assert_eq!(environment.read_file(EXE_PATH).unwrap(), "old");
      Ok::<(), std::io::Error>(())
    })
    .unwrap();
    assert_eq!(environment.read_file(EXE_PATH).unwrap(), "new");
    let expected = if cfg!(windows) {
      vec!["dprint.exe", "dprint.old.exe"]
    } else {
      vec!["dprint.exe"]
    };
    assert_eq!(file_names(&environment), expected);
  }

  #[test]
  fn keeps_executable_when_validating_fails() {
    let environment = create_environment();
    let err = replace(&environment, |_| Err(std::io::Error::other("Failed."))).unwrap_err();
    assert_eq!(dprint_core::plugins::error_to_string(&err), "Error validating new executable: Failed.");
    assert_unchanged(&environment);
  }

  #[test]
  fn keeps_executable_when_validating_panics() {
    let environment = create_environment();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      replace(&environment, |_| -> Result<(), std::io::Error> { panic!("Failed.") })
    }));
    assert!(result.is_err());
    assert_unchanged(&environment);
  }

  #[test]
  fn keeps_executable_when_renaming_fails() {
    let environment = create_environment();
    // causes the rename of the new executable to fail
    replace(&environment, |path| environment.remove_file(path)).unwrap_err();
    assert_unchanged(&environment);
  }

  fn replace<E: std::error::Error + 'static>(
    environment: &TestEnvironment,
    validate: impl FnOnce(&Path) -> Result<(), E>,
  ) -> Result<(), ReplaceExecutableError<E>> {
    let permissions = FilePermissions::Test(TestFilePermissions { readonly: false });
    replace_executable(environment, Path::new(EXE_PATH), b"new", permissions, validate)
  }

  fn create_environment() -> TestEnvironment {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/bin").unwrap();
    environment.write_file(EXE_PATH, "old").unwrap();
    environment
  }

  fn assert_unchanged(environment: &TestEnvironment) {
    assert_eq!(environment.read_file(EXE_PATH).unwrap(), "old");
    assert_eq!(file_names(environment), vec!["dprint.exe"]);
  }

  fn file_names(environment: &TestEnvironment) -> Vec<String> {
    let mut names = crate::utils::fs::collect_dir_entries(environment, Path::new("/bin"))
      .unwrap()
      .into_iter()
      .map(|entry| match entry {
        DirEntry::File { path, .. } | DirEntry::Directory(path) => path.file_name().unwrap().to_string_lossy().into_owned(),
      })
      .collect::<Vec<_>>();
    names.sort();
    names
  }
}

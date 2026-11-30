use std::io;
use std::path::Path;
use std::time::SystemTime;

use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;

/// What says that a file might have changed.
pub struct FileStat {
  /// `false` for anything else, including a symlink to a file.
  pub is_file: bool,
  pub size: u64,
  pub modified: SystemTime,
  /// Unlike the modified time, this can't easily be set to a previous time.
  pub changed: SystemTime,
  pub file_id: u128,
  pub device_id: u64,
}

impl FileStat {
  /// Errors when the file system doesn't have what's necessary.
  pub fn from_symlink_metadata(sys: &impl FsMetadata, path: &Path) -> io::Result<Self> {
    let metadata = sys.fs_symlink_metadata(path)?;
    Ok(Self {
      is_file: metadata.file_type().is_file(),
      size: metadata.len(),
      modified: metadata.modified()?,
      changed: metadata.changed()?,
      file_id: metadata.ino()?.into(),
      device_id: metadata.dev()?,
    })
  }
}

/// Whether a file's stat can be found without opening the file.
pub fn has_fast_file_stat() -> bool {
  #[cfg(windows)]
  return windows::get_file_information_by_name().is_some();
  #[cfg(not(windows))]
  true
}

/// Stats a path on the real file system, which is an `Unsupported` error when
/// `has_fast_file_stat` is `false`.
pub fn real_file_stat(path: &Path) -> io::Result<FileStat> {
  #[cfg(windows)]
  return windows::file_stat(path);
  #[cfg(not(windows))]
  FileStat::from_symlink_metadata(&sys_traits::impls::RealSys, path)
}

#[cfg(windows)]
mod windows {
  use std::ffi::c_void;
  use std::io;
  use std::os::windows::ffi::OsStrExt;
  use std::path::Path;
  use std::sync::OnceLock;
  use std::time::Duration;
  use std::time::SystemTime;

  use super::FileStat;

  type GetFileInformationByName = unsafe extern "system" fn(file_name: *const u16, class: i32, info: *mut c_void, info_size: u32) -> i32;

  const FILE_STAT_BASIC_BY_NAME_INFO: i32 = 3;
  const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
  const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

  /// `FILE_STAT_BASIC_INFORMATION`
  #[repr(C)]
  #[derive(Default)]
  struct FileStatBasicInformation {
    file_id: i64,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    allocation_size: i64,
    end_of_file: i64,
    file_attributes: u32,
    reparse_tag: u32,
    number_of_links: u32,
    device_type: u32,
    device_characteristics: u32,
    reserved: u32,
    volume_serial_number: i64,
    file_id_128: [u8; 16],
  }

  const _: () = assert!(std::mem::size_of::<FileStatBasicInformation>() == 104);

  /// Uses `GetFileInformationByName` because getting the metadata any other way opens
  /// the file, which can be slower than reading it (ex. because of filter drivers).
  pub fn file_stat(path: &Path) -> io::Result<FileStat> {
    let Some(get_file_information_by_name) = get_file_information_by_name() else {
      return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "This version of Windows does not have GetFileInformationByName.",
      ));
    };
    let mut path = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if path.contains(&0) {
      return Err(io::Error::new(io::ErrorKind::InvalidInput, "The path has a null character."));
    }
    path.push(0);
    let mut info = FileStatBasicInformation::default();
    // SAFETY: the path is null terminated and the size is the size of the struct for the class
    let success = unsafe {
      get_file_information_by_name(
        path.as_ptr(),
        FILE_STAT_BASIC_BY_NAME_INFO,
        (&raw mut info).cast(),
        std::mem::size_of::<FileStatBasicInformation>() as u32,
      )
    };
    if success == 0 {
      return Err(io::Error::last_os_error());
    }
    let no_time = || io::Error::new(io::ErrorKind::Unsupported, "The file system does not have the time.");
    Ok(FileStat {
      is_file: info.file_attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0,
      size: info.end_of_file as u64,
      modified: to_system_time(info.last_write_time).ok_or_else(no_time)?,
      changed: to_system_time(info.change_time).ok_or_else(no_time)?,
      file_id: u128::from_le_bytes(info.file_id_128),
      device_id: info.volume_serial_number as u64,
    })
  }

  /// This only exists in Windows 11 24H2, Windows Server 2025, and above.
  pub fn get_file_information_by_name() -> Option<GetFileInformationByName> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
      fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
      fn GetProcAddress(module: *mut c_void, proc_name: *const u8) -> *mut c_void;
    }

    static FUNCTION: OnceLock<Option<GetFileInformationByName>> = OnceLock::new();
    *FUNCTION.get_or_init(|| {
      let module_name = "kernelbase.dll\0".encode_utf16().collect::<Vec<_>>();
      // SAFETY: the names are null terminated, the module is never unloaded, and the
      // function has this signature
      unsafe {
        let module = GetModuleHandleW(module_name.as_ptr());
        if module.is_null() {
          return None;
        }
        let function = GetProcAddress(module, c"GetFileInformationByName".as_ptr().cast());
        if function.is_null() {
          None
        } else {
          Some(std::mem::transmute::<*mut c_void, GetFileInformationByName>(function))
        }
      }
    })
  }

  /// `None` when the file system doesn't have the time.
  fn to_system_time(file_time: i64) -> Option<SystemTime> {
    const UNIX_EPOCH_SECS: u64 = 11_644_473_600;
    let file_time = u64::try_from(file_time).ok().filter(|time| *time > 0)?;
    let duration = Duration::new(file_time / 10_000_000, (file_time % 10_000_000) as u32 * 100);
    SystemTime::UNIX_EPOCH.checked_add(duration.checked_sub(Duration::from_secs(UNIX_EPOCH_SECS))?)
  }
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  fn stats_paths() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("file");
    std::fs::write(&path, "text").unwrap();
    if !has_fast_file_stat() {
      assert_eq!(real_file_stat(&path).err().unwrap().kind(), io::ErrorKind::Unsupported);
      return;
    }
    let stat = real_file_stat(&path).unwrap();
    assert!(stat.is_file);
    assert_eq!(stat.size, 4);
    assert_eq!(stat.modified, std::fs::metadata(&path).unwrap().modified().unwrap());
    assert!(!real_file_stat(temp_dir.path()).unwrap().is_file);
    let err = real_file_stat(&temp_dir.path().join("other")).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
  }
}

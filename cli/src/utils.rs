pub mod interner;

use std::{
    borrow::Cow,
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use reflexo_typst::error::prelude::*;
use regex::Regex;
use tokio::runtime::Builder;

/// Replaces multiple consecutive whitespace characters with a single space
/// character.
pub fn collapse_whitespace(text: &str) -> Cow<'_, str> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s\s+").unwrap());
    RE.replace_all(text, " ")
}

pub fn async_continue<F: std::future::Future<Output = ()>>(f: F) -> ! {
    Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f);

    #[allow(unreachable_code)]
    {
        unreachable!("The async command must exit the process.");
    }
}

pub fn exit_with_error<E: std::error::Error>(err: E) -> ! {
    clap::Error::raw(
        clap::error::ErrorKind::ValueValidation,
        format!("shiroa error: {err}"),
    )
    .exit()
}

pub trait UnwrapOrExit<T> {
    fn unwrap_or_exit(self) -> T;
}

impl<T, E: std::error::Error> UnwrapOrExit<T> for Result<T, E> {
    fn unwrap_or_exit(self) -> T {
        self.map_err(exit_with_error).unwrap()
    }
}

pub fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_exit()
}

pub fn make_absolute_from(path: &Path, relative_to: impl FnOnce() -> PathBuf) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        relative_to().join(path)
    }
}

pub fn make_absolute(path: &Path) -> PathBuf {
    make_absolute_from(path, current_dir)
}

/// <https://stackoverflow.com/questions/26958489/how-to-copy-a-folder-recursively-in-rust>
pub fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
    fs::create_dir_all(&dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
        }
    }
    Ok(())
}

pub fn create_dirs<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    if path.exists() {
        return Ok(());
    }

    fs::create_dir_all(path).map_err(error_once_map!("create_dirs"))
}

pub fn write_file_if_changed<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<bool> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let path = path.as_ref();
    let bytes = contents.as_ref();
    if path.exists() {
        if !path.is_file() {
            return Err(error_once!("Cannot write file: not a file at path", path: path.display()));
        }
        // todo: check mtime
        // check content
        if fs::read(path).map_err(error_once_map!("write_file: read"))? == bytes {
            return Ok(false);
        }
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("shiroa");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    if let Err(err) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(error_once_map!("write_file: write")(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        // On Windows, rename over an existing file can fail; fall back cleanly.
        #[cfg(windows)]
        let retry = fs::remove_file(path).and_then(|_| fs::rename(&tmp_path, path));
        #[cfg(not(windows))]
        let retry: io::Result<()> = Err(err);

        if let Err(final_err) = retry {
            let _ = fs::remove_file(&tmp_path);
            return Err(error_once_map!("write_file: rename")(final_err));
        }
    }

    Ok(true)
}

pub fn write_file<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<()> {
    write_file_if_changed(path, contents).map(|_| ())
}

pub fn copy_dir_embedded(src: &include_dir::Dir, dst: &Path) -> Result<()> {
    // Create all the subdirectories in here (but not their files yet)
    for dir in src.dirs() {
        create_dirs(dst.join(dir.path()))?;
        // Recurse for this directory
        copy_dir_embedded(dir, dst)?;
    }
    for entry in src.files() {
        if let Some(dir) = dst.join(entry.path()).parent() {
            create_dirs(dir)?;
        }
        let t = dst.join(entry.path());
        write_file(t, entry.contents())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_reports_changes_and_leaves_no_tmp() {
        let dir = std::env::temp_dir().join(format!("shiroa-utils-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("sample.html");

        assert!(write_file_if_changed(&target, b"hello").unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"hello");

        assert!(!write_file_if_changed(&target, b"hello").unwrap());
        assert!(write_file_if_changed(&target, b"world").unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"world");

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["sample.html"]);

        let _ = fs::remove_dir_all(&dir);
    }
}

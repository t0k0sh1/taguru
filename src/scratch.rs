use std::ffi::OsStr;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug)]
#[must_use = "dropping it removes what is at the path"]
pub struct ScratchPath(PathBuf);

pub fn scratch_path(tag: &str) -> ScratchPath {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "taguru-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    remove(&path).expect("the leftover of an earlier process must be removable");
    ScratchPath(path)
}

pub fn scratch_dir(tag: &str) -> ScratchPath {
    let path = scratch_path(tag);
    std::fs::create_dir_all(&path).expect("a scratch directory must be creatable");
    path
}

pub fn scratch_file(tag: &str, contents: &str) -> ScratchPath {
    let path = scratch_path(tag);
    std::fs::write(&path, contents).expect("a scratch file must be writable");
    path
}

const WAIT_FOR_A_LATE_WRITER: Duration = Duration::from_secs(5);

fn remove(path: &Path) -> std::io::Result<()> {
    let give_up = Instant::now() + WAIT_FOR_A_LATE_WRITER;
    loop {
        let removed = match std::fs::symlink_metadata(path) {
            Ok(found) if found.is_dir() => std::fs::remove_dir_all(path),
            Ok(_) => std::fs::remove_file(path),
            Err(error) => Err(error),
        };
        match removed {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.kind() == ErrorKind::DirectoryNotEmpty && Instant::now() < give_up =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

impl Drop for ScratchPath {
    fn drop(&mut self) {
        if let Err(error) = remove(&self.0)
            && !std::thread::panicking()
        {
            panic!("{} must be removable: {error}", self.0.display());
        }
    }
}

impl Deref for ScratchPath {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for ScratchPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<OsStr> for ScratchPath {
    fn as_ref(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_at_the_path_is_gone_after_a_passing_and_a_failing_test() {
        let (file, dir) = (scratch_file("guard-file", "x"), scratch_dir("guard-dir"));
        std::fs::write(dir.join("inner"), b"x").unwrap();
        let paths = [file.clone(), dir.clone()];
        drop((file, dir));
        assert_eq!(paths.map(|path| path.exists()), [false, false]);

        let of_failed_test = std::thread::spawn(|| {
            let dir = scratch_dir("guard-failed");
            std::panic::panic_any(dir.clone());
        });
        let dir = of_failed_test.join().unwrap_err();
        assert!(!dir.downcast::<PathBuf>().unwrap().exists());
    }

    #[test]
    fn a_thread_that_still_writes_does_not_keep_the_directory() {
        let dir = scratch_dir("guard-busy");
        let path = dir.to_path_buf();
        let busy = path.clone();
        let (started, has_started) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            for name in ["a", "b", "c", "d", "e"] {
                std::fs::write(busy.join(name), "").unwrap();
            }
            started.send(()).unwrap();
            let until = Instant::now() + Duration::from_millis(200);
            let mut written = 0;
            while Instant::now() < until
                && std::fs::write(busy.join(written.to_string()), "").is_ok()
            {
                written += 1;
            }
        });
        has_started.recv().unwrap();
        drop(dir);
        writer.join().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn two_tests_with_one_tag_do_not_share_a_path() {
        assert_ne!(*scratch_path("guard-tag"), *scratch_path("guard-tag"));
    }
}

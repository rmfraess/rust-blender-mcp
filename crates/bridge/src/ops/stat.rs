//! Whether files exist. One stat on a busy network share can take a second or
//! more, so a scene with thousands of images used to wait on them one by one;
//! the paths are now collected under the GIL, then checked once each, up to a
//! few at a time, with the GIL released. The call still waits for all of them.

use pyo3::prelude::*;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

/// Threads that stat at once: enough to hide a share's latency, few enough
/// not to flood it.
const THREADS: usize = 8;

/// Which of `paths` are files, each distinct path checked once, on up to
/// THREADS threads.
pub fn are_files(paths: &[String]) -> HashMap<String, bool> {
    let mut unique: Vec<&str> = paths.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();
    let found: Vec<AtomicBool> = unique.iter().map(|_| AtomicBool::new(false)).collect();
    let next = AtomicUsize::new(0);
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = unique.get(i) else {
                break;
            };
            found[i].store(Path::new(path).is_file(), Ordering::Relaxed);
        }
    };
    let threads = THREADS.min(unique.len());
    if threads <= 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(work);
            }
        });
    }
    unique
        .iter()
        .zip(&found)
        .map(|(p, f)| (p.to_string(), f.load(Ordering::Relaxed)))
        .collect()
}

/// The outcome of [`check`]: which paths are files and how long it took.
pub struct Checked {
    files: HashMap<String, bool>,
    secs: f64,
}

impl Checked {
    pub fn is_file(&self, path: &str) -> bool {
        self.files.get(path).copied().unwrap_or(false)
    }

    /// ", N files checked in X s" for a slow or large check, so that the reply
    /// for an ordinary scene does not carry a timing that changes every call.
    pub fn line(&self) -> String {
        if self.secs >= 1.0 || self.files.len() >= 100 {
            format!(", {} files checked in {:.2} s", self.files.len(), self.secs)
        } else {
            String::new()
        }
    }
}

/// [`are_files`] with the GIL released, so Blender's other threads (and the
/// bridge's own transport) keep running while a slow share answers.
pub fn check(py: Python<'_>, paths: Vec<String>) -> Checked {
    let began = Instant::now();
    let files = py.detach(move || are_files(&paths));
    Checked {
        files,
        secs: began.elapsed().as_secs_f64(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_and_missing_files_are_told_apart() {
        let dir = std::env::temp_dir().join(format!("bmcp-stat-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let mut paths = Vec::new();
        for i in 0..40 {
            let p = dir.join(format!("f{i}.png"));
            if i % 3 == 0 {
                std::fs::write(&p, b"x").unwrap();
            }
            paths.push(p.to_string_lossy().into_owned());
        }
        // A directory is not a file; duplicates are checked once.
        paths.push(dir.join("sub").to_string_lossy().into_owned());
        paths.push(paths[0].clone());
        paths.push(paths[1].clone());
        let found = are_files(&paths);
        assert_eq!(found.len(), 41);
        for i in 0..40 {
            assert_eq!(found[&paths[i]], i % 3 == 0, "{}", paths[i]);
        }
        assert!(!found[&dir.join("sub").to_string_lossy().into_owned()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_paths_and_one_path_need_no_threads() {
        assert!(are_files(&[]).is_empty());
        let one = are_files(&["/no/such/file/anywhere".to_string()]);
        assert_eq!(one.len(), 1);
        assert!(!one["/no/such/file/anywhere"]);
    }

    #[test]
    fn the_line_counts_distinct_files() {
        let c = Checked {
            files: are_files(&["/a/x".into(), "/a/x".into(), "/a/y".into()]),
            secs: 0.25,
        };
        assert_eq!(c.line(), "");
        assert!(!c.is_file("/a/x"));
        assert!(!c.is_file("/never/asked"));
        let slow = Checked { secs: 1.5, ..c };
        assert_eq!(slow.line(), ", 2 files checked in 1.50 s");
    }
}

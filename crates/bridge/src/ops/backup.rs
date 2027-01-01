//! Replacing a .blend while keeping its previous versions as Blender's Save
//! Versions does (`<path>1` is the newest), in steps that can be undone.

use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

/// A rename or a hard link.
type Op<'a> = &'a dyn Fn(&str, &str) -> io::Result<()>;

/// Renames `tmp` over `path`. With `versions` above 0, an existing `path` is
/// first kept as `<path>1` and the older backups move up one number, losing
/// the one past `versions`. `path` is never missing: its backup is a second
/// name for it, or a copy. An error says what could not be put back; `Ok` may
/// carry a note.
pub(crate) fn replace(tmp: &str, path: &str, versions: u32) -> Result<Option<String>, String> {
    replace_with(
        tmp,
        path,
        versions,
        &|a, b| std::fs::hard_link(a, b),
        &|a, b| std::fs::rename(a, b),
    )
}

/// `replace` with the file operations passed in, so tests can fail them.
fn replace_with(
    tmp: &str,
    path: &str,
    versions: u32,
    link: Op<'_>,
    rename: Op<'_>,
) -> Result<Option<String>, String> {
    let commit = || rename(tmp, path).map_err(|e| format!("cannot move {tmp} over {path}: {e}"));
    let refuse = |what: String| format!("{what}; nothing was saved");
    let keep = match std::fs::symlink_metadata(path) {
        Ok(m) => versions > 0 && m.is_file(),
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => return Err(refuse(format!("cannot check {path}: {e}"))),
    };
    if !keep {
        commit().map_err(refuse)?;
        return Ok(None);
    }
    let slot = |n: u32| format!("{path}{n}");
    let original = identity(path).map_err(|e| refuse(format!("cannot check {path}: {e}")))?;
    // Where the oldest backup waits until the save is in place.
    let aside = temp(path, "old").map_err(refuse)?;
    let spare = temp(path, "prev").map_err(refuse)?;
    let copy = make_spare(path, &spare, &original, link, &identity).map_err(refuse)?;
    let mut spare_at = spare.clone();
    // (from, to, what was moved)
    let mut moved: Vec<(String, String, Identity)> = Vec::new();
    // Moves a backup only to a name that is free.
    let mut shift = |from: &str, to: &str| -> Result<(), String> {
        let id = identity(from).map_err(|e| format!("cannot check {from}: {e}"))?;
        if !free(to)? {
            return Err(format!("{to} already exists"));
        }
        rename(from, to).map_err(|e| format!("cannot move {from} to {to}: {e}"))?;
        moved.push((from.into(), to.into(), id));
        Ok(())
    };
    let result = (|| -> Result<(), String> {
        // Only the last backup is dropped, when the one below moves up.
        let below = if versions == 1 {
            path.to_string()
        } else {
            slot(versions - 1)
        };
        let last = slot(versions);
        if !free(&below)? && !free(&last)? {
            // Blender's own save refuses to drop a read-only backup.
            if std::fs::symlink_metadata(&last)
                .is_ok_and(|m| m.is_file() && m.permissions().readonly())
            {
                return Err(format!("{last} is read-only"));
            }
            shift(&last, &aside)?;
        }
        // A missing backup leaves the one above it alone, as in Blender.
        for n in (2..=versions).rev() {
            if !free(&slot(n - 1))? {
                shift(&slot(n - 1), &slot(n))?;
            }
        }
        let first = slot(1);
        if !free(&first)? {
            return Err(format!("{first} already exists"));
        }
        rename(&spare, &first).map_err(|e| format!("cannot move {spare} to {first}: {e}"))?;
        spare_at = first;
        commit()
    })();
    if let Err(mut error) = result {
        let unchanged = is(path, &original);
        if unchanged {
            error += "; nothing was saved";
        }
        // The spare only repeats `path` while `path` is the file it was.
        if !(unchanged && is(&spare_at, &copy) && std::fs::remove_file(&spare_at).is_ok()) {
            error += &format!("; {spare_at} was left, check it for the previous {path}");
        }
        for (from, to, id) in moved.iter().rev() {
            if !is(to, id) {
                error += &format!("; {from} is not restored: {to} could not be confirmed as it");
            } else if !matches!(free(from), Ok(true)) || rename(to, from).is_err() {
                error += &format!("; {from} is not restored: it is now {to}");
            }
        }
        return Err(error);
    }
    let stays = moved
        .iter()
        .find(|(_, to, _)| *to == aside)
        .filter(|(_, to, id)| !is(to, id) || std::fs::remove_file(to).is_err());
    Ok(stays.map(|(from, to, _)| {
        format!("the backup dropped from {from} could not be removed, check {to}")
    }))
}

/// Makes the future `<path>1` and identifies it. It gets a name of its own,
/// `spare`, so that a partial copy is never taken for a backup: a second name
/// for `path`, or a copy of it. Neither overwrites a file already there.
fn make_spare(
    path: &str,
    spare: &str,
    original: &Identity,
    link: Op<'_>,
    identify: &dyn Fn(&str) -> io::Result<Identity>,
) -> Result<Identity, String> {
    if link(path, spare).is_err() {
        copy_new(path, spare).map_err(|e| format!("cannot keep a copy of {path}: {e}"))?;
    }
    identify(spare).map_err(|e| {
        let ours =
            is(path, original) && std::fs::symlink_metadata(spare).is_ok_and(|m| m.is_file());
        let removed = ours && std::fs::remove_file(spare).is_ok();
        let left = if removed {
            String::new()
        } else {
            format!("; {spare} was left")
        };
        format!("cannot check {spare}: {e}{left}")
    })
}

/// Copies `from` to `to`, overwriting nothing. The copy keeps the modification
/// time but not Windows' read-only attribute, which can stop its removal.
fn copy_new(from: &str, to: &str) -> io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut copy = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(to)?;
    if let Err(e) = io::copy(&mut source, &mut copy) {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    let of_source = source.metadata()?;
    // Best effort: not every file system can store these.
    #[cfg(unix)]
    let _ = copy.set_permissions(of_source.permissions());
    let _ = of_source.modified().and_then(|t| copy.set_modified(t));
    Ok(())
}

/// Whether nothing is at `path`. Any other error is not absence.
fn free(path: &str) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(format!("cannot check {path}: {e}")),
    }
}

/// A name beside `path` that nothing uses, so a leftover never blocks a save.
fn temp(path: &str, kind: &str) -> Result<String, String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    for _ in 0..1000 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("{path}.tmp.{}.{n}.{kind}", std::process::id());
        if free(&name)? {
            return Ok(name);
        }
    }
    Err(format!("cannot find a free temporary name beside {path}"))
}

/// Tells a file from another one later put at its name; a rename or a hard
/// link keeps all of it. The creation time is left out: Windows hands it on to
/// a file renamed to a just vacated name.
#[derive(PartialEq)]
struct Identity {
    /// Volume and file ID (device and inode).
    id: (u64, u128),
    len: u64,
    modified: Option<SystemTime>,
}

/// Only a regular file has one, so a directory or a link is never moved.
fn identity(path: &str) -> io::Result<Identity> {
    let m = std::fs::symlink_metadata(path)?;
    if !m.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), u128::from(m.ino()))
    };
    #[cfg(windows)]
    let id = windows_file_id(path)?;
    Ok(Identity {
        id,
        len: m.len(),
        modified: m.modified().ok(),
    })
}

/// Whether `path` still holds that file. Unreadable counts as no.
fn is(path: &str, id: &Identity) -> bool {
    identity(path).is_ok_and(|now| now == *id)
}

/// std's file ID is unstable on Windows. The 128-bit one where the file system
/// has it (ReFS needs it), else the 64-bit index.
#[cfg(windows)]
fn windows_file_id(path: &str) -> io::Result<(u64, u128)> {
    use std::ffi::c_void;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut [u32; 13]) -> i32;
    }
    // FILE_READ_ATTRIBUTES only: it reads a file another program holds, and
    // is in nobody's way.
    let file = std::fs::OpenOptions::new().access_mode(0x80).open(path)?;
    let handle = file.as_raw_handle();
    // FILE_ID_INFO (class 18): the volume serial number, then the file ID.
    let mut info = [0u64; 3];
    // SAFETY: `handle` lives as long as `file`, and `info` has the size passed.
    if unsafe { GetFileInformationByHandleEx(handle, 18, info.as_mut_ptr().cast(), 24) } != 0 {
        return Ok((info[0], u128::from(info[1]) | u128::from(info[2]) << 64));
    }
    // BY_HANDLE_FILE_INFORMATION: serial number at 7, file index at 11 and 12.
    let mut info = [0u32; 13];
    // SAFETY: as above, with a structure of 13 32-bit fields.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } != 0 {
        let index = u128::from(info[11]) << 32 | u128::from(info[12]);
        return Ok((info[7].into(), index));
    }
    Err(io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    const HISTORY: [(&str, &str); 4] = [
        ("a.blend", "OLD"),
        ("a.blend1", "B1"),
        ("a.blend2", "B2"),
        ("a.blend3", "B3"),
    ];

    /// A folder of its own, with some files and the staged save, "NEW".
    struct Dir(PathBuf);

    impl Dir {
        fn new(files: &[(&str, &str)]) -> Dir {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "bmcp_backup_{}_{}_{}",
                std::process::id(),
                SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&dir).unwrap();
            for (name, text) in files.iter().chain(&[("staged", "NEW")]) {
                std::fs::write(dir.join(name), text).unwrap();
            }
            Dir(dir)
        }

        fn at(&self, name: &str) -> String {
            self.0.join(name).to_string_lossy().into_owned()
        }

        fn save(
            &self,
            versions: u32,
            link: Op<'_>,
            rename: Op<'_>,
        ) -> Result<Option<String>, String> {
            replace_with(
                &self.at("staged"),
                &self.at("a.blend"),
                versions,
                link,
                rename,
            )
        }

        /// Every entry with its content ("<dir>" for a folder).
        fn contents(&self) -> BTreeMap<String, String> {
            std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    let text = std::fs::read_to_string(e.path()).unwrap_or_else(|_| "<dir>".into());
                    (e.file_name().to_string_lossy().into_owned(), text)
                })
                .collect()
        }

        fn holds(&self, text: &str) -> bool {
            self.contents().values().any(|t| t == text)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn map(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect()
    }

    fn link(from: &str, to: &str) -> io::Result<()> {
        std::fs::hard_link(from, to)
    }

    fn no_links(_: &str, _: &str) -> io::Result<()> {
        Err(io::Error::other("no hard links here"))
    }

    fn real(from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn injected() -> io::Result<()> {
        Err(io::Error::other("injected"))
    }

    #[test]
    fn the_replaced_file_becomes_the_newest_backup() {
        let keep_all = [
            ("a.blend", "NEW"),
            ("a.blend1", "B1"),
            ("a.blend2", "B2"),
            ("a.blend3", "B3"),
        ];
        // (Save Versions, the files before, the files after)
        type Files<'a> = &'a [(&'a str, &'a str)];
        let cases: [(u32, Files, Files); 6] = [
            (
                3,
                &HISTORY,
                &[
                    ("a.blend", "NEW"),
                    ("a.blend1", "OLD"),
                    ("a.blend2", "B1"),
                    ("a.blend3", "B2"),
                ],
            ),
            // Backups past Save Versions stay.
            (
                1,
                &HISTORY,
                &[
                    ("a.blend", "NEW"),
                    ("a.blend1", "OLD"),
                    ("a.blend2", "B2"),
                    ("a.blend3", "B3"),
                ],
            ),
            // A missing backup leaves the one above it alone.
            (
                3,
                &[("a.blend", "OLD"), ("a.blend1", "B1"), ("a.blend3", "B3")],
                &[
                    ("a.blend", "NEW"),
                    ("a.blend1", "OLD"),
                    ("a.blend2", "B1"),
                    ("a.blend3", "B3"),
                ],
            ),
            // Backups off, or nothing to replace: nothing else moves.
            (0, &HISTORY, &keep_all),
            (3, &HISTORY[1..], &keep_all),
            (3, &[], &[("a.blend", "NEW")]),
        ];
        for (versions, before, after) in cases {
            let dir = Dir::new(before);
            assert_eq!(dir.save(versions, &link, &real), Ok(None));
            assert_eq!(dir.contents(), map(after), "{versions} {before:?}");
        }
    }

    /// Fails each rename in turn, the final one included.
    #[test]
    fn a_failed_rename_puts_everything_back() {
        for versions in 1..=4 {
            for link in [&link as Op<'_>, &no_links] {
                // Bounded: no save here makes 8 renames.
                let renames = (0..8).find(|&fail| {
                    let dir = Dir::new(&HISTORY);
                    let before = dir.contents();
                    let calls = Cell::new(0);
                    let rename = |a: &str, b: &str| match calls.replace(calls.get() + 1) {
                        n if n == fail => injected(),
                        _ => real(a, b),
                    };
                    let Err(error) = dir.save(versions, link, &rename) else {
                        assert_eq!(dir.contents()["a.blend1"], "OLD");
                        return true;
                    };
                    assert!(error.ends_with("; nothing was saved"), "{error}");
                    assert_eq!(dir.contents(), before, "{versions}, {fail}: {error}");
                    false
                });
                assert!(renames.is_some_and(|n| n >= 2), "{versions}: {renames:?}");
            }
        }
    }

    #[test]
    fn whatever_takes_a_vacated_name_survives() {
        // With 3 versions, rename 0 sets a.blend3 aside, 1 and 2 move backups
        // up, 3 makes a.blend1 and the last one replaces a.blend.
        for (taken, commit_fails) in (0..4).flat_map(|n| [(n, false), (n, true)]) {
            let dir = Dir::new(&HISTORY);
            let calls = Cell::new(0);
            let rename = |from: &str, to: &str| {
                if commit_fails && from.ends_with("staged") {
                    return injected();
                }
                real(from, to)?;
                if calls.replace(calls.get() + 1) == taken {
                    std::fs::write(from, "INTRUDER")?;
                }
                Ok(())
            };
            let result = dir.save(3, &link, &rename);
            let case = format!("{taken} {commit_fails}: {result:?} {:?}", dir.contents());
            assert!(dir.holds("INTRUDER"), "{case}");
            assert!(
                dir.holds("OLD") && dir.holds("B1") && dir.holds("B2"),
                "{case}"
            );
            if let Err(error) = &result {
                assert_eq!(dir.contents()["a.blend"], "OLD", "{case}");
                assert!(dir.holds("B3"), "{case}");
                // A backup that could not go back is named where it now is.
                for (name, text) in dir.contents() {
                    if HISTORY[1..].iter().any(|(n, t)| *t == text && *n != name) {
                        assert!(error.contains(&dir.at(&name)), "{name}: {case}");
                    }
                }
            }
        }
    }

    /// Another file at a name this save moved something to (same length and
    /// modification time), or the file there rewritten in place: it is neither
    /// moved back nor deleted.
    #[test]
    fn a_file_swapped_in_during_the_save_is_left_alone() {
        // (the rename it follows, whether the save then fails, rewritten in place)
        for (swapped, commit_fails, in_place) in [
            (0, true, false),
            (1, true, false),
            (2, true, false),
            (3, true, false),
            (0, false, false),
            (0, false, true),
        ] {
            let dir = Dir::new(&HISTORY);
            let calls = Cell::new(0);
            let at = RefCell::new(String::new());
            let rename = |from: &str, to: &str| {
                if commit_fails && from.ends_with("staged") {
                    return injected();
                }
                real(from, to)?;
                if calls.replace(calls.get() + 1) == swapped {
                    let was = std::fs::metadata(to)?;
                    let len = was.len() as usize;
                    if in_place {
                        std::fs::write(to, "?".repeat(len + 1))?;
                    } else {
                        let other = dir.at("other");
                        std::fs::write(&other, "?".repeat(len))?;
                        std::fs::File::options()
                            .write(true)
                            .open(&other)?
                            .set_modified(was.modified()?)?;
                        real(&other, to)?;
                    }
                    *at.borrow_mut() = to.to_string();
                }
                Ok(())
            };
            let report = match dir.save(3, &link, &rename) {
                Ok(note) => note.expect("a note"),
                Err(error) => error,
            };
            let at = at.borrow().clone();
            let now = std::fs::read_to_string(&at).unwrap_or_default();
            assert!(now.starts_with('?'), "{swapped}: {report}");
            assert!(report.contains(&at), "{at}: {report}");
        }
    }

    #[test]
    fn a_save_that_replaced_the_file_but_reports_failure_keeps_the_old_one() {
        let dir = Dir::new(&HISTORY);
        let rename = |from: &str, to: &str| {
            real(from, to)?;
            if from.ends_with("staged") {
                return injected();
            }
            Ok(())
        };
        let error = dir.save(3, &link, &rename).unwrap_err();
        assert!(!error.contains("nothing was saved"), "{error}");
        assert_eq!(dir.contents()["a.blend1"], "OLD", "{error}");
        assert!(
            dir.holds("B1") && dir.holds("B2") && dir.holds("B3"),
            "{error}"
        );
    }

    #[test]
    fn a_folder_in_a_backup_slot_is_not_moved() {
        let dir = Dir::new(&[("a.blend", "OLD")]);
        std::fs::create_dir(dir.at("a.blend1")).unwrap();
        let before = dir.contents();
        let error = dir.save(1, &link, &real).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
        assert_eq!(dir.contents(), before, "{error}");
        assert!(Path::new(&dir.at("a.blend1")).is_dir());
    }

    #[test]
    fn a_read_only_backup_is_not_dropped() {
        let dir = Dir::new(&HISTORY);
        let last = dir.at("a.blend3");
        let writable = std::fs::metadata(&last).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&last, read_only).unwrap();
        let before = dir.contents();
        let result = dir.save(3, &link, &real);
        // Windows cannot remove the test folder with a read-only file in it.
        let _ = std::fs::set_permissions(&last, writable);
        let error = result.unwrap_err();
        assert!(
            error.ends_with("is read-only; nothing was saved"),
            "{error}"
        );
        assert_eq!(dir.contents(), before, "{error}");
    }

    #[test]
    fn a_spare_that_cannot_be_checked_is_not_left_behind() {
        // Whether another program rewrote the file meanwhile.
        for changed in [false, true] {
            let dir = Dir::new(&[("a.blend", "OLD")]);
            let (path, spare) = (dir.at("a.blend"), dir.at("spare"));
            let original = identity(&path).unwrap();
            let unreadable = |_: &str| {
                if changed {
                    std::fs::write(&path, "CHANGED")?;
                }
                Err(io::Error::other("injected"))
            };
            let made = make_spare(&path, &spare, &original, &no_links, &unreadable);
            let error = made.err().expect("fails");
            // Then the spare may be the only copy of the old file.
            assert_eq!(Path::new(&spare).exists(), changed, "{error}");
            assert_eq!(error.contains("was left"), changed, "{error}");
        }
    }

    #[test]
    fn a_file_already_at_the_spare_name_is_not_overwritten() {
        // (whether the link reports it, or fails for another reason)
        for reported in [true, false] {
            let dir = Dir::new(&HISTORY);
            let other = RefCell::new(String::new());
            let taken = |_: &str, to: &str| {
                std::fs::write(to, "OTHER")?;
                *other.borrow_mut() = to.to_string();
                Err(io::Error::from(if reported {
                    ErrorKind::AlreadyExists
                } else {
                    ErrorKind::Unsupported
                }))
            };
            let result = dir.save(3, &taken, &real);
            let other = other.borrow().clone();
            let now = std::fs::read_to_string(other).unwrap_or_default();
            assert_eq!(now, "OTHER", "{reported}: {result:?}");
            assert!(result.is_err(), "{reported}: {result:?}");
            assert_eq!(dir.contents()["a.blend"], "OLD", "{result:?}");
        }
    }

    #[test]
    fn a_copy_of_a_read_only_file_can_be_removed() {
        let dir = Dir::new(&HISTORY);
        let path = dir.at("a.blend");
        let writable = std::fs::metadata(&path).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&path, read_only).unwrap();
        let saved = std::fs::metadata(&path).unwrap().modified().unwrap();
        // As the copy is about to become a.blend1.
        let seen = Cell::new(None);
        let rename = |from: &str, to: &str| {
            if from.ends_with(".prev") {
                let m = std::fs::metadata(from)?;
                seen.set(Some((m.permissions().readonly(), m.modified()?)));
            }
            if from.ends_with("staged") {
                return injected();
            }
            real(from, to)
        };
        let result = dir.save(3, &no_links, &rename);
        let _ = std::fs::set_permissions(&path, writable);
        // Unix keeps the permissions: there they do not stop a removal.
        assert_eq!(seen.get(), Some((cfg!(unix), saved)), "{result:?}");
    }

    /// Windows file-name tunneling: a rename can change the creation time.
    #[cfg(windows)]
    #[test]
    fn a_new_creation_time_does_not_stop_the_undo() {
        use std::os::windows::fs::FileTimesExt;
        let dir = Dir::new(&HISTORY);
        let before = dir.contents();
        let calls = Cell::new(0);
        let rename = |from: &str, to: &str| {
            if from.ends_with("staged") {
                return injected();
            }
            real(from, to)?;
            let n = calls.replace(calls.get() + 1);
            let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + n);
            std::fs::File::options()
                .write(true)
                .open(to)?
                .set_times(std::fs::FileTimes::new().set_created(time))
        };
        let error = dir.save(3, &link, &rename).unwrap_err();
        assert_eq!(dir.contents(), before, "{error}");
    }
}

//! Atomic file replacement: write a same-directory temp file, then rename it
//! over the target. A crash mid-write leaves the previous file intact instead
//! of a truncated one — which matters for edited files, exports and history.
//! Power-loss durability is opt-in through [`write_atomic_synced`], for the
//! secret-bearing state whose loss is not recoverable. Also the two
//! private-write helpers: everything under the user directory (transcripts,
//! pasted images, spilled command output) is the user's alone.

use std::io;
use std::io::Write;
use std::path::Path;

/// Write `bytes` to `path` atomically. `mode` sets the new file's Unix
/// permissions (`Some(0o600)` for a secret-bearing config); `None` carries
/// over whatever the target already had, so the executable bit on an edited
/// script survives the fresh inode. The temp file is removed on failure.
/// A crash mid-write keeps the old contents; power loss is not awaited — use
/// [`write_atomic_synced`] where the old contents must survive it.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    write_atomic_inner(path, bytes, mode, false)
}

/// The power-loss-durable twin of [`write_atomic`]: fsync the complete temp
/// file before the rename, then best-effort fsync the directory so the new
/// name itself is durable. Use it for credentials and other state that cannot
/// be regenerated; the per-write cost is unnecessary for scratch and exports.
pub fn write_atomic_synced(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    write_atomic_inner(path, bytes, mode, true)
}

fn write_atomic_inner(path: &Path, bytes: &[u8], mode: Option<u32>, sync: bool) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".{}.tmp", crate::core::db::ulid()));
    let attempt = || -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bits = mode.or_else(|| {
                std::fs::metadata(path)
                    .ok()
                    .map(|m| m.permissions().mode() & 0o7777)
            });
            if let Some(bits) = bits {
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(bits));
            }
        }
        #[cfg(not(unix))]
        let _ = mode;
        if sync {
            file.sync_all()?;
        }
        drop(file);
        std::fs::rename(&tmp, path)?;
        // the rename's directory entry needs its own fsync to survive power
        // loss; filesystems without a syncable directory just keep the
        // best-effort contract (the file data itself is already synced)
        if sync {
            #[cfg(unix)]
            {
                let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
            }
        }
        Ok(())
    };
    match attempt() {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Create `path` and its parents with owner-only access (0700 on Unix).
/// `create_dir_all` leaves the umask's 0755, which on a shared machine lets
/// another local account list the directory and read what is in it — the
/// user dir holds API keys, conversation transcripts and pasted screenshots.
/// An existing directory is tightened too, so an install from before this
/// rule gets fixed on the next open rather than staying exposed.
/// On Windows an access-denied failure gets one integrity-label repair
/// attempt (see `platform::repair_write_integrity`) before surfacing.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    match std::fs::create_dir_all(path) {
        Ok(()) => {}
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied
                && crate::platform::repair_write_integrity(
                    path,
                    &crate::core::paths::home_dir().unwrap_or_default(),
                ) =>
        {
            // the deepest existing ancestor inside the user profile carried a
            // Windows integrity label above this terminal's; it is now at the
            // process level, so the creation succeeds
            #[cfg(windows)]
            if let Some(repaired) = path.ancestors().skip(1).find(|p| p.is_dir()) {
                eprintln!(
                    "note: lowered the Windows integrity label of {} so this terminal can write into it",
                    repaired.display()
                );
            }
            std::fs::create_dir_all(path)?;
        }
        Err(e) => {
            #[cfg(windows)]
            if e.kind() == io::ErrorKind::PermissionDenied {
                let deepest = path.ancestors().skip(1).find(|p| p.is_dir());
                let deepest = deepest.unwrap_or(path);
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "{e}; the Windows integrity label of {0} may sit above this terminal's \
                         (lower it with: icacls \"{0}\" /setintegritylevel (OI)(CI)L)",
                        deepest.display()
                    ),
                ));
            }
            return Err(e);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // best-effort: a filesystem that does not carry Unix modes (a CIFS
        // mount, some FUSE setups) must not make the user dir unusable, and
        // the directory itself was still created
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Write `bytes` to a new (or truncated) private file: 0600 from the first
/// byte, so a scratch file is never briefly world-readable. Unlike
/// [`write_atomic`] this overwrites in place: the callers are throwaway
/// buffers whose loss on a crash costs nothing.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)
}

/// Give every regular file directly under `dir` owner-only permissions
/// (0600 on Unix), returning how many changed. Existing installs hold scratch
/// files older builds wrote world-readable; tightening them is what makes the
/// new rule retroactive instead of only applying to what we write from now on.
/// Best-effort: a file that cannot be chmod'ed is left alone.
#[cfg(unix)]
pub fn tighten_files(dir: &Path) -> usize {
    use std::os::unix::fs::PermissionsExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut changed = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() || meta.permissions().mode() & 0o077 == 0 {
            continue;
        }
        if std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o600)).is_ok() {
            changed += 1;
        }
    }
    changed
}

#[cfg(not(unix))]
pub fn tighten_files(_dir: &Path) -> usize {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        crate::core::testutil::scratch_dir(&format!("fsx-test-{tag}"))
    }

    #[test]
    fn replaces_content_and_leaves_no_temp_behind() {
        let dir = tmp_dir("replace");
        let path = dir.join("target");
        write_atomic(&path, b"old", None).unwrap();
        write_atomic(&path, b"new", None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["target".to_string()], "stray files: {names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn synced_write_replaces_content_and_leaves_no_temp_behind() {
        let dir = tmp_dir("synced");
        let path = dir.join("secret");
        write_atomic_synced(&path, b"old", Some(0o600)).unwrap();
        write_atomic_synced(&path, b"new", Some(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["secret".to_string()], "stray files: {names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn carries_the_mode_over_and_honours_an_explicit_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_dir("mode");
        let path = dir.join("target");
        write_atomic(&path, b"x", Some(0o600)).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        // an explicit mode wins on the next write too
        write_atomic(&path, b"y", Some(0o644)).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o644);
        // None carries the existing mode over instead of resetting it
        write_atomic(&path, b"z", None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o644);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp_dir("private");
        let dir = base.join("nested");
        create_private_dir_all(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // an existing 0755 directory is tightened, not left as it was
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir_all(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let path = dir.join("spill.log");
        write_private(&path, b"secret output").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        write_private(&path, b"again").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "again");

        // a file an older build wrote world-readable is tightened in place
        let loose = dir.join("old.log");
        std::fs::write(&loose, b"x").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(tighten_files(&dir), 1);
        let mode = std::fs::metadata(&loose).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(tighten_files(&dir), 0, "already tight files are untouched");
        let _ = std::fs::remove_dir_all(&base);
    }
}

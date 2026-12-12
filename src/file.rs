use crate::{
    Ctx, FAIL_MARK, MoveOrCopy, SourceKind, TransferStats, item_progress_bar, message_with_arrow,
};
use anyhow::{bail, ensure};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

/// Move or copy a file named on the command line. `dest` may be a directory, or a
/// missing path ending in '/', to move or copy the file into.
pub(crate) fn move_or_copy<Src: AsRef<Path>, Dest: AsRef<Path>, F: Fn(u64)>(
    src: Src,
    dest: Dest,
    progress_cb: F,
    ctx: &Ctx,
) -> anyhow::Result<(String, TransferStats)> {
    let src = src.as_ref();
    let (dest, src_meta) = ensure_dest(src, dest.as_ref(), ctx.moc)?;
    if let Some(dest_parent) = dest.parent() {
        fs::create_dir_all(dest_parent)?;
    }

    let timer = std::time::Instant::now();
    let stats = if src_meta.is_symlink() {
        transfer_link_or_special(src, &dest, ctx)?
    } else {
        transfer(src, &src_meta, &dest, progress_cb, ctx)?
    };
    let msg = if stats.fast_path_file_count == 1 {
        let label = match ctx.moc {
            MoveOrCopy::Move => "Renamed",
            MoveOrCopy::Copy => "Reflinked",
        };
        let detail = format!("{label}: {}", message_with_arrow(src, &dest, ctx.moc, true));
        format!(
            "{} {}",
            SourceKind::File.done_arrow(),
            ctx.maybe_dim(detail)
        )
    } else {
        ctx.done_message(SourceKind::File, stats, timer.elapsed(), src, &dest)
    };
    Ok((msg, stats))
}

/// The problem, if any, that would stop moving or copying the file `src` named on the
/// command line to `dest`, found without changing anything.
pub(crate) fn preview(src: &Path, dest: &Path, ctx: &Ctx) -> Option<anyhow::Error> {
    ensure_dest(src, dest, ctx.moc)
        .and_then(|(dest, src_meta)| check_dest(src, &src_meta, &dest, ctx.force))
        .err()
}

/// Move or copy the regular file `src`, described by `src_meta`, to exactly `dest`,
/// whose parent directory exists.
pub(crate) fn transfer<F: Fn(u64)>(
    src: &Path,
    src_meta: &fs::Metadata,
    dest: &Path,
    progress_cb: F,
    ctx: &Ctx,
) -> anyhow::Result<TransferStats> {
    log::trace!(
        "transfer('{}', '{}', {:?}, force={})",
        src.display(),
        dest.display(),
        ctx.moc,
        ctx.force,
    );
    check_dest(src, src_meta, dest, ctx.force)?;

    let result = match ctx.moc {
        MoveOrCopy::Move => crate::rename(src, dest),
        // A reflink on Linux takes the source's permissions but not its times.
        MoveOrCopy::Copy => write_via_temp(dest, |tmp| {
            crate::reflink(src, tmp)?;
            copy_metadata(src_meta, &fs::File::open(tmp)?)
        }),
    };
    let fallback = match ctx.moc {
        MoveOrCopy::Move => "copy and delete",
        MoveOrCopy::Copy => "copy",
    };
    match result {
        Ok(()) => {
            return Ok(TransferStats {
                fast_path_file_count: 1,
                ..TransferStats::default()
            });
        }
        // A failed reflink leaves nothing behind, so any error falls back to a
        // buffered copy, which reports the real problem if there is one. A
        // failed rename only falls back where copying can succeed instead.
        Err(e)
            if matches!(ctx.moc, MoveOrCopy::Copy)
                || e.kind() == std::io::ErrorKind::CrossesDevices
                || e.raw_os_error() == Some(libc::ENOTSUP) =>
        {
            log::debug!(
                "Fast path from '{}' to '{}' failed ({e}), falling back to {fallback}.",
                src.display(),
                dest.display()
            );
        }
        Err(e) => bail!(e),
    }

    let file_size = src_meta.len();
    let pb_bytes = ctx.mp.add(item_progress_bar(
        file_size,
        SourceKind::File,
        src,
        dest,
        ctx.moc,
    ));

    write_via_temp(dest, |tmp| buffered_copy(src, tmp, &pb_bytes, &progress_cb))?;

    if matches!(ctx.moc, MoveOrCopy::Move) {
        fs::remove_file(src)?;
    }
    pb_bytes.finish_and_clear();

    Ok(TransferStats {
        io_bytes: file_size,
        ..TransferStats::default()
    })
}

/// Move or copy a symlink, FIFO, socket or device node found inside a source directory
/// to exactly `dest`, without following it. A move renames the entry itself. Across
/// devices, and when copying, a symlink is recreated with the same target; other special
/// files can't be, so they are skipped with a warning.
pub(crate) fn transfer_link_or_special(
    src: &Path,
    dest: &Path,
    ctx: &Ctx,
) -> anyhow::Result<TransferStats> {
    log::trace!(
        "transfer_link_or_special('{}', '{}', {:?}, force={})",
        src.display(),
        dest.display(),
        ctx.moc,
        ctx.force,
    );
    let src_meta = fs::symlink_metadata(src)?;
    check_dest(src, &src_meta, dest, ctx.force)?;
    let arrow = || message_with_arrow(src, dest, ctx.moc, false);

    if matches!(ctx.moc, MoveOrCopy::Move) {
        match crate::rename(src, dest) {
            Ok(()) => {
                log::debug!("Renamed: {}", arrow());
                return Ok(TransferStats {
                    fast_path_file_count: 1,
                    ..TransferStats::default()
                });
            }
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
            Err(e) => bail!(e),
        }
    }

    if src_meta.is_symlink() {
        let target = fs::read_link(src)?;
        write_via_temp(dest, |tmp| std::os::unix::fs::symlink(&target, tmp))?;
        if matches!(ctx.moc, MoveOrCopy::Move) {
            fs::remove_file(src)?;
        }
        log::debug!("Linked: {}", arrow());
    } else {
        log::warn!(
            "{FAIL_MARK} Skipped special file '{}': it can only be moved by a rename within one filesystem",
            src.display()
        );
    }
    Ok(TransferStats::default())
}

fn buffered_copy<F: Fn(u64)>(
    src: &Path,
    dest: &Path,
    pb: &indicatif::ProgressBar,
    progress_cb: F,
) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    // Taken before reading, which may update the source's access time.
    let src_meta = reader.metadata()?;
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut copied = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        copied += n as u64;
        pb.set_position(copied);
        progress_cb(copied);
    }
    copy_metadata(&src_meta, &writer)
}

/// Give `file` the permissions and access and modification times in `meta`, as a move
/// keeps them. Times go last, since writing to the file would change them.
pub(crate) fn copy_metadata(meta: &fs::Metadata, file: &fs::File) -> io::Result<()> {
    file.set_permissions(meta.permissions())?;
    file.set_times(
        fs::FileTimes::new()
            .set_accessed(meta.accessed()?)
            .set_modified(meta.modified()?),
    )
}

/// The temporary file a transfer is writing, if any, so a forced exit can remove it.
static PARTIAL: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Remove the temporary file a transfer is writing, if any. Called before a forced exit,
/// which skips destructors.
pub(crate) fn remove_partial() {
    let path = PARTIAL
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(path) = path {
        let _ = fs::remove_file(path);
    }
}

/// Create `dest` through a temporary sibling: `write` creates the temporary file, which
/// is renamed over `dest` only once complete. A failed or interrupted write leaves an
/// existing `dest` untouched and never leaves a partial file under its name.
fn write_via_temp(dest: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let mut tmp = TempSibling::new(dest);
    write(&tmp.path)?;
    fs::rename(&tmp.path, dest)?;
    tmp.renamed = true;
    Ok(())
}

/// A temporary file next to a transfer's destination, removed on drop unless it was
/// renamed into place.
struct TempSibling {
    path: PathBuf,
    renamed: bool,
}

impl TempSibling {
    fn new(dest: &Path) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = dest.parent().unwrap_or(Path::new(""));
        let path = loop {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".mvx-{}-{seq}.partial", std::process::id()));
            if fs::symlink_metadata(&candidate).is_err() {
                break candidate;
            }
        };
        *PARTIAL.lock().unwrap_or_else(PoisonError::into_inner) = Some(path.clone());
        Self {
            path,
            renamed: false,
        }
    }
}

impl Drop for TempSibling {
    fn drop(&mut self) {
        PARTIAL
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if !self.renamed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Check a file named on the command line and resolve its exact destination: an
/// existing directory, or a missing path ending in '/', receives it under its own name.
/// A move takes a symlink itself, as `mv` does; otherwise the source must be, or point
/// to, a regular file, as `cp` follows links named on the command line. Returns the
/// destination and the source's metadata in that same sense.
fn ensure_dest(
    src: &Path,
    dest: &Path,
    moc: MoveOrCopy,
) -> anyhow::Result<(PathBuf, fs::Metadata)> {
    let moved_link = fs::symlink_metadata(src)
        .ok()
        .filter(|meta| meta.is_symlink() && matches!(moc, MoveOrCopy::Move));
    let src_meta = if let Some(meta) = moved_link {
        meta
    } else {
        ensure!(src.exists(), "Source '{}' does not exist", src.display());
        let meta = fs::metadata(src)?;
        ensure!(
            meta.is_file(),
            "Source '{}' exists but is not a file",
            src.display()
        );
        meta
    };

    let mut dest = dest.to_path_buf();
    if dest.is_dir() || (!dest.exists() && dest.to_string_lossy().ends_with('/')) {
        match src.file_name() {
            Some(name) => dest.push(name),
            None => bail!("Cannot get file name from '{}'", src.display()),
        }
    }
    Ok((dest, src_meta))
}

/// Fail unless `dest` is free, or is something other than a directory or `src` itself
/// that `force` allows to be replaced. A symlink at `dest` counts as existing even when
/// it dangles. `src_meta` describes `src` as the caller transfers it: followed for a
/// regular file, the entry itself for a symlink or special file.
pub(crate) fn check_dest(
    src: &Path,
    src_meta: &fs::Metadata,
    dest: &Path,
    force: bool,
) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Ok(dest_entry) = fs::symlink_metadata(dest) else {
        return Ok(());
    };
    // What a symlink at `dest` points to, if anything; otherwise the entry itself.
    let dest_target = if dest_entry.is_symlink() {
        fs::metadata(dest).ok()
    } else {
        Some(dest_entry.clone())
    };
    ensure!(
        !dest_target.as_ref().is_some_and(fs::Metadata::is_dir),
        "Destination '{}' already exists and is not a file",
        dest.display()
    );
    // Compare like with like: a followed source against what `dest` points to.
    let dest_compared = if src_meta.is_symlink() {
        Some(&dest_entry)
    } else {
        dest_target.as_ref()
    };
    ensure!(
        !dest_compared.is_some_and(|d| d.dev() == src_meta.dev() && d.ino() == src_meta.ino()),
        "'{}' and '{}' are the same file",
        src.display(),
        dest.display()
    );
    ensure!(
        force,
        "Destination '{}' already exists (use -f to overwrite)",
        dest.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        assert_backdated, assert_error_with_msg, assert_file_copied, assert_file_moved,
        assert_file_not_moved, backdate, create_temp_file, entry_names, fail_fast_paths,
        hidden_multi_progress,
    };
    use serial_test::serial;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use tempfile::tempdir;

    fn move_file<Src: AsRef<Path>, Dest: AsRef<Path>>(
        src: Src,
        dest: Dest,
        force: bool,
    ) -> anyhow::Result<String> {
        let mp = hidden_multi_progress();
        let ctrlc = AtomicBool::new(false);
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        move_or_copy(src, dest, |_| {}, &ctx).map(|(msg, _)| msg)
    }

    fn copy_file<Src: AsRef<Path>, Dest: AsRef<Path>>(
        src: Src,
        dest: Dest,
        force: bool,
    ) -> anyhow::Result<String> {
        let mp = hidden_multi_progress();
        let ctrlc = AtomicBool::new(false);
        let ctx = Ctx {
            moc: MoveOrCopy::Copy,
            force,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        move_or_copy(src, dest, |_| {}, &ctx).map(|(msg, _)| msg)
    }

    #[test]
    fn move_file_succeeds_with_absolute_path() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = work_dir.path().join("b");

        move_file(&src_path, &dest_path, false).unwrap();
        assert_file_moved(&src_path, &dest_path, src_content);
    }

    #[test]
    fn copy_file_succeeds_with_absolute_path() {
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "This is a test file");
        let dest_path = work_dir.path().join("b");

        copy_file(&src_path, &dest_path, false).unwrap();
        assert_file_copied(&src_path, &dest_path);
    }

    #[test]
    #[serial]
    fn move_file_succeeds_with_relative_path() {
        let work_dir = tempdir().unwrap();
        std::env::set_current_dir(&work_dir).unwrap();
        let src_content = "This is a test file";
        fs::write("a", src_content).unwrap();

        move_file("a", "b", false).unwrap();
        assert_file_moved("a", "b", src_content);
    }

    #[test]
    #[serial]
    fn copy_file_succeeds_with_relative_path() {
        let work_dir = tempdir().unwrap();
        std::env::set_current_dir(&work_dir).unwrap();
        let src_content = "This is a test file";
        fs::write("a", src_content).unwrap();

        copy_file("a", "b", false).unwrap();
        assert_file_copied("a", "b");
    }

    #[test]
    fn move_file_overwrites_existing_dest_with_force() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = create_temp_file(work_dir.path(), "b", "This is a different file");

        move_file(&src_path, &dest_path, true).unwrap();
        assert_file_moved(&src_path, &dest_path, src_content);
    }

    #[test]
    fn copy_file_overwrites_existing_dest_with_force() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = create_temp_file(work_dir.path(), "b", "This is a different file");

        copy_file(&src_path, &dest_path, true).unwrap();
        assert_file_copied(&src_path, &dest_path);
    }

    #[test]
    fn move_file_fails_without_force_when_dest_exists() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = create_temp_file(work_dir.path(), "b", "This is a different file");

        assert_error_with_msg(
            move_file(&src_path, &dest_path, false),
            "already exists (use -f to overwrite)",
        );
    }

    #[test]
    fn copy_file_fails_without_force_when_dest_exists() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = create_temp_file(work_dir.path(), "b", "This is a different file");

        assert_error_with_msg(
            copy_file(&src_path, &dest_path, false),
            "already exists (use -f to overwrite)",
        );
    }

    #[test]
    fn move_file_fails_onto_itself_even_with_force() {
        let work_dir = tempdir().unwrap();
        let path = create_temp_file(work_dir.path(), "a", "content");

        assert_error_with_msg(move_file(&path, &path, true), "are the same file");
        assert_eq!(fs::read_to_string(&path).unwrap(), "content");
    }

    #[test]
    fn copy_file_fails_onto_itself_even_with_force() {
        let work_dir = tempdir().unwrap();
        let path = create_temp_file(work_dir.path(), "a", "content");

        assert_error_with_msg(copy_file(&path, &path, true), "are the same file");
        assert_eq!(fs::read_to_string(&path).unwrap(), "content");
        assert_error_with_msg(copy_file(&path, work_dir.path(), true), "are the same file");
        assert_eq!(fs::read_to_string(&path).unwrap(), "content");
    }

    #[test]
    fn copy_file_fails_onto_its_hard_link() {
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let link_path = work_dir.path().join("b");
        fs::hard_link(&src_path, &link_path).unwrap();

        assert_error_with_msg(copy_file(&src_path, &link_path, true), "are the same file");
        assert_eq!(fs::read_to_string(&src_path).unwrap(), "content");
        assert_eq!(fs::read_to_string(&link_path).unwrap(), "content");
    }

    #[test]
    fn move_file_across_devices_copies_and_removes_source() {
        let _cross_device = fail_fast_paths(libc::EXDEV);
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_path = create_temp_file(work_dir.path(), "b", "old");

        let msg = move_file(&src_path, &dest_path, true).unwrap();
        assert!(msg.contains("Moved"), "{msg}");
        assert_file_moved(&src_path, &dest_path, "content");
        assert_eq!(entry_names(work_dir.path()), ["b"]);
    }

    #[test]
    fn transferred_files_keep_mode_and_times() {
        let cases = [
            (MoveOrCopy::Move, Some(libc::EXDEV)),
            (MoveOrCopy::Copy, None),
            (MoveOrCopy::Copy, Some(libc::EXDEV)),
        ];
        for (moc, errno) in cases {
            let _fast_paths = errno.map(fail_fast_paths);
            let work_dir = tempdir().unwrap();
            let src_path = create_temp_file(work_dir.path(), "a", "content");
            backdate(&src_path, 0o751);
            let dest_path = work_dir.path().join("b");

            match moc {
                MoveOrCopy::Move => move_file(&src_path, &dest_path, false),
                MoveOrCopy::Copy => copy_file(&src_path, &dest_path, false),
            }
            .unwrap();
            assert_backdated(&dest_path, 0o751, true);
        }
    }

    #[test]
    fn copy_file_falls_back_on_any_reflink_error() {
        let _reflink_fails = fail_fast_paths(libc::EINVAL);
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_path = work_dir.path().join("b");

        copy_file(&src_path, &dest_path, false).unwrap();
        assert_file_copied(&src_path, &dest_path);
    }

    #[test]
    fn move_file_reports_rename_errors_other_than_cross_device() {
        let _rename_fails = fail_fast_paths(libc::EINVAL);
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_path = work_dir.path().join("b");

        assert_error_with_msg(move_file(&src_path, &dest_path, false), "Invalid argument");
        assert_file_not_moved(&src_path, &dest_path);
    }

    #[test]
    fn copy_file_falls_back_to_buffered_copy() {
        let _cross_device = fail_fast_paths(libc::EXDEV);
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_path = work_dir.path().join("sub/b");

        let msg = copy_file(&src_path, &dest_path, false).unwrap();
        assert!(msg.contains("Copied"), "{msg}");
        assert_file_copied(&src_path, &dest_path);
        assert_eq!(entry_names(&work_dir.path().join("sub")), ["b"]);
    }

    #[test]
    fn copy_file_over_existing_dest_leaves_no_temp_files() {
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "new");
        let dest_path = create_temp_file(work_dir.path(), "b", "old");

        copy_file(&src_path, &dest_path, true).unwrap();
        assert_eq!(fs::read_to_string(&dest_path).unwrap(), "new");
        assert_eq!(entry_names(work_dir.path()), ["a", "b"]);
    }

    #[test]
    fn copy_file_with_force_keeps_dest_when_source_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return; // root reads files regardless of permissions
        }
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "new");
        fs::set_permissions(&src_path, fs::Permissions::from_mode(0o000)).unwrap();
        let dest_path = create_temp_file(work_dir.path(), "b", "old");

        let result = copy_file(&src_path, &dest_path, true);
        fs::set_permissions(&src_path, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(result.is_err(), "Copying an unreadable source should fail");
        assert_eq!(fs::read_to_string(&dest_path).unwrap(), "old");
        assert_eq!(entry_names(work_dir.path()), ["a", "b"]);
    }

    #[test]
    fn failed_write_leaves_dest_untouched_and_no_partial_file() {
        let work_dir = tempdir().unwrap();
        let interrupted = |tmp: &Path| {
            fs::write(tmp, "partial")?;
            Err(io::Error::other("interrupted"))
        };

        let existing = create_temp_file(work_dir.path(), "existing", "old");
        write_via_temp(&existing, interrupted).unwrap_err();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "old");

        let missing = work_dir.path().join("missing");
        write_via_temp(&missing, interrupted).unwrap_err();
        assert!(!missing.exists());

        assert_eq!(entry_names(work_dir.path()), ["existing"]);
    }

    #[test]
    fn move_file_fails_with_nonexistent_source() {
        let work_dir = tempdir().unwrap();
        let src_path = work_dir.path().join("a");
        let dest_content = "This is a test file";
        let dest_path = create_temp_file(work_dir.path(), "b", dest_content);

        assert!(!src_path.exists(), "Source file should not exist initially");
        assert_error_with_msg(
            move_file(&src_path, "/dest/does/not/matter", false),
            "does not exist",
        );
        assert_eq!(
            fs::read_to_string(dest_path).unwrap(),
            dest_content,
            "Destination file content should remain unchanged"
        );
    }

    #[test]
    fn copy_file_fails_with_nonexistent_source() {
        let work_dir = tempdir().unwrap();
        let src_path = work_dir.path().join("a");
        let dest_content = "This is a test file";
        let dest_path = create_temp_file(work_dir.path(), "b", dest_content);

        assert!(!src_path.exists(), "Source file should not exist initially");
        assert_error_with_msg(
            copy_file(&src_path, "/dest/does/not/matter", false),
            "does not exist",
        );
        assert_eq!(
            fs::read_to_string(dest_path).unwrap(),
            dest_content,
            "Destination file content should remain unchanged"
        );
    }

    #[test]
    fn move_file_creates_intermediate_directories_automatically() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = work_dir
            .path()
            .join("b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z");

        move_file(&src_path, &dest_path, false).unwrap();
        assert_file_moved(&src_path, &dest_path, src_content);
    }

    #[test]
    fn copy_file_creates_intermediate_directories_automatically() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = work_dir
            .path()
            .join("b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z");

        copy_file(&src_path, &dest_path, false).unwrap();
        assert_file_copied(&src_path, &dest_path);
    }

    #[test]
    fn move_file_into_existing_directory() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_dir = work_dir.path().join("dest_dir");
        fs::create_dir_all(&dest_dir).unwrap();

        move_file(&src_path, &dest_dir, false).unwrap();
        assert_file_moved(&src_path, dest_dir.join("a"), src_content);
    }

    #[test]
    fn copy_file_into_existing_directory() {
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_dir = work_dir.path().join("dest_dir");
        fs::create_dir_all(&dest_dir).unwrap();

        copy_file(&src_path, &dest_dir, false).unwrap();
        assert_file_copied(&src_path, dest_dir.join("a"));
    }

    #[test]
    fn move_fails_when_source_is_directory() {
        let src_dir = tempdir().unwrap();

        assert_error_with_msg(
            move_file(src_dir.path(), "/dest/does/not/matter", false),
            "not a file",
        );
    }

    #[test]
    fn move_file_fails_when_cant_create_intermediate_directories() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        create_temp_file(work_dir.path(), "b/c/d", "");
        let dest_path = work_dir
            .path()
            .join("b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z");

        assert_error_with_msg(move_file(&src_path, &dest_path, false), "Not a directory");
        assert_file_not_moved(&src_path, &dest_path);
    }

    #[test]
    fn copy_file_fails_when_cant_create_intermediate_directories() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        create_temp_file(work_dir.path(), "b/c/d", "");
        let dest_path = work_dir
            .path()
            .join("b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z");

        assert_error_with_msg(copy_file(&src_path, &dest_path, false), "Not a directory");
        assert_file_not_moved(&src_path, &dest_path);
    }
}

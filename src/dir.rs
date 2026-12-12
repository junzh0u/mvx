use crate::{
    Ctx, FAIL_MARK, MoveOrCopy, SourceKind, TransferStats, item_progress_bar, message_with_arrow,
};
use anyhow::{Context, ensure};
use colored::Colorize;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

/// Check whether `src` and `dest` reside on the same filesystem.
/// If `dest` doesn't exist, walks up to its nearest existing ancestor.
/// Returns `false` on any error (safe fallback to slower path).
pub(crate) fn same_device(src: &Path, dest: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(src_dev) = fs::metadata(src).map(|m| m.dev()) else {
        return false;
    };
    std::iter::successors(Some(dest), |p| p.parent())
        // A relative path's last ancestor is "", which stands for the current directory.
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .find_map(|p| fs::metadata(p).ok())
        .is_some_and(|m| m.dev() == src_dev)
}

/// Merge the directory `src` into `dest` by moving or copying its contents. `known_size`
/// is the total size of `src` when the caller has measured it already.
pub(crate) fn merge_or_copy<Src: AsRef<Path>, Dest: AsRef<Path>, F: Fn(u64)>(
    src: Src,
    dest: Dest,
    known_size: Option<u64>,
    batch_cb: F,
    ctx: &Ctx,
) -> anyhow::Result<(String, TransferStats)> {
    let src = src.as_ref();
    let dest = dest.as_ref();
    log::trace!(
        "merge_or_copy('{}', '{}', {:?})",
        src.display(),
        dest.display(),
        ctx.moc,
    );

    ensure!(src.exists(), "Source '{}' does not exist", src.display());
    ensure!(
        src.is_dir(),
        "Source '{}' exists but is not a directory",
        src.display()
    );
    dir_dest_metadata(dest)?;
    ensure_not_inside(src, dest, ctx.moc)?;

    let timer = std::time::Instant::now();
    let skip_sizing = matches!(ctx.moc, MoveOrCopy::Move) && same_device(src, dest);

    let pb = if skip_sizing {
        indicatif::ProgressBar::hidden()
    } else {
        let total_size = known_size.unwrap_or_else(|| collect_total_size(src));
        ctx.mp.add(item_progress_bar(
            total_size,
            SourceKind::Dir,
            src,
            dest,
            ctx.moc,
        ))
    };

    let stats = merge_or_copy_recursive(src, dest, ctx, &pb, &batch_cb)?;

    if matches!(ctx.moc, MoveOrCopy::Move) {
        remove_emptied_dir(src);
    }
    pb.finish_and_clear();

    Ok((
        ctx.done_message(SourceKind::Dir, stats, timer.elapsed(), src, dest),
        stats,
    ))
}

/// Problems that would stop merging `src` into `dest`, found without changing anything.
pub(crate) fn preview(src: &Path, dest: &Path, ctx: &Ctx) -> Vec<anyhow::Error> {
    let mut problems = Vec::new();
    match dir_dest_metadata(dest).and_then(|meta| {
        ensure_not_inside(src, dest, ctx.moc)?;
        Ok(meta)
    }) {
        Err(e) => problems.push(e),
        Ok(Some(_)) => preview_into(src, dest, ctx, &mut problems),
        // Nothing can clash inside a destination that doesn't exist yet.
        Ok(None) => {}
    }
    problems
}

/// Collect the problems that merging the existing directory `dest` with `src` would hit.
fn preview_into(src: &Path, dest: &Path, ctx: &Ctx, problems: &mut Vec<anyhow::Error>) {
    let entries = fs::read_dir(src)
        .and_then(Iterator::collect::<std::io::Result<Vec<_>>>)
        .with_context(|| format!("reading directory '{}'", src.display()));
    let mut entries = match entries {
        Ok(entries) => entries,
        Err(e) => return problems.push(e),
    };
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        if let Err(e) = preview_entry(&entry, dest, ctx, problems) {
            problems.push(e);
        }
    }
}

fn preview_entry(
    entry: &fs::DirEntry,
    dest: &Path,
    ctx: &Ctx,
    problems: &mut Vec<anyhow::Error>,
) -> anyhow::Result<()> {
    let path = entry.path();
    let dest_entry = dest.join(entry.file_name());
    if entry.file_type()?.is_dir() {
        if dir_dest_metadata(&dest_entry)?.is_some() {
            preview_into(&path, &dest_entry, ctx, problems);
        }
        Ok(())
    } else {
        // Not followed, as a merge transfers symlinks themselves.
        crate::file::check_dest(&path, &entry.metadata()?, &dest_entry, ctx.force)
    }
}

/// Fail if `dest` is `src` or lies inside it: merging a directory into itself would
/// recurse into its own output.
fn ensure_not_inside(src: &Path, dest: &Path, moc: MoveOrCopy) -> anyhow::Result<()> {
    let src_real =
        fs::canonicalize(src).with_context(|| format!("resolving '{}'", src.display()))?;
    let dest_real =
        canonicalize_missing(dest).with_context(|| format!("resolving '{}'", dest.display()))?;
    let verb = match moc {
        MoveOrCopy::Move => "move",
        MoveOrCopy::Copy => "copy",
    };
    ensure!(
        !dest_real.starts_with(&src_real),
        "Cannot {verb} '{}' into itself ('{}')",
        src.display(),
        dest.display()
    );
    Ok(())
}

/// Canonicalize `path` even if it doesn't exist yet: resolve its nearest existing
/// ancestor and re-append the missing components.
fn canonicalize_missing(path: &Path) -> std::io::Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let mut missing = Vec::new();
    let mut cur = abs.as_path();
    loop {
        match fs::canonicalize(cur) {
            Ok(real) => {
                return Ok(missing.iter().rev().fold(real, |acc, name| acc.join(name)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) else {
                    return Err(e);
                };
                missing.push(name);
                cur = parent;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Read `dest`'s metadata (`None` when it is missing), failing if it exists but is not a
/// directory to merge into.
fn dir_dest_metadata(dest: &Path) -> anyhow::Result<Option<fs::Metadata>> {
    let meta = fs::metadata(dest).ok();
    ensure!(
        meta.as_ref().is_none_or(fs::Metadata::is_dir),
        "Destination '{}' already exists and is not a directory",
        dest.display()
    );
    Ok(meta)
}

/// Fast path for a move to a missing `dest`: rename the whole directory at once.
/// Returns `None` when `src` and `dest` are on different devices, so the caller merges
/// entry by entry instead.
fn rename_whole<F: Fn(u64)>(
    src: &Path,
    dest: &Path,
    pb: &indicatif::ProgressBar,
    batch_cb: &F,
) -> anyhow::Result<Option<TransferStats>> {
    if let Some(parent) = dest.parent().filter(|p| !p.exists()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory '{}'", parent.display()))?;
    }
    match crate::rename(src, dest) {
        Ok(()) => {
            if !pb.is_hidden() {
                pb.inc(collect_total_size(dest));
                batch_cb(pb.position());
            }
            Ok(Some(TransferStats {
                fast_path_dir_count: 1,
                ..Default::default()
            }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            log::debug!(
                "'{}' and '{}' are on different devices, falling back to recursive merge.",
                src.display(),
                dest.display(),
            );
            Ok(None)
        }
        Err(e) => {
            Err(e).with_context(|| format!("renaming '{}' to '{}'", src.display(), dest.display()))
        }
    }
}

fn merge_or_copy_recursive<F: Fn(u64)>(
    src: &Path,
    dest: &Path,
    ctx: &Ctx,
    pb: &indicatif::ProgressBar,
    batch_cb: &F,
) -> anyhow::Result<TransferStats> {
    let dest_meta = dir_dest_metadata(dest)?;
    if matches!(ctx.moc, MoveOrCopy::Move)
        && dest_meta.is_none()
        && let Some(stats) = rename_whole(src, dest, pb, batch_cb)?
    {
        return Ok(stats);
    }

    // A directory this merge creates gets the source's permissions and times once its
    // contents are in place. Taken now, since moving entries out changes the source's.
    let created_from = if dest_meta.is_some() {
        None
    } else {
        let src_meta = fs::metadata(src).with_context(|| format!("reading '{}'", src.display()))?;
        fs::create_dir_all(dest)
            .with_context(|| format!("creating directory '{}'", dest.display()))?;
        Some(src_meta)
    };

    let mut entries = fs::read_dir(src)
        .and_then(Iterator::collect::<std::io::Result<Vec<_>>>)
        .with_context(|| format!("reading directory '{}'", src.display()))?;
    entries.sort_by_key(fs::DirEntry::file_name);

    let mut stats = TransferStats::default();
    for entry in entries {
        let path = entry.path();
        let dest_entry = dest.join(entry.file_name());

        if ctx.ctrlc.load(Ordering::Relaxed) {
            log::error!(
                "{FAIL_MARK} Cancelled: {}",
                message_with_arrow(&path, &dest_entry, ctx.moc, true)
            );
            pb.abandon_with_message(
                format!("{FAIL_MARK} {}", pb.message())
                    .red()
                    .bold()
                    .to_string(),
            );
            return Err(crate::Cancelled.into());
        }

        // The entry's own type: symlinks are transferred as links, never followed.
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type of '{}'", path.display()))?;
        if file_type.is_dir() {
            stats += merge_or_copy_recursive(&path, &dest_entry, ctx, pb, batch_cb)?;
            if matches!(ctx.moc, MoveOrCopy::Move) {
                remove_emptied_dir(&path);
            }
        } else if file_type.is_file() {
            let src_meta = entry
                .metadata()
                .with_context(|| format!("reading '{}'", path.display()))?;
            let init_pos = pb.position();
            let file_stats = crate::file::transfer(
                &path,
                &src_meta,
                &dest_entry,
                |copied_bytes: u64| {
                    pb.set_position(init_pos + copied_bytes);
                    batch_cb(init_pos + copied_bytes);
                },
                ctx,
            )
            .with_context(|| message_with_arrow(&path, &dest_entry, ctx.moc, false))?;
            log::debug!(
                "Done: {}",
                message_with_arrow(&path, &dest_entry, ctx.moc, false)
            );
            // Snap to correct position after completion (handles fast-path
            // where rename/reflink succeeds without calling progress_cb).
            let final_pos = init_pos + src_meta.len();
            pb.set_position(final_pos);
            batch_cb(final_pos);
            stats += file_stats;
        } else {
            stats += crate::file::transfer_link_or_special(&path, &dest_entry, ctx)
                .with_context(|| message_with_arrow(&path, &dest_entry, ctx.moc, false))?;
        }
    }
    if let Some(src_meta) = created_from {
        fs::File::open(dest)
            .and_then(|dir| crate::file::copy_metadata(&src_meta, &dir))
            .with_context(|| format!("copying permissions and times to '{}'", dest.display()))?;
    }
    Ok(stats)
}

/// Remove a source directory that a move has emptied. A directory renamed away whole is
/// already gone, and one still holding entries keeps what was left in place and already
/// reported (such as skipped special files), so only other failures are warned about.
fn remove_emptied_dir(dir: &Path) {
    match fs::remove_dir(dir) {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            log::debug!("Leaving source directory '{}': {e}", dir.display());
        }
        Err(e) => log::warn!(
            "{FAIL_MARK} Could not remove source directory '{}': {e}",
            dir.display()
        ),
    }
}

/// Total size of the regular files under `dir`, without following symlinks.
pub(crate) fn collect_total_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| match entry.file_type() {
            Ok(t) if t.is_dir() => collect_total_size(&entry.path()),
            Ok(t) if t.is_file() => entry.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        assert_backdated, assert_error_with_msg, assert_file_copied, assert_file_moved, backdate,
        create_temp_file, entry_names, fail_fast_paths, hidden_multi_progress, noop_ctrlc,
    };
    use serial_test::serial;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn _merge_or_copy<Src: AsRef<Path>, Dest: AsRef<Path>>(
        src: Src,
        dest: Dest,
        moc: MoveOrCopy,
        force: bool,
    ) -> anyhow::Result<String> {
        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc,
            force,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        merge_or_copy(src, dest, None, |_| {}, &ctx).map(|(msg, _)| msg)
    }

    #[test]
    fn fails_when_source_does_not_exist() {
        let src_dir = tempdir().unwrap();
        let nonexistent = src_dir.path().join("nonexistent");
        let dest_dir = tempdir().unwrap();

        assert_error_with_msg(
            _merge_or_copy(&nonexistent, &dest_dir, MoveOrCopy::Move, false),
            "does not exist",
        );
    }

    #[test]
    fn fails_when_source_is_not_a_directory() {
        let work_dir = tempdir().unwrap();
        let src_file = create_temp_file(work_dir.path(), "file", "content");
        let dest_dir = tempdir().unwrap();

        assert_error_with_msg(
            _merge_or_copy(&src_file, &dest_dir, MoveOrCopy::Move, false),
            "not a directory",
        );
    }

    #[test]
    fn fails_when_dest_exists_but_is_not_a_directory() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file", "content");

        let work_dir = tempdir().unwrap();
        let dest_file = create_temp_file(work_dir.path(), "dest", "existing");

        assert_error_with_msg(
            _merge_or_copy(&src_dir, &dest_file, MoveOrCopy::Move, false),
            "not a directory",
        );
    }

    #[test]
    fn creates_dest_when_it_does_not_exist() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "content");

        let work_dir = tempdir().unwrap();
        let dest_dir = work_dir.path().join("new_dest");
        assert!(!dest_dir.exists());

        _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Move, false).unwrap();

        assert!(dest_dir.join("file1").exists());
    }

    #[test]
    fn copy_directory_fails_without_force_when_files_overlap() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "From source");

        let dest_dir = tempdir().unwrap();
        create_temp_file(dest_dir.path(), "file1", "From dest");

        assert_error_with_msg(
            _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Copy, false),
            "already exists",
        );
    }

    #[test]
    fn move_removes_source_directory() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "content");
        create_temp_file(src_dir.path(), "subdir/file2", "content2");
        let src_path = src_dir.path().to_path_buf();

        let dest_dir = tempdir().unwrap();
        _merge_or_copy(&src_path, &dest_dir, MoveOrCopy::Move, false).unwrap();

        assert!(
            !src_path.exists(),
            "Source directory should be removed after move"
        );
        assert!(dest_dir.path().join("file1").exists());
        assert!(dest_dir.path().join("subdir/file2").exists());
    }

    #[test]
    fn collect_total_size_empty() {
        let temp_dir = tempdir().unwrap();
        assert_eq!(collect_total_size(temp_dir.path()), 0);
    }

    #[test]
    fn collect_total_size_with_files() {
        let temp_dir = tempdir().unwrap();
        create_temp_file(temp_dir.path(), "file1", "abc");
        create_temp_file(temp_dir.path(), "subdir/file2", "defgh");
        assert_eq!(collect_total_size(temp_dir.path()), 8);
    }

    #[test]
    fn merge_directory_overwrites_existing_files_with_force() {
        let src_dir = tempdir().unwrap();
        let src_rel_paths = [
            "file1",
            "file2",
            "subdir/subfile1",
            "subdir/subfile2",
            "subdir/nested/nested_file",
        ];
        for path in src_rel_paths {
            create_temp_file(src_dir.path(), path, &format!("From source: {path}"));
        }

        let dest_dir = tempdir().unwrap();
        let dest_rel_paths = [
            "file1",
            "file3",
            "subdir/subfile1",
            "subdir/subfile3",
            "subdir/nested/nested_file",
        ];
        for path in dest_rel_paths {
            create_temp_file(dest_dir.path(), path, &format!("From dest: {path}"));
        }

        _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Move, true).unwrap();
        for path in src_rel_paths {
            let src_path = src_dir.path().join(path);
            let dest_path = dest_dir.path().join(path);
            assert_file_moved(&src_path, &dest_path, &format!("From source: {path}"));
        }
        for path in dest_rel_paths {
            let dest_path = dest_dir.path().join(path);
            assert!(
                dest_path.exists(),
                "File '{}' should exist",
                dest_path.display()
            );
        }
    }

    #[test]
    fn copy_directory_overwrites_existing_files_with_force() {
        let src_dir = tempdir().unwrap();
        let src_rel_paths = [
            "file1",
            "file2",
            "subdir/subfile1",
            "subdir/subfile2",
            "subdir/nested/nested_file",
        ];
        for path in src_rel_paths {
            create_temp_file(src_dir.path(), path, &format!("From source: {path}"));
        }

        let dest_dir = tempdir().unwrap();
        let dest_rel_paths = [
            "file1",
            "file3",
            "subdir/subfile1",
            "subdir/subfile3",
            "subdir/nested/nested_file",
        ];
        for path in dest_rel_paths {
            create_temp_file(dest_dir.path(), path, &format!("From dest: {path}"));
        }

        _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Copy, true).unwrap();
        for path in src_rel_paths {
            let src_path = src_dir.path().join(path);
            let dest_path = dest_dir.path().join(path);
            assert_file_copied(&src_path, &dest_path);
        }
        for path in dest_rel_paths {
            let dest_path = dest_dir.path().join(path);
            assert!(
                dest_path.exists(),
                "File '{}' should exist",
                dest_path.display()
            );
        }
    }

    #[test]
    fn merge_directory_succeeds_without_force_when_no_files_overlap() {
        let src_dir = tempdir().unwrap();
        let src_rel_paths = ["file1", "subdir/subfile1"];
        for path in src_rel_paths {
            create_temp_file(src_dir.path(), path, &format!("From source: {path}"));
        }

        let dest_dir = tempdir().unwrap();
        let dest_rel_paths = ["file2", "subdir/subfile2"];
        for path in dest_rel_paths {
            create_temp_file(dest_dir.path(), path, &format!("From dest: {path}"));
        }

        // force=false should work because no files overlap
        _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Move, false).unwrap();

        for path in src_rel_paths {
            let src_path = src_dir.path().join(path);
            let dest_path = dest_dir.path().join(path);
            assert_file_moved(&src_path, &dest_path, &format!("From source: {path}"));
        }
        for path in dest_rel_paths {
            let dest_path = dest_dir.path().join(path);
            assert!(
                dest_path.exists(),
                "File '{}' should exist",
                dest_path.display()
            );
        }
    }

    #[test]
    fn merge_directory_fails_without_force_when_files_overlap() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "From source");

        let dest_dir = tempdir().unwrap();
        create_temp_file(dest_dir.path(), "file1", "From dest");

        // force=false should fail because file1 exists in both
        let result = _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Move, false);

        assert!(result.is_err());
        assert!(format!("{:#}", result.unwrap_err()).contains("already exists"));
    }

    #[test]
    fn merge_preserves_empty_directories() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "content");
        fs::create_dir_all(src_dir.path().join("empty_dir")).unwrap();
        fs::create_dir_all(src_dir.path().join("subdir/empty_nested")).unwrap();

        let dest_dir = tempdir().unwrap();
        _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Move, false).unwrap();

        assert!(dest_dir.path().join("empty_dir").is_dir());
        assert!(dest_dir.path().join("subdir/empty_nested").is_dir());
        assert!(!src_dir.path().exists());
    }

    #[test]
    fn move_to_nonexistent_dest_uses_fast_path() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "content1");
        create_temp_file(src_dir.path(), "subdir/file2", "content2");

        let work_dir = tempdir().unwrap();
        let dest_dir = work_dir.path().join("new_dest");

        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force: false,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        let (msg, stats) = merge_or_copy(&src_dir, &dest_dir, None, |_| {}, &ctx).unwrap();

        assert!(msg.contains("Renamed"));
        assert!(msg.contains("directory"));
        assert_eq!(stats.fast_path_dir_count, 1);
        assert_eq!(stats.fast_path_file_count, 0);
        assert_eq!(stats.io_bytes, 0);
        assert!(!src_dir.path().exists());
        assert!(dest_dir.join("file1").exists());
        assert!(dest_dir.join("subdir/file2").exists());
    }

    #[test]
    fn merge_renames_non_overlapping_subdirs() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "overlap/src_file", "from src");
        create_temp_file(src_dir.path(), "unique_src/file1", "content1");
        create_temp_file(src_dir.path(), "unique_src/nested/file2", "content2");

        let dest_dir = tempdir().unwrap();
        create_temp_file(dest_dir.path(), "overlap/dest_file", "from dest");

        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force: false,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        let (_, stats) = merge_or_copy(&src_dir, &dest_dir, None, |_| {}, &ctx).unwrap();

        // unique_src/ was renamed wholesale
        assert_eq!(stats.fast_path_dir_count, 1);
        assert!(dest_dir.path().join("unique_src/file1").exists());
        assert!(dest_dir.path().join("unique_src/nested/file2").exists());
        // overlap/ was merged individually
        assert!(dest_dir.path().join("overlap/src_file").exists());
        assert!(dest_dir.path().join("overlap/dest_file").exists());
        assert!(!src_dir.path().exists());
    }

    #[test]
    fn merge_fails_when_source_file_meets_dest_dir() {
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let src_dir = tempdir().unwrap();
            let src_file = create_temp_file(src_dir.path(), "foo", "from source");
            let dest_dir = tempdir().unwrap();
            create_temp_file(dest_dir.path(), "foo/existing", "from dest");

            assert_error_with_msg(
                _merge_or_copy(&src_dir, &dest_dir, moc, true),
                "already exists and is not a file",
            );
            assert!(
                !dest_dir.path().join("foo/foo").exists(),
                "Source file must not be nested inside the same-named dest directory"
            );
            assert_eq!(fs::read_to_string(&src_file).unwrap(), "from source");
        }
    }

    #[test]
    fn merge_fails_when_source_dir_meets_dest_file() {
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let src_dir = tempdir().unwrap();
            let src_file = create_temp_file(src_dir.path(), "foo/inner", "from source");
            let dest_dir = tempdir().unwrap();
            let dest_file = create_temp_file(dest_dir.path(), "foo", "from dest");

            assert_error_with_msg(
                _merge_or_copy(&src_dir, &dest_dir, moc, true),
                "already exists and is not a directory",
            );
            assert_eq!(fs::read_to_string(&dest_file).unwrap(), "from dest");
            assert_eq!(fs::read_to_string(&src_file).unwrap(), "from source");
        }
    }

    #[test]
    fn merge_onto_itself_keeps_files_even_with_force() {
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let dir = tempdir().unwrap();
            let one = create_temp_file(dir.path(), "one", "1");
            let two = create_temp_file(dir.path(), "sub/two", "2");

            assert_error_with_msg(_merge_or_copy(&dir, &dir, moc, true), "into itself");
            assert_eq!(fs::read_to_string(&one).unwrap(), "1");
            assert_eq!(fs::read_to_string(&two).unwrap(), "2");
        }
    }

    #[test]
    fn merge_into_own_subdir_fails() {
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let src_dir = tempdir().unwrap();
            let file = create_temp_file(src_dir.path(), "file", "content");
            fs::create_dir(src_dir.path().join("sub")).unwrap();

            for dest in ["sub", "sub/new/deeper"] {
                assert_error_with_msg(
                    _merge_or_copy(&src_dir, src_dir.path().join(dest), moc, false),
                    "into itself",
                );
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), "content");
            let sub_entries = fs::read_dir(src_dir.path().join("sub")).unwrap().count();
            assert_eq!(sub_entries, 0, "Nothing should be written into the subdir");
        }
    }

    #[test]
    fn copy_to_sibling_sharing_name_prefix_succeeds() {
        let work_dir = tempdir().unwrap();
        let src_dir = work_dir.path().join("a");
        create_temp_file(&src_dir, "file", "content");

        _merge_or_copy(
            &src_dir,
            work_dir.path().join("a-copy"),
            MoveOrCopy::Copy,
            false,
        )
        .unwrap();
        assert_file_copied(src_dir.join("file"), work_dir.path().join("a-copy/file"));
    }

    #[test]
    fn copy_preserves_empty_directories() {
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file1", "content");
        fs::create_dir_all(src_dir.path().join("empty_dir")).unwrap();

        let dest_dir = tempdir().unwrap();
        _merge_or_copy(&src_dir, &dest_dir, MoveOrCopy::Copy, false).unwrap();

        assert!(dest_dir.path().join("empty_dir").is_dir());
        assert!(src_dir.path().join("empty_dir").is_dir());
    }

    fn is_symlink(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    }

    #[test]
    fn merge_does_not_follow_symlinked_dir_out_of_source_tree() {
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let work_dir = tempdir().unwrap();
            let outside = create_temp_file(work_dir.path(), "outside/data", "precious");
            let src_dir = work_dir.path().join("src");
            fs::create_dir(&src_dir).unwrap();
            symlink("../outside", src_dir.join("linked")).unwrap();
            let dest_dir = work_dir.path().join("dest");
            create_temp_file(&dest_dir, "linked/existing", "from dest");

            assert_error_with_msg(
                _merge_or_copy(&src_dir, &dest_dir, moc, true),
                "already exists and is not a file",
            );
            assert_eq!(fs::read_to_string(&outside).unwrap(), "precious");
            assert!(!dest_dir.join("linked/data").exists());
            assert!(is_symlink(&src_dir.join("linked")));
        }
    }

    #[test]
    fn merge_transfers_symlinks_as_links() {
        let links = [
            ("dangling", "/nonexistent/target"),
            ("loop", "."),
            ("sub/to_file", "file"),
        ];
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let src_dir = tempdir().unwrap();
            create_temp_file(src_dir.path(), "file", "content");
            create_temp_file(src_dir.path(), "sub/file", "content");
            for (name, target) in links {
                symlink(target, src_dir.path().join(name)).unwrap();
            }
            // An existing dest makes the merge visit entries one by one.
            let dest_dir = tempdir().unwrap();

            _merge_or_copy(&src_dir, &dest_dir, moc, false).unwrap();
            for (name, target) in links {
                let dest_link = dest_dir.path().join(name);
                assert!(is_symlink(&dest_link), "{name} should be a symlink");
                assert_eq!(fs::read_link(&dest_link).unwrap(), Path::new(target));
                let src_kept = is_symlink(&src_dir.path().join(name));
                assert_eq!(src_kept, matches!(moc, MoveOrCopy::Copy));
            }
            assert!(dest_dir.path().join("file").is_file());
        }
    }

    #[test]
    fn merge_refuses_to_replace_dangling_dest_symlink_without_force() {
        for moc in [MoveOrCopy::Move, MoveOrCopy::Copy] {
            let src_dir = tempdir().unwrap();
            create_temp_file(src_dir.path(), "a", "content");
            let dest_dir = tempdir().unwrap();
            symlink("/nonexistent", dest_dir.path().join("a")).unwrap();

            assert_error_with_msg(
                _merge_or_copy(&src_dir, &dest_dir, moc, false),
                "already exists (use -f to overwrite)",
            );
            assert!(is_symlink(&dest_dir.path().join("a")));
        }
    }

    #[test]
    fn merge_moves_special_files_and_copy_skips_them() {
        use std::os::unix::fs::FileTypeExt;
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file", "content");
        let _listener =
            std::os::unix::net::UnixListener::bind(src_dir.path().join("sock")).unwrap();

        let copy_dest = tempdir().unwrap();
        _merge_or_copy(&src_dir, &copy_dest, MoveOrCopy::Copy, false).unwrap();
        assert_file_copied(src_dir.path().join("file"), copy_dest.path().join("file"));
        assert!(fs::symlink_metadata(copy_dest.path().join("sock")).is_err());

        let move_dest = tempdir().unwrap();
        _merge_or_copy(&src_dir, &move_dest, MoveOrCopy::Move, false).unwrap();
        let moved = fs::symlink_metadata(move_dest.path().join("sock")).unwrap();
        assert!(moved.file_type().is_socket());
        assert!(!src_dir.path().exists());
    }

    #[test]
    fn collect_total_size_does_not_follow_symlinks() {
        let dir = tempdir().unwrap();
        create_temp_file(dir.path(), "file", "abc");
        let outside = tempdir().unwrap();
        let big = create_temp_file(outside.path(), "big", "0123456789");
        symlink(outside.path(), dir.path().join("dir_link")).unwrap();
        symlink(&big, dir.path().join("file_link")).unwrap();

        assert_eq!(collect_total_size(dir.path()), 3);
    }

    fn merge_with_stats(src: &Path, dest: &Path, moc: MoveOrCopy) -> anyhow::Result<TransferStats> {
        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc,
            force: false,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        merge_or_copy(src, dest, None, |_| {}, &ctx).map(|(_, stats)| stats)
    }

    #[test]
    fn move_dir_across_devices_copies_every_file_and_removes_source() {
        let _cross_device = fail_fast_paths(libc::EXDEV);
        let src_dir = tempdir().unwrap();
        let rel_paths = ["file1", "sub/file2", "sub/nested/file3"];
        for path in rel_paths {
            create_temp_file(src_dir.path(), path, path);
        }
        let work_dir = tempdir().unwrap();
        let dest_dir = work_dir.path().join("dest");

        let stats = merge_with_stats(src_dir.path(), &dest_dir, MoveOrCopy::Move).unwrap();
        for path in rel_paths {
            assert_file_moved(src_dir.path().join(path), dest_dir.join(path), path);
        }
        assert!(!src_dir.path().exists());
        assert_eq!(stats.fast_path_dir_count + stats.fast_path_file_count, 0);
        assert_eq!(stats.io_bytes, 30);
        assert_eq!(entry_names(&dest_dir), ["file1", "sub"]);
    }

    #[test]
    #[serial]
    fn same_device_resolves_missing_relative_dest_in_current_dir() {
        let work_dir = tempdir().unwrap();
        std::env::set_current_dir(&work_dir).unwrap();
        fs::create_dir("src").unwrap();

        assert!(same_device(Path::new("src"), Path::new("newname")));
        assert!(same_device(Path::new("src"), Path::new("new/deeper")));
    }

    #[test]
    fn move_succeeds_when_emptied_source_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return; // root can remove entries from a read-only directory
        }
        let work_dir = tempdir().unwrap();
        let parent = work_dir.path().join("parent");
        let src_file = create_temp_file(&parent, "src/file", "content");
        let src_dir = parent.join("src");
        let dest_dir = tempdir().unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();

        let result = merge_with_stats(&src_dir, dest_dir.path(), MoveOrCopy::Move);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();

        result.unwrap();
        assert_file_moved(&src_file, dest_dir.path().join("file"), "content");
        assert!(
            src_dir.is_dir(),
            "The emptied source stays when it can't be removed"
        );
    }

    #[test]
    fn ctrl_c_during_a_merge_cancels_it() {
        let src_dir = tempdir().unwrap();
        let src_file = create_temp_file(src_dir.path(), "file", "content");
        let dest_dir = tempdir().unwrap();

        let mp = hidden_multi_progress();
        let ctrlc = std::sync::atomic::AtomicBool::new(true);
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force: false,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        let err = merge_or_copy(&src_dir, &dest_dir, None, |_| {}, &ctx).unwrap_err();
        assert!(
            err.chain()
                .any(<dyn std::error::Error>::is::<crate::Cancelled>)
        );
        assert_eq!(fs::read_to_string(&src_file).unwrap(), "content");
        assert!(entry_names(dest_dir.path()).is_empty());
    }

    #[test]
    fn merge_gives_created_dirs_the_source_mode_and_times() {
        for (moc, errno) in [
            (MoveOrCopy::Move, Some(libc::EXDEV)),
            (MoveOrCopy::Copy, None),
        ] {
            let _fast_paths = errno.map(fail_fast_paths);
            let src_dir = tempdir().unwrap();
            let src_file = create_temp_file(src_dir.path(), "sub/file", "content");
            backdate(&src_file, 0o640);
            backdate(&src_dir.path().join("sub"), 0o750);
            let work_dir = tempdir().unwrap();
            let dest_dir = work_dir.path().join("dest");

            merge_with_stats(src_dir.path(), &dest_dir, moc).unwrap();
            assert_backdated(&dest_dir.join("sub"), 0o750, false);
            assert_backdated(&dest_dir.join("sub/file"), 0o640, true);
        }
    }

    #[test]
    fn move_symlink_across_devices_recreates_it() {
        let _cross_device = fail_fast_paths(libc::EXDEV);
        let src_dir = tempdir().unwrap();
        symlink("/nonexistent/target", src_dir.path().join("link")).unwrap();
        let dest_dir = tempdir().unwrap();

        merge_with_stats(src_dir.path(), dest_dir.path(), MoveOrCopy::Move).unwrap();
        let dest_link = dest_dir.path().join("link");
        assert!(is_symlink(&dest_link));
        assert_eq!(
            fs::read_link(&dest_link).unwrap(),
            Path::new("/nonexistent/target")
        );
        assert!(!src_dir.path().exists());
    }

    #[test]
    fn move_special_file_across_devices_leaves_it_in_place() {
        let _cross_device = fail_fast_paths(libc::EXDEV);
        let src_dir = tempdir().unwrap();
        create_temp_file(src_dir.path(), "file", "content");
        let _listener =
            std::os::unix::net::UnixListener::bind(src_dir.path().join("sock")).unwrap();
        let dest_dir = tempdir().unwrap();

        merge_with_stats(src_dir.path(), dest_dir.path(), MoveOrCopy::Move).unwrap();
        assert_eq!(entry_names(dest_dir.path()), ["file"]);
        assert_eq!(entry_names(src_dir.path()), ["sock"]);
    }
}

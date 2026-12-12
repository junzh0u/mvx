use anyhow::{Context, bail, ensure};
use colored::Colorize;
use log::LevelFilter;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub mod cli;
mod dir;
mod file;

#[derive(Debug, Clone, Copy)]
pub enum SourceKind {
    File,
    Dir,
}

impl SourceKind {
    #[must_use]
    pub(crate) fn done_arrow(self) -> colored::ColoredString {
        match self {
            Self::File => "→",
            Self::Dir => "↣",
        }
        .green()
        .bold()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum MoveOrCopy {
    Move,
    Copy,
}

impl MoveOrCopy {
    #[must_use]
    pub const fn arrow(&self) -> &'static str {
        match self {
            Self::Move => "->",
            Self::Copy => "=>",
        }
    }

    #[must_use]
    pub const fn progress_chars(&self) -> &'static str {
        match self {
            Self::Move => "->-",
            Self::Copy => "=>=",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TransferStats {
    pub io_bytes: u64,
    pub fast_path_file_count: u64,
    pub fast_path_dir_count: u64,
}

impl TransferStats {
    /// Format fast-path counts as e.g. "1 directory", "3 files", "1 directory + 3 files".
    /// Returns `None` when both counts are zero.
    #[must_use]
    fn fast_path_summary(self) -> Option<String> {
        if self.fast_path_file_count == 0 && self.fast_path_dir_count == 0 {
            return None;
        }
        let mut parts = Vec::new();
        if self.fast_path_dir_count > 0 {
            let noun = if self.fast_path_dir_count == 1 {
                "directory"
            } else {
                "directories"
            };
            parts.push(format!("{} {noun}", self.fast_path_dir_count));
        }
        if self.fast_path_file_count > 0 {
            let noun = if self.fast_path_file_count == 1 {
                "file"
            } else {
                "files"
            };
            parts.push(format!("{} {noun}", self.fast_path_file_count));
        }
        Some(parts.join(" + "))
    }
}

impl std::ops::AddAssign for TransferStats {
    fn add_assign(&mut self, rhs: Self) {
        self.io_bytes += rhs.io_bytes;
        self.fast_path_file_count += rhs.fast_path_file_count;
        self.fast_path_dir_count += rhs.fast_path_dir_count;
    }
}

pub struct Ctx<'a> {
    pub moc: MoveOrCopy,
    pub force: bool,
    pub dry_run: bool,
    pub batch_size: usize,
    pub mp: &'a indicatif::MultiProgress,
    pub ctrlc: &'a AtomicBool,
}

impl Ctx<'_> {
    /// Print a completion line: above the progress bars on a terminal, or straight to
    /// stderr when they are hidden because stderr isn't one. Quiet mode (`-q`), which
    /// lowers logging below info, prints nothing.
    fn print_done(&self, line: &str) -> std::io::Result<()> {
        if !log::log_enabled!(log::Level::Info) {
            return Ok(());
        }
        if self.mp.is_hidden() {
            writeln!(std::io::stderr(), "{line}")
        } else {
            self.mp.println(line)
        }
    }

    /// Dim the detail text when in a batch (batch summary is the primary output).
    #[must_use]
    pub fn maybe_dim(&self, s: String) -> String {
        if self.batch_size > 1 {
            s.dimmed().to_string()
        } else {
            s
        }
    }

    /// Format a completion message for a file or directory operation.
    #[must_use]
    pub(crate) fn done_message<Src: AsRef<Path>, Dest: AsRef<Path>>(
        &self,
        kind: SourceKind,
        stats: TransferStats,
        elapsed: std::time::Duration,
        src: Src,
        dest: Dest,
    ) -> String {
        let detail = format!(
            "{}: {}",
            self.done_stats(kind, stats, elapsed),
            message_with_arrow(src, dest, self.moc, true),
        );
        format!("{} {}", kind.done_arrow(), self.maybe_dim(detail))
    }

    #[must_use]
    fn done_stats(
        &self,
        kind: SourceKind,
        stats: TransferStats,
        elapsed: std::time::Duration,
    ) -> String {
        let verb = match (self.moc, kind) {
            (MoveOrCopy::Move, SourceKind::File) => "Moved",
            (MoveOrCopy::Move, SourceKind::Dir) => "Merged",
            (MoveOrCopy::Copy, _) => "Copied",
        };

        let fast_parts = stats.fast_path_summary();

        let duration = if elapsed.as_secs() > 0 {
            format!(" in {}", indicatif::HumanDuration(elapsed))
        } else {
            String::new()
        };

        if stats.io_bytes > 0 {
            let fast_suffix = if let Some(summary) = &fast_parts {
                let label = match self.moc {
                    MoveOrCopy::Move => "renamed",
                    MoveOrCopy::Copy => "reflinked",
                };
                format!(", {summary} {label}")
            } else {
                String::new()
            };
            format!(
                "{verb} {}{duration}{}{fast_suffix}",
                indicatif::HumanBytes(stats.io_bytes),
                human_speed(stats.io_bytes, elapsed),
            )
        } else if let Some(summary) = &fast_parts {
            let label = match self.moc {
                MoveOrCopy::Move => "Renamed",
                MoveOrCopy::Copy => "Reflinked",
            };
            format!("{label} {summary}{duration}")
        } else {
            format!("{verb}{duration}")
        }
    }
}

#[must_use]
pub fn init_logging(level_filter: LevelFilter) -> indicatif::MultiProgress {
    let mp = indicatif::MultiProgress::new();
    if level_filter < LevelFilter::Info {
        mp.set_draw_target(indicatif::ProgressDrawTarget::hidden());
    }
    let mp_clone = mp.clone();

    env_logger::Builder::new()
        .filter_level(level_filter)
        .format(move |buf, record| {
            let ts = chrono::Local::now().to_rfc3339().bold();

            let file_and_line = format!(
                "[{}:{}]",
                record
                    .file()
                    .map(Path::new)
                    .and_then(Path::file_name)
                    .unwrap_or_default()
                    .display(),
                record.line().unwrap_or(0),
            )
            .italic();
            let level = match record.level() {
                log::Level::Error => "ERROR".red(),
                log::Level::Warn => "WARN ".yellow(),
                log::Level::Info => "INFO ".green(),
                log::Level::Debug => "DEBUG".blue(),
                log::Level::Trace => "TRACE".magenta(),
            }
            .bold();

            let msg = format!("{ts} {file_and_line:12} {level} {}", record.args());
            if mp_clone.is_hidden() {
                writeln!(buf, "{msg}")
            } else {
                mp_clone.println(msg)
            }
        })
        .init();

    mp
}

fn validate_sources(srcs: &[&Path], dest: &Path, moc: MoveOrCopy) -> anyhow::Result<SourceKind> {
    let mut all_files = true;
    let mut all_dirs = true;
    for src in srcs {
        // A move takes a symlink itself, as `mv` does, whatever it points to.
        let moved_link = matches!(moc, MoveOrCopy::Move) && src.is_symlink();
        if moved_link || src.is_file() {
            all_dirs = false;
        } else if src.is_dir() {
            all_files = false;
        } else {
            bail!(
                "Source path '{}' is neither a file nor directory.",
                src.display()
            );
        }
    }

    if srcs.len() > 1 {
        ensure!(
            all_files || all_dirs,
            "When there are multiple sources, they must be all files or all directories.",
        );
        // run_batch creates a missing destination once past the dry-run check.
        if !dest.is_dir() {
            ensure!(
                all_dirs || dest.to_string_lossy().ends_with('/'),
                "When there are multiple file sources, the destination must be a directory or end with '/'."
            );
            ensure!(
                !dest.exists(),
                "Destination '{}' exists and is not a directory",
                dest.display()
            );
        }
    }

    Ok(if all_files {
        SourceKind::File
    } else {
        SourceKind::Dir
    })
}

/// Move or copy one source. `size` is its total size when the batch progress bar
/// tracks it, which also spares a directory merge from measuring it again.
fn process_source(
    src: &Path,
    kind: SourceKind,
    dest: &Path,
    batch_pb: &indicatif::ProgressBar,
    base: u64,
    size: Option<u64>,
    ctx: &Ctx,
) -> anyhow::Result<(String, TransferStats)> {
    let progress = move |bytes: u64| {
        if size.is_some() {
            batch_pb.set_position(base + bytes);
        }
    };
    match kind {
        SourceKind::File => file::move_or_copy(src, dest, progress, ctx),
        SourceKind::Dir => dir::merge_or_copy(src, dest, size, progress, ctx),
    }
}

/// Print what a run would do and every problem that would stop it, changing nothing.
/// Each source is checked against the destination as it is now, so a clash between two
/// sources that would put the same name in one place goes unnoticed.
fn dry_run(srcs: &[&Path], kind: SourceKind, dest: &Path, ctx: &Ctx) -> anyhow::Result<()> {
    let mut problems = 0;
    for src in srcs {
        let action = match (ctx.moc, kind) {
            (MoveOrCopy::Move, SourceKind::Dir) => "merge",
            (MoveOrCopy::Move, SourceKind::File) => "move",
            (MoveOrCopy::Copy, _) => "copy",
        };
        println!("Would {action} '{}' to '{}'", src.display(), dest.display());
        let found = match kind {
            SourceKind::File => file::preview(src, dest, ctx).into_iter().collect(),
            SourceKind::Dir => dir::preview(src, dest, ctx),
        };
        for problem in &found {
            println!("  {FAIL_MARK} {problem:#}");
        }
        problems += found.len();
    }
    ensure!(
        problems == 0,
        "Dry run found {problems} problem{} that would stop the run",
        if problems == 1 { "" } else { "s" }
    );
    Ok(())
}

/// Move or copy each of `srcs` to `dest`, merging directories.
///
/// # Errors
///
/// Will return `Err` if move/merge fails for any reason, and an error whose chain holds
/// [`Cancelled`] when Ctrl-C stops the run.
pub fn run_batch<Src: AsRef<Path>, Srcs: AsRef<[Src]>, Dest: AsRef<Path>>(
    srcs: Srcs,
    dest: Dest,
    ctx: &Ctx,
) -> anyhow::Result<()> {
    let srcs = srcs
        .as_ref()
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect::<Vec<_>>();
    let dest = dest.as_ref();
    log::trace!(
        "run_batch('{:?}', '{}', {:?})",
        srcs.iter().map(|s| s.display()).collect::<Vec<_>>(),
        dest.display(),
        ctx.moc,
    );

    let kind = validate_sources(&srcs, dest, ctx.moc)?;

    if ctx.dry_run {
        return dry_run(&srcs, kind, dest, ctx);
    }

    let n = srcs.len();
    if n > 1 && !dest.is_dir() {
        std::fs::create_dir_all(dest)
            .with_context(|| format!("creating destination directory '{}'", dest.display()))?;
    }
    // Only a batch has a progress bar of its own to size. A directory moved within one
    // device is a single rename, too fast to need one.
    let sizes: Vec<Option<u64>> = srcs
        .iter()
        .map(|s| {
            let renamed = matches!((ctx.moc, kind), (MoveOrCopy::Move, SourceKind::Dir))
                && dir::same_device(s, dest);
            (n > 1 && !renamed).then(|| source_size(s, kind, ctx.moc))
        })
        .collect();
    let batch_pb = if n > 1 {
        let total = sizes.iter().flatten().sum();
        ctx.mp.add(bytes_progress_bar(total, "blue", ctx.moc))
    } else {
        indicatif::ProgressBar::hidden()
    };

    let batch_timer = std::time::Instant::now();
    let mut cumulative: u64 = 0;
    let mut batch_stats = TransferStats::default();
    for (i, src) in srcs.iter().enumerate() {
        if ctx.ctrlc.load(Ordering::Relaxed) {
            log::error!(
                "{FAIL_MARK} Cancelled: {}",
                message_with_arrow(src, dest, ctx.moc, true)
            );
            batch_pb.abandon();
            return Err(Cancelled.into());
        }

        let up_next = srcs
            .get(i + 1)
            .map(|s| {
                format!(
                    " Up Next: {}",
                    s.file_name().unwrap_or(s.as_os_str()).to_string_lossy()
                )
                .dimmed()
            })
            .unwrap_or_default();
        batch_pb.set_message(format!("[{}/{}]{up_next}", i + 1, n));

        let (msg, stats) = process_source(src, kind, dest, &batch_pb, cumulative, sizes[i], ctx)
            .with_context(|| message_with_arrow(src, dest, ctx.moc, false))?;
        batch_stats += stats;

        cumulative += sizes[i].unwrap_or(0);
        batch_pb.set_position(cumulative);
        ctx.print_done(&msg)?;
    }
    batch_pb.finish_and_clear();

    if n > 1 {
        ctx.print_done(&format!(
            "{} {}",
            kind.done_arrow(),
            ctx.done_stats(kind, batch_stats, batch_timer.elapsed()),
        ))?;
    }

    Ok(())
}

/// # Errors
///
/// Will return `Err` if can not register Ctrl-C handler.
pub fn ctrlc_flag() -> anyhow::Result<Arc<AtomicBool>> {
    let flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&flag);
    let already_pressed = AtomicBool::new(false);
    ctrlc::set_handler(move || {
        if already_pressed.swap(true, Ordering::Relaxed) {
            log::warn!("{FAIL_MARK} Ctrl-C again, force exiting...");
            file::remove_partial();
            // Use _exit() to terminate immediately without running atexit handlers
            // or destructors, which can deadlock (e.g. indicatif's render thread).
            unsafe { libc::_exit(130) };
        }
        log::warn!(
            "{FAIL_MARK} Ctrl-C detected, finishing current file... (press again to force exit)"
        );
        flag_clone.store(true, Ordering::Relaxed);
    })?;

    Ok(flag)
}

fn bytes_progress_bar(size: u64, color: &str, moc: MoveOrCopy) -> indicatif::ProgressBar {
    let template = format!(
        "{{total_bytes:>11}} [{{bar:40.{color}/white}}] {{bytes:<11}} ({{bytes_per_sec:>13}}, ETA: {{eta_precise}} ) {{prefix}} {{wide_msg}}"
    );
    let style = indicatif::ProgressStyle::with_template(&template)
        .unwrap()
        .progress_chars(moc.progress_chars());
    indicatif::ProgressBar::new(size).with_style(style)
}

fn item_progress_bar<Src: AsRef<Path>, Dest: AsRef<Path>>(
    size: u64,
    kind: SourceKind,
    src: Src,
    dest: Dest,
    moc: MoveOrCopy,
) -> indicatif::ProgressBar {
    let color = match kind {
        SourceKind::File => "green",
        SourceKind::Dir => "cyan",
    };
    bytes_progress_bar(size, color, moc).with_message(message_with_arrow(src, dest, moc, true))
}

fn source_size(src: &Path, kind: SourceKind, moc: MoveOrCopy) -> u64 {
    match (kind, moc) {
        // A move takes a symlink itself.
        (SourceKind::File, MoveOrCopy::Move) => {
            std::fs::symlink_metadata(src).map_or(0, |m| m.len())
        }
        (SourceKind::File, MoveOrCopy::Copy) => std::fs::metadata(src).map_or(0, |m| m.len()),
        (SourceKind::Dir, _) => dir::collect_total_size(src),
    }
}

pub const FAIL_MARK: &str = "✗";

/// The error a run stops with after Ctrl-C, once the current file is done. The
/// cancellation is reported where it happens; the CLI exits with status 130.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled by Ctrl-C")
    }
}

impl std::error::Error for Cancelled {}

/// `fs::rename`, which tests can make fail (see `tests::fail_fast_paths`).
pub(crate) fn rename(src: &Path, dest: &Path) -> std::io::Result<()> {
    injected_fast_path_error()?;
    std::fs::rename(src, dest)
}

/// `reflink_copy::reflink`, which tests can make fail (see `tests::fail_fast_paths`).
pub(crate) fn reflink(src: &Path, dest: &Path) -> std::io::Result<()> {
    injected_fast_path_error()?;
    reflink_copy::reflink(src, dest)
}

#[cfg(not(test))]
#[allow(clippy::unnecessary_wraps)]
#[inline]
fn injected_fast_path_error() -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
fn injected_fast_path_error() -> std::io::Result<()> {
    tests::FAST_PATH_ERRNO.with(|errno| {
        errno
            .get()
            .map_or(Ok(()), |e| Err(std::io::Error::from_raw_os_error(e)))
    })
}

pub(crate) fn human_speed(bytes: u64, elapsed: std::time::Duration) -> String {
    let millis = elapsed.as_millis();
    if millis == 0 {
        return String::new();
    }
    let bps = u64::try_from(u128::from(bytes) * 1000 / millis).unwrap_or(u64::MAX);
    format!(" ({}/s)", indicatif::HumanBytes(bps))
}

fn message_with_arrow<Src: AsRef<Path>, Dest: AsRef<Path>>(
    src: Src,
    dest: Dest,
    moc: MoveOrCopy,
    styled: bool,
) -> String {
    let (src, dest) = (src.as_ref(), dest.as_ref());
    let arrow = moc.arrow();

    let src_parts: Vec<_> = src.components().collect();
    let dest_parts: Vec<_> = dest.components().collect();

    let mut prefix_len = src_parts
        .iter()
        .zip(dest_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();
    // Don't factor out a root-only prefix — absorb "/" into the diffs
    if prefix_len == 1
        && matches!(
            src_parts[0],
            std::path::Component::RootDir | std::path::Component::Prefix(_)
        )
    {
        prefix_len = 0;
    }

    let src_rest = &src_parts[prefix_len..];
    let dest_rest = &dest_parts[prefix_len..];

    // Find common suffix. An empty diff on one side is rendered as "."
    // so the suffix still factors when one path is a sub-path of the other.
    let suffix_len = src_rest
        .iter()
        .rev()
        .zip(dest_rest.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    if prefix_len == 0 && suffix_len == 0 {
        return format!("{} {arrow} {}", src.display(), dest.display());
    }

    let prefix: PathBuf = src_parts[..prefix_len].iter().collect();
    let src_diff: PathBuf = src_parts[prefix_len..src_parts.len() - suffix_len]
        .iter()
        .collect();
    let dest_diff: PathBuf = dest_parts[prefix_len..dest_parts.len() - suffix_len]
        .iter()
        .collect();
    let suffix: PathBuf = src_parts[src_parts.len() - suffix_len..].iter().collect();

    let path_or_dot = |p: &Path| {
        if p.as_os_str().is_empty() {
            ".".to_string()
        } else {
            p.display().to_string()
        }
    };
    let src_diff_str = path_or_dot(&src_diff);
    let dest_diff_str = path_or_dot(&dest_diff);

    let prefix_str = prefix.display().to_string();
    let sep = if prefix_str.ends_with('/') { "" } else { "/" };

    if styled {
        let dim = |s: &str| s.dimmed().to_string();
        let diff = format!(
            "{} {} {arrow} {} {}",
            dim("{"),
            src_diff_str.magenta(),
            dest_diff_str.green(),
            dim("}")
        );
        let italic = |s: &str| s.italic().to_string();
        match (prefix_len > 0, suffix_len > 0) {
            (true, true) => {
                format!(
                    "{}{}{diff}{}",
                    dim(&prefix_str),
                    dim(sep),
                    italic(&format!("/{}", suffix.display()))
                )
            }
            (true, false) => format!("{}{}{diff}", dim(&prefix_str), dim(sep)),
            (false, true) => format!("{diff}{}", italic(&format!("/{}", suffix.display()))),
            (false, false) => unreachable!(),
        }
    } else {
        let diff = format!("{{ {src_diff_str} {arrow} {dest_diff_str} }}");
        match (prefix_len > 0, suffix_len > 0) {
            (true, true) => format!("{prefix_str}{sep}{diff}/{}", suffix.display()),
            (true, false) => format!("{prefix_str}{sep}{diff}"),
            (false, true) => format!("{diff}/{}", suffix.display()),
            (false, false) => unreachable!(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    thread_local! {
        /// The OS error that `rename` and `reflink` fail with on this test's thread.
        pub(crate) static FAST_PATH_ERRNO: Cell<Option<i32>> = const { Cell::new(None) };
    }

    /// Restores the fast paths when dropped.
    pub(crate) struct FastPathFailure;

    impl Drop for FastPathFailure {
        fn drop(&mut self) {
            FAST_PATH_ERRNO.with(|errno| errno.set(None));
        }
    }

    /// Make rename and reflink fail with `errno` on the current thread until the returned
    /// guard drops. `libc::EXDEV` exercises the cross-device copy fallback.
    pub(crate) fn fail_fast_paths(errno: i32) -> FastPathFailure {
        FAST_PATH_ERRNO.with(|e| e.set(Some(errno)));
        FastPathFailure
    }

    /// Names of the entries in `dir`, sorted.
    pub(crate) fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn secs_after_epoch(secs: u64) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    /// Give the file or directory at `path` the permissions `mode` and fixed past
    /// access and modification times, which `assert_backdated` checks for.
    pub(crate) fn backdate(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let times = fs::FileTimes::new()
            .set_accessed(secs_after_epoch(1_500_000_000))
            .set_modified(secs_after_epoch(1_600_000_000));
        fs::File::open(path).unwrap().set_times(times).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Check that `path` has the permissions `mode` and the modification time `backdate`
    /// gives, plus its access time when `with_atime`. A directory's access time can
    /// legitimately move: the size scan before a copy reads the source directory.
    pub(crate) fn assert_backdated(path: &Path, mode: u32, with_atime: bool) {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path).unwrap();
        let shown = path.display();
        assert_eq!(meta.permissions().mode() & 0o7777, mode, "mode of {shown}");
        let modified = meta.modified().unwrap();
        assert_eq!(
            modified,
            secs_after_epoch(1_600_000_000),
            "mtime of {shown}"
        );
        if with_atime {
            let accessed = meta.accessed().unwrap();
            assert_eq!(
                accessed,
                secs_after_epoch(1_500_000_000),
                "atime of {shown}"
            );
        }
    }

    pub(crate) fn noop_ctrlc() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    pub(crate) fn hidden_multi_progress() -> indicatif::MultiProgress {
        indicatif::MultiProgress::with_draw_target(indicatif::ProgressDrawTarget::hidden())
    }

    pub(crate) fn create_temp_file<P: AsRef<Path>>(dir: P, name: &str, content: &str) -> PathBuf {
        let path = dir.as_ref().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        path
    }

    pub(crate) fn assert_file_moved<Src: AsRef<Path>, Dest: AsRef<Path>>(
        src_path: Src,
        dest_path: Dest,
        expected_content: &str,
    ) {
        let src = src_path.as_ref();
        let dest = dest_path.as_ref();
        assert!(
            !src.exists(),
            "Source file still exists at {}",
            src.display()
        );
        assert!(
            dest.exists(),
            "Destination file does not exist at {}",
            dest.display()
        );
        let moved_content = fs::read_to_string(dest_path).unwrap();
        assert_eq!(
            moved_content, expected_content,
            "File content doesn't match after move"
        );
    }

    pub(crate) fn assert_file_not_moved<Src: AsRef<Path>, Dest: AsRef<Path>>(
        src_path: Src,
        dest_path: Dest,
    ) {
        let src = src_path.as_ref();
        let dest = dest_path.as_ref();
        assert!(
            src.exists(),
            "Source file does not exist at {}",
            src.display()
        );
        assert!(
            !dest.exists(),
            "Destination file should not exist at {}",
            dest.display()
        );
    }

    pub(crate) fn assert_file_copied<Src: AsRef<Path>, Dest: AsRef<Path>>(
        src_path: Src,
        dest_path: Dest,
    ) {
        let src = src_path.as_ref();
        let dest = dest_path.as_ref();
        assert!(
            src.exists(),
            "Source file does not exists at {}",
            src.display()
        );
        assert!(
            dest.exists(),
            "Destination file does not exist at {}",
            dest.display()
        );
        assert_eq!(
            fs::read_to_string(src).unwrap(),
            fs::read_to_string(dest_path).unwrap(),
            "File content doesn't match after copy"
        );
    }

    pub(crate) fn assert_error_with_msg<T: std::fmt::Debug>(result: anyhow::Result<T>, msg: &str) {
        assert!(result.is_err(), "Expected an error, but got success");
        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(
            err_msg.contains(msg),
            "Error message doesn't contain '{msg}': {err_msg}",
        );
    }

    fn _run_batch<Src: AsRef<Path>, Srcs: AsRef<[Src]>, Dest: AsRef<Path>>(
        srcs: Srcs,
        dest: Dest,
        moc: MoveOrCopy,
        force: bool,
    ) -> anyhow::Result<()> {
        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc,
            force,
            dry_run: false,
            batch_size: srcs.as_ref().len(),
            mp: &mp,
            ctrlc: &ctrlc,
        };
        run_batch(srcs, dest, &ctx)
    }

    #[test]
    fn move_file_to_new_dest() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = work_dir.path().join("b");

        _run_batch([&src_path], &dest_path, MoveOrCopy::Move, false).unwrap();
        assert_file_moved(&src_path, &dest_path, src_content);
    }

    #[test]
    fn move_multiple_files_to_directory() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_paths = vec![
            create_temp_file(work_dir.path(), "a", src_content),
            create_temp_file(work_dir.path(), "b", src_content),
        ];
        let dest_dir = work_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).unwrap();

        _run_batch(&src_paths, &dest_dir, MoveOrCopy::Move, false).unwrap();
        for src_path in src_paths {
            let dest_path = dest_dir.join(src_path.file_name().unwrap());
            assert_file_moved(&src_path, &dest_path, src_content);
        }
    }

    #[test]
    fn move_multiple_files_fails_when_dest_does_not_exist_without_trailing_slash() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_paths = vec![
            create_temp_file(work_dir.path(), "a", src_content),
            create_temp_file(work_dir.path(), "b", src_content),
        ];
        let dest_dir = work_dir.path().join("dest");

        assert_error_with_msg(
            _run_batch(&src_paths, &dest_dir, MoveOrCopy::Move, false),
            "destination must be a directory or end with '/'",
        );
        for src_path in src_paths {
            let dest_path = dest_dir.join(src_path.file_name().unwrap());
            assert_file_not_moved(&src_path, &dest_path);
        }
    }

    #[test]
    fn move_multiple_files_creates_dest_with_trailing_slash() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_paths = vec![
            create_temp_file(work_dir.path(), "a", src_content),
            create_temp_file(work_dir.path(), "b", src_content),
        ];
        let dest_dir = work_dir.path().join("dest/");

        _run_batch(&src_paths, &dest_dir, MoveOrCopy::Move, false).unwrap();
        for src_path in &src_paths {
            let dest_path = dest_dir.join(src_path.file_name().unwrap());
            assert_file_moved(src_path, &dest_path, src_content);
        }
    }

    #[test]
    fn move_multiple_dirs_creates_dest_when_it_does_not_exist() {
        let work_dir = tempdir().unwrap();
        let src_dirs: Vec<_> = (0..3)
            .map(|i| {
                let d = tempdir().unwrap();
                create_temp_file(d.path(), &format!("file{i}"), &format!("content{i}"));
                d
            })
            .collect();
        let dest_dir = work_dir.path().join("dest");

        _run_batch(&src_dirs, &dest_dir, MoveOrCopy::Move, false).unwrap();
        for (i, src_dir) in src_dirs.iter().enumerate() {
            let src_path = src_dir.path().join(format!("file{i}"));
            let dest_path = dest_dir.join(format!("file{i}"));
            assert_file_moved(&src_path, &dest_path, &format!("content{i}"));
        }
    }

    #[test]
    fn move_mix_of_files_and_directories_fails() {
        let work_dir = tempdir().unwrap();
        let src_dir = tempdir().unwrap();
        let src_paths = vec![
            create_temp_file(work_dir.path(), "a", "This is a test file"),
            src_dir.path().to_path_buf(),
        ];
        let dest_dir = work_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).unwrap();

        assert_error_with_msg(
            _run_batch(&src_paths, &dest_dir, MoveOrCopy::Move, false),
            "When there are multiple sources, they must be all files or all directories.",
        );
    }

    #[test]
    fn copy_file_basic() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = work_dir.path().join("b");

        _run_batch([&src_path], &dest_path, MoveOrCopy::Copy, false).unwrap();
        assert_file_copied(&src_path, &dest_path);
    }

    #[test]
    fn move_file_into_directory_with_trailing_slash() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_name = "a";
        let src_path = create_temp_file(&work_dir, src_name, src_content);
        let dest_dir = work_dir.path().join("b/c/");

        _run_batch([&src_path], &dest_dir, MoveOrCopy::Move, false).unwrap();
        assert_file_moved(src_path, dest_dir.join(src_name), src_content);
    }

    #[test]
    fn copy_file_into_directory_with_trailing_slash() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_name = "a";
        let src_path = create_temp_file(&work_dir, src_name, src_content);
        let dest_dir = work_dir.path().join("b/c/");

        _run_batch([&src_path], &dest_dir, MoveOrCopy::Copy, false).unwrap();
        assert_file_copied(src_path, dest_dir.join(src_name));
    }

    #[test]
    fn merge_directory_into_empty_dest() {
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
        _run_batch([&src_dir], &dest_dir, MoveOrCopy::Move, false).unwrap();
        for path in src_rel_paths {
            let src_path = src_dir.path().join(path);
            let dest_path = dest_dir.path().join(path);
            assert_file_moved(&src_path, &dest_path, &format!("From source: {path}"));
        }
    }

    #[test]
    fn merge_multiple_directories_into_dest() {
        let src_num = 5;
        let src_dirs = (0..src_num)
            .filter_map(|_| tempdir().ok())
            .collect::<Vec<tempfile::TempDir>>();
        let src_rel_paths = (0..src_num)
            .map(|i| format!("nested{i}/file{i}"))
            .collect::<Vec<String>>();
        (0..src_num).for_each(|i| {
            create_temp_file(&src_dirs[i], &src_rel_paths[i], &format!("content{i}"));
        });

        let dest_dir = tempdir().unwrap();
        _run_batch(&src_dirs, &dest_dir, MoveOrCopy::Move, false).unwrap();
        (0..src_num).for_each(|i| {
            let src_path = src_dirs[i].path().join(&src_rel_paths[i]);
            let dest_path = dest_dir.path().join(&src_rel_paths[i]);
            assert_file_moved(&src_path, &dest_path, &format!("content{i}"));
        });
    }

    #[test]
    fn dry_run_does_not_modify_files() {
        let work_dir = tempdir().unwrap();
        let src_content = "This is a test file";
        let src_path = create_temp_file(work_dir.path(), "a", src_content);
        let dest_path = work_dir.path().join("b");

        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force: false,
            dry_run: true,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        run_batch([&src_path], &dest_path, &ctx).unwrap();

        assert!(
            src_path.exists(),
            "Source should still exist in dry-run mode"
        );
        assert!(
            !dest_path.exists(),
            "Dest should not be created in dry-run mode"
        );
    }

    #[test]
    fn dry_run_with_multiple_sources_does_not_create_dest() {
        let work_dir = tempdir().unwrap();
        let src_dirs = [work_dir.path().join("a"), work_dir.path().join("b")];
        for (i, src_dir) in src_dirs.iter().enumerate() {
            create_temp_file(src_dir, "file", &format!("content{i}"));
        }
        let dest_dir = work_dir.path().join("dest");

        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force: false,
            dry_run: true,
            batch_size: src_dirs.len(),
            mp: &mp,
            ctrlc: &ctrlc,
        };
        run_batch(&src_dirs, &dest_dir, &ctx).unwrap();

        assert!(
            !dest_dir.exists(),
            "Dest should not be created in dry-run mode"
        );
        for src_dir in &src_dirs {
            assert!(src_dir.join("file").exists());
        }
    }

    fn dry_run_batch<Src: AsRef<Path>, Srcs: AsRef<[Src]>, Dest: AsRef<Path>>(
        srcs: Srcs,
        dest: Dest,
        force: bool,
    ) -> anyhow::Result<()> {
        let mp = hidden_multi_progress();
        let ctrlc = noop_ctrlc();
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force,
            dry_run: true,
            batch_size: srcs.as_ref().len(),
            mp: &mp,
            ctrlc: &ctrlc,
        };
        run_batch(srcs, dest, &ctx)
    }

    #[test]
    fn dry_run_reports_every_conflict_in_a_merge() {
        let src_dir = tempdir().unwrap();
        for path in ["same", "sub/same", "sub/new", "file_vs_dir", "fresh/x"] {
            create_temp_file(src_dir.path(), path, "from source");
        }
        let dest_dir = tempdir().unwrap();
        for path in ["same", "sub/same", "file_vs_dir/inner"] {
            create_temp_file(dest_dir.path(), path, "from dest");
        }

        assert_error_with_msg(
            dry_run_batch([&src_dir], &dest_dir, false),
            "Dry run found 3 problems",
        );
        // With -f only the file meeting a directory still conflicts.
        assert_error_with_msg(
            dry_run_batch([&src_dir], &dest_dir, true),
            "Dry run found 1 problem that",
        );
        assert!(src_dir.path().join("sub/new").exists());
        assert!(!dest_dir.path().join("sub/new").exists());
    }

    #[test]
    fn dry_run_reports_file_and_into_itself_problems() {
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_path = create_temp_file(work_dir.path(), "b", "existing");
        assert_error_with_msg(dry_run_batch([&src_path], &dest_path, false), "1 problem");
        dry_run_batch([&src_path], &dest_path, true).unwrap();

        let src_dir = work_dir.path().join("dir");
        create_temp_file(&src_dir, "file", "content");
        assert_error_with_msg(
            dry_run_batch([&src_dir], src_dir.join("sub"), false),
            "1 problem",
        );
    }

    #[test]
    fn move_multiple_dirs_fails_when_dest_is_a_file() {
        let work_dir = tempdir().unwrap();
        let src_dirs = [work_dir.path().join("a"), work_dir.path().join("b")];
        for src_dir in &src_dirs {
            create_temp_file(src_dir, "file", "content");
        }
        let dest = create_temp_file(work_dir.path(), "dest", "existing");

        assert_error_with_msg(
            _run_batch(&src_dirs, &dest, MoveOrCopy::Move, false),
            "exists and is not a directory",
        );
        assert_eq!(fs::read_to_string(&dest).unwrap(), "existing");
    }

    #[test]
    fn ctrl_c_before_a_source_cancels_the_run() {
        let work_dir = tempdir().unwrap();
        let src_path = create_temp_file(work_dir.path(), "a", "content");
        let dest_path = work_dir.path().join("b");

        let mp = hidden_multi_progress();
        let ctrlc = AtomicBool::new(true);
        let ctx = Ctx {
            moc: MoveOrCopy::Move,
            force: false,
            dry_run: false,
            batch_size: 1,
            mp: &mp,
            ctrlc: &ctrlc,
        };
        let err = run_batch([&src_path], &dest_path, &ctx).unwrap_err();
        assert!(err.chain().any(<dyn std::error::Error>::is::<Cancelled>));
        assert_file_not_moved(&src_path, &dest_path);
    }

    fn is_symlink_to(path: &Path, target: &str) -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
            && fs::read_link(path).unwrap() == Path::new(target)
    }

    #[test]
    fn move_takes_command_line_symlinks_themselves() {
        for errno in [None, Some(libc::EXDEV)] {
            let _fast_paths = errno.map(fail_fast_paths);
            let work_dir = tempdir().unwrap();
            let target_file = create_temp_file(work_dir.path(), "target_file", "content");
            create_temp_file(work_dir.path(), "target_dir/inner", "inner");
            let links = [
                ("file_link", "target_file"),
                ("dir_link", "target_dir"),
                ("dangling", "/nonexistent"),
            ];
            for (name, target) in links {
                std::os::unix::fs::symlink(target, work_dir.path().join(name)).unwrap();
            }
            let dest_dir = work_dir.path().join("dest");
            fs::create_dir(&dest_dir).unwrap();

            let srcs: Vec<_> = links
                .iter()
                .map(|(name, _)| work_dir.path().join(name))
                .collect();
            _run_batch(&srcs, &dest_dir, MoveOrCopy::Move, false).unwrap();
            for (name, target) in links {
                assert!(
                    is_symlink_to(&dest_dir.join(name), target),
                    "{name} ({errno:?})"
                );
                assert!(fs::symlink_metadata(work_dir.path().join(name)).is_err());
            }
            assert_eq!(fs::read_to_string(&target_file).unwrap(), "content");
            assert!(work_dir.path().join("target_dir/inner").exists());
        }
    }

    #[test]
    fn copy_follows_command_line_symlinks() {
        let work_dir = tempdir().unwrap();
        create_temp_file(work_dir.path(), "target", "content");
        let link = work_dir.path().join("link");
        std::os::unix::fs::symlink("target", &link).unwrap();
        let dest_path = work_dir.path().join("copy");

        _run_batch([&link], &dest_path, MoveOrCopy::Copy, false).unwrap();
        assert!(fs::symlink_metadata(&dest_path).unwrap().is_file());
        assert_eq!(fs::read_to_string(&dest_path).unwrap(), "content");
        assert!(is_symlink_to(&link, "target"));
    }

    #[test]
    fn fails_with_nonexistent_source() {
        let work_dir = tempdir().unwrap();
        let src_path = work_dir.path().join("nonexistent");
        let dest_path = work_dir.path().join("dest");

        assert_error_with_msg(
            _run_batch([&src_path], &dest_path, MoveOrCopy::Move, false),
            "neither a file nor directory",
        );
    }

    #[test]
    fn copy_multiple_files_to_directory() {
        let work_dir = tempdir().unwrap();
        let src_paths = vec![
            create_temp_file(work_dir.path(), "a", "content_a"),
            create_temp_file(work_dir.path(), "b", "content_b"),
        ];
        let dest_dir = work_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).unwrap();

        _run_batch(&src_paths, &dest_dir, MoveOrCopy::Copy, false).unwrap();
        for src_path in &src_paths {
            let dest_path = dest_dir.join(src_path.file_name().unwrap());
            assert_file_copied(src_path, &dest_path);
        }
    }

    #[test]
    fn copy_directory_into_empty_dest() {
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
        _run_batch([&src_dir], &dest_dir, MoveOrCopy::Copy, false).unwrap();
        for path in src_rel_paths {
            let src_path = src_dir.path().join(path);
            let dest_path = dest_dir.path().join(path);
            assert_file_copied(&src_path, &dest_path);
        }
    }

    #[test]
    fn message_with_arrow_common_prefix_only() {
        assert_eq!(
            message_with_arrow("/a/b/c/d", "/a/b/x/y", MoveOrCopy::Move, false),
            "/a/b/{ c/d -> x/y }"
        );
    }

    #[test]
    fn message_with_arrow_common_prefix_and_suffix() {
        assert_eq!(
            message_with_arrow(
                "/a/b/c/file.txt",
                "/a/x/y/file.txt",
                MoveOrCopy::Move,
                false
            ),
            "/a/{ b/c -> x/y }/file.txt"
        );
    }

    #[test]
    fn message_with_arrow_dest_diff_empty_uses_dot() {
        assert_eq!(
            message_with_arrow(
                "/Users/junz/subtitled/todo/.organized",
                "/Users/junz/subtitled/.organized",
                MoveOrCopy::Move,
                false,
            ),
            "/Users/junz/subtitled/{ todo -> . }/.organized"
        );
    }

    #[test]
    fn message_with_arrow_src_is_suffix_of_dest() {
        assert_eq!(
            message_with_arrow("GC", "/Volumes/hdd/GC", MoveOrCopy::Move, false),
            "{ . -> /Volumes/hdd }/GC"
        );
    }

    #[test]
    fn message_with_arrow_dest_under_src() {
        assert_eq!(
            message_with_arrow("/a/b", "/a/b/c", MoveOrCopy::Move, false),
            "/a/b/{ . -> c }"
        );
    }

    #[test]
    fn message_with_arrow_dest_extends_src() {
        // src is an ancestor of dest: prefix factors fully, dest has a tail.
        assert_eq!(
            message_with_arrow("/a", "/a/b", MoveOrCopy::Move, false),
            "/a/{ . -> b }"
        );
    }

    #[test]
    fn message_with_arrow_src_named_like_dest_tail() {
        // Only root is shared as prefix (reset to none); the basename factors as suffix.
        assert_eq!(
            message_with_arrow("/b", "/a/b", MoveOrCopy::Move, false),
            "{ / -> /a }/b"
        );
    }

    #[test]
    fn message_with_arrow_no_common_relative() {
        assert_eq!(
            message_with_arrow("foo/bar", "baz/qux", MoveOrCopy::Move, false),
            "foo/bar -> baz/qux"
        );
    }

    #[test]
    fn message_with_arrow_only_root_common() {
        assert_eq!(
            message_with_arrow("/foo/bar", "/baz/qux", MoveOrCopy::Move, false),
            "/foo/bar -> /baz/qux"
        );
    }

    #[test]
    fn message_with_arrow_copy() {
        assert_eq!(
            message_with_arrow("/a/b/src.txt", "/a/c/src.txt", MoveOrCopy::Copy, false),
            "/a/{ b => c }/src.txt"
        );
    }

    #[test]
    fn message_with_arrow_suffix_only() {
        assert_eq!(
            message_with_arrow("foo/common.txt", "bar/common.txt", MoveOrCopy::Move, false),
            "{ foo -> bar }/common.txt"
        );
    }
}

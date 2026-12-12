# Code audit, 2026-12-11

An audit of `mvx` and `cpx` at commit `d713f8d` (v0.2.10), looking for bugs and room to improve. Line numbers refer to that commit. Each finding ends with a status line. All findings were closed on 2026-12-11; while open, they were tracked in `TODO.md`.

## Method

- Read all of `src/`, `Cargo.toml`, the `justfile` and the CI and release workflows.
- Ran `just check`: formatting, pedantic clippy and all 59 tests passed, so the tests covered none of the bugs below.
- Reproduced each bug with the debug build in scratch directories on macOS (APFS), except where a finding says it comes from reading the code.

## Bugs that lose or misplace data

### 1. `cpx -f` onto itself deletes the source

- Where: `src/file.rs:33` removes the destination before cloning, and nothing checks whether source and destination are the same file.
- Repro: `cpx -f f f` leaves no `f`. `cpx -f d d` deletes `d/one`, then fails.
- Fix: reject a source and destination that are the same file (same device and inode).
- Status: fixed. `check_dest` in `src/file.rs` rejects a destination with the source's device and inode, for moves and copies, at the top level and inside merges; this also covers hard links.

### 2. `cpx -f` deletes the destination before it knows the copy can happen

- Where: `src/file.rs:33`, the same removal as #1.
- Repro: with an unreadable source `u`, `cpx -f u v` fails with "permission denied", and `v` is gone.
- Fix: clone or copy into a temporary sibling of the destination and rename it into place once complete.
- Status: fixed, together with #7. `file::write_via_temp` clones or copies into a hidden `.mvx-<pid>-<n>.partial` file beside the destination and renames it over the destination only once complete; the destination is never removed first.

### 3. A directory merge follows symlinks out of the source tree

- Where: `entry.is_dir()` at `src/dir.rs:149` follows symlinks, as does `collect_total_size` at `src/dir.rs:186`.
- Repro: `src/` holds `linked -> ../outside`, and `dest/` already has `linked/`. `mvx src dest` empties `outside/`, a directory outside the source tree, leaves the symlink and `src/` behind, and reports success. A copy follows the links too, including link cycles.
- Related: a broken symlink, FIFO or socket in the tree falls through to `file::move_or_copy`, which rejects anything that isn't a regular file, so the merge stops half-done. Repro: `s2/sub/link -> /nonexistent`; `mvx s2 t2` moves `s2/a`, then fails with "Source 's2/sub/link' does not exist".
- Fix: decide on file type without following links. Move or recreate a symlink itself instead of following it; rename FIFOs, sockets and device nodes, or skip them with a warning where a rename can't work.
- Status: fixed. Merges and `collect_total_size` use each entry's own file type. `file::transfer_link_or_special` renames a symlink or special file on a move; across devices, and when copying, it recreates a symlink with the same target and skips a special file with a warning. Destination checks also count a dangling symlink at the destination as existing, so it is replaced only with `-f`. Symlinks named on the command line are unchanged (#13).

### 4. A merge puts a source file inside a destination folder of the same name

- Where: the merge calls `file::move_or_copy` for every file (`src/dir.rs:157`), which applies `ensure_dest`'s "move into the folder" rule (`src/file.rs:140`) at every level, not only to the path typed on the command line.
- Repro: `s1/foo` is a file and `t1/foo/` is a folder. `mvx s1 t1` produces `t1/foo/foo`. The reverse case, a source folder meeting a destination file, fails with a bare "File exists (os error 17)".
- Fix: inside a merge, transfer each entry to exactly its counterpart path, and report a file meeting a folder (either way round) as a conflict.
- Status: fixed. `file::move_or_copy` resolves the command-line destination and hands off to `file::transfer`, which the merge now calls with the exact counterpart path; every merge level checks that its destination is a directory. Both conflicts are errors even with `-f`.

### 5. Copying a folder into its own subfolder recurses until path names get too long

- Where: `dir::merge_or_copy` has no check that the destination lies outside the source.
- Repro: `cpx a a/sub` created 256 nested `sub/` levels before failing with "File name too long". `mvx` fails on the rename, but only after moving the entries that sort before `sub`.
- Fix: reject a destination that is the source or lies inside it, comparing canonical paths.
- Status: fixed. `dir::merge_or_copy` canonicalizes the source and the destination (through its nearest existing ancestor when the destination is missing) and rejects a destination at or under the source before anything is transferred.

### 6. Dry run creates the destination

- Where: `validate_sources` creates the destination for multiple sources (`src/lib.rs:250`) and runs before the dry-run check (`src/lib.rs:311`).
- Repro: `mvx -n a b newdest` creates `newdest`.
- Fix: only validate in `validate_sources`, and create the destination after the dry-run check.
- Status: fixed. `validate_sources` only validates, and also rejects an existing non-directory destination up front; `run_batch` creates the destination after the dry-run check.

### 7. An interrupted copy leaves a truncated destination file

- Where: `buffered_copy` (`src/file.rs:110`) writes straight to the destination.
- Effect: after a disk-full error or a double Ctrl-C, a partial file stays under the destination name. A rerun without `-f` refuses to overwrite it, so it looks complete. With `-f`, the old destination is truncated before any new data arrives. From reading the code.
- Fix: the temporary sibling from #2, removed on failure and on a forced exit.
- Status: fixed, together with #2. The temporary file is removed when the copy fails, and the second Ctrl-C removes it before force-exiting. Tests cover the failure path; the forced exit has no test, since the buffered copy can't be triggered under test yet (I1).

### 8. A move across devices drops file permissions and modification times

- Where: `File::create` (`src/file.rs:110`) creates the file with default permissions, and nothing copies mode or times over afterwards. The `reflink` crate also creates its target with default permissions on Linux; macOS `clonefile` keeps them.
- Effect: executables lose their execute bit, and every file gets the current time as its modification time. From reading the code; reproducing it needs a second volume.
- Fix: copy mode and access and modification times from the source onto the new file before it is renamed into place.
- Status: fixed. `file::copy_metadata` gives every copied file, buffered or reflinked, the source's permissions and access and modification times before it is renamed into place, and gives each directory a merge creates its source's permissions and times once the directory's contents are in place. A created directory's access time reflects the size scan that precedes a copy, which reads the source directory. Ownership, extended attributes and ACLs are still not copied by the buffered path.

## Correctness and speed

### 9. A move to a new relative path skips the same-device check and scans the tree three times

- Where: for `mvx bigdir newname`, `Path::new("newname").parent()` is `Some("")`, and reading metadata for `""` fails, so `same_device` (`src/dir.rs:16`) returns false.
- Effect: the whole tree is walked three times (`src/lib.rs:328`, `src/dir.rs:57`, `src/dir.rs:91`) and a progress bar is drawn, for what ends up as a single rename.
- Fix: treat an empty parent as `.`.
- Status: fixed. `same_device` reads an empty ancestor as `.`.

### 10. Reflink falls back to a normal copy in too few cases

- Where: `src/file.rs:67-78` falls back only on `EXDEV` and `ENOTSUP`.
- Effect: Linux `FICLONE` also returns `EINVAL` when the filesystem can't clone the given files (for example btrfs with mismatched nocow flags), and older kernels return `ENOTTY`; `cpx` stops with an error there.
- Fix: for copies, fall back to the buffered copy on any reflink error; it reports the real error if there is one.
- Status: fixed. A copy falls back on any reflink error; a move still falls back only on `EXDEV` and `ENOTSUP`, since other rename errors (such as moving a directory into itself) would fail a copy too.

### 11. Some errors are silently ignored

- Where: `let _ = fs::remove_dir` (`src/dir.rs:65`, `src/dir.rs:152`) and `filter_map(Result::ok)` over directory entries (`src/dir.rs:121`).
- Effect: an unreadable entry is skipped, the source folder stays behind, and the run reports success.
- Fix: propagate entry errors, and warn when a source folder that should be empty can't be removed.
- Status: fixed. A failed directory entry now fails the merge with the directory's path. `remove_emptied_dir` warns when a moved-out source directory can't be removed, except when it is already gone (renamed whole) or still holds entries left in place and reported, such as skipped special files. `collect_total_size` still skips unreadable entries, since it only sizes the progress bar.

### 12. No completion output when stderr isn't a terminal

- Where: completion messages go through `MultiProgress::println` (`src/lib.rs:369`), which indicatif drops when its target is hidden. Log lines already handle this case (`src/lib.rs:218`).
- Repro: `mvx p q 2>&1 | cat` prints nothing. This may be intended, since `mv` is silent too.
- Fix, if wanted: write completion messages directly when the progress target is hidden but the verbosity isn't quiet.
- Status: fixed, by decision to print them. `Ctx::print_done` writes completion lines straight to stderr when the progress bars are hidden, unless `-q`. Since those lines now reach log files, `cli::main` also decides on color by whether stderr is a terminal (`colored` checks stdout), keeping `NO_COLOR`, `CLICOLOR` and `CLICOLOR_FORCE`.

### 13. Top-level symlink sources are handled inconsistently

- Where: `validate_sources` and `file::move_or_copy` follow a symlink named on the command line, but the transfer may not.
- Effect: `mvx link dest` renames the link itself on the same device, but across devices copies the target's contents and deletes the link. `cpx link dest` copies the target's contents. From reading the code.
- Fix: pick one rule for command-line symlinks, such as "move or copy the link itself unless it points to a directory being merged", and document it.
- Status: fixed, by decision to follow `mv` and `cp`. `mvx` moves a command-line symlink as the link itself, whatever it points to (renamed, or recreated across devices), and counts it as a file source; `cpx` keeps copying what the link points to. The README documents both, and says to name a linked directory itself to merge it.

## Room to improve

### I1. The buffered-copy path has no tests

Every test runs on one filesystem, so the fallback copy with progress bars, the tool's main feature, never runs under test. A test switch that forces the fallback would cover it, along with #7 and #8.

- Status: fixed. Fast paths go through `rename()` and `reflink()` wrappers in `src/lib.rs`; in test builds, `tests::fail_fast_paths(errno)` makes them fail on the current thread. Tests now cover cross-device moves and copies of files, directory trees, symlinks and special files.

### I2. Dependencies

- `serial_test` is in `[dependencies]` (`Cargo.toml:30`) but only tests use it, so `cargo install mvx` compiles it and its dependencies. It belongs in `[dev-dependencies]`.
- `reflink` 0.1.3 dates from 2019 and hard-codes the Linux `FICLONE` ioctl number; `reflink-copy` is the maintained successor.
- `chrono` is used only for log timestamps.
- Status: fixed. `serial_test` moved to `[dev-dependencies]`, cutting the normal build from 74 crates to 55. `reflink` replaced by `reflink-copy` 0.1.34: same call, the Linux ioctl comes from `rustix`, and a reflinked copy on Linux now keeps the source's permissions. `chrono` stays: log lines carry local time with its UTC offset, which the standard library can't produce and `env_logger`'s built-in timestamps (UTC only) don't.

### I3. Wasted work

- Batch sizes are computed even for a single source (`src/lib.rs:324`), where the batch progress bar is hidden.
- Each directory source is scanned again for its own progress bar (`src/dir.rs:57`); passing the size down avoids that.
- Each file costs about eight status calls (`exists`, `is_file` and `is_dir` on both sides, and more for the progress bar color). `DirEntry::file_type()` and one metadata call per side would do; this matters on network filesystems.
- In a merge, a formatted message is built for every file (`src/dir.rs:127`) but only printed on Ctrl-C, and then only for the current directory level.
- A cross-device directory move retries a failing `rename` for every subdirectory and file.
- Status: fixed, except the last point. Sizes are measured only for a batch, which passes each directory's size down instead of the merge measuring it again; the source kind from `validate_sources` replaces repeated `is_file`/`is_dir` checks. Inside merges, `file::transfer` takes the entry's metadata, skips creating a parent that exists, and returns only stats; `check_dest` makes one status call unless the destination is a symlink; each directory reads its destination's metadata once. Per-file messages inside merges became debug log lines. The repeated `rename` on a cross-device move stays: it costs one failing system call per entry, which is negligible next to copying the data.

### I4. API cleanup

- The library calls `std::process::exit(130)` itself (`src/lib.rs:348`, `src/dir.rs:146`). Returning a "cancelled" error would let the binaries exit and make Ctrl-C testable.
- `run_batch` returns a `Result<String>` that is always empty.
- `src/bin/mvx.rs` and `src/bin/cpx.rs` differ by three lines and could share one `main`.
- `ctrlc_flag().unwrap()` panics instead of reporting the error.
- Status: fixed. Ctrl-C now stops a run with a `Cancelled` error, which `cli::main` turns into exit status 130, and tests cover cancellation. `run_batch` returns `Result<()>`. Both binaries call the shared `cli::main`, which also gives `cpx` its own name in `--version` (it printed `mvx`) and its own description, and reports a failure to install the Ctrl-C handler instead of panicking.

### I5. CI and release

- CI runs clippy without `-W clippy::pedantic`, so it is looser than `just check`.
- No job tests on macOS, although the `clonefile` path only runs there.
- Releases ship only an Intel Mac binary (`x86_64-apple-darwin`), not an Apple Silicon one (`aarch64-apple-darwin`).
- Status: fixed. CI and the release gate run clippy with `-W clippy::pedantic`, tests run on `ubuntu-latest` and `macos-latest`, and releases also build `aarch64-apple-darwin`. The workflows pass `actionlint`; they haven't run on GitHub yet.

### I6. Dry run and docs

- Dry run doesn't check for conflicts, so it says "Would move" for operations that will fail with "already exists".
- The README doesn't mention the `MODE_DRY_RUN` environment variable.
- Status: fixed. Dry run checks each source against the destination with the same checks a run makes (`file::preview`, `dir::preview`), prints every problem, and exits with an error when there are any. Each source is checked against the destination as it is now, so two sources that would put the same name in one place aren't caught. The README documents `MODE_DRY_RUN`.

# AGENTS.md

Guidance for coding agents working in this repository.

## Build & Development Commands

```bash
# Build
cargo build                    # Debug build
cargo build --release          # Release build

# Test
cargo test                     # Run all tests
cargo test <test_name>         # Run specific test

# Lint & Format
cargo fmt --all -- --check     # Check formatting
cargo fmt --all                # Auto-format
cargo clippy -- -W clippy::pedantic -D warnings  # Lint with strict settings

# Install
cargo install --path .         # Install mvx and cpx binaries

# All checks (equivalent to CI)
just check                     # Runs fmt, clippy, test
just fix                       # Auto-fix formatting and clippy warnings

# Release: bump the version, tag and push. The tag's CI run publishes to
# crates.io and attaches Linux and macOS binaries to the GitHub release.
cargo release <version> --execute
```

## Architecture

MVX is a Rust CLI utility providing enhanced `mv`/`cp` commands with directory merging and progress bars.

### Source Structure

```
src/
├── lib.rs          # Core orchestration: run_batch(), logging, Ctrl-C handling
├── cli.rs          # Shared CLI: argument parsing, exit codes
├── file.rs         # Single file operations with rename/reflink fast paths
├── dir.rs          # Directory merging with recursive file collection
└── bin/
    ├── mvx.rs      # Move binary: calls cli::main(MoveOrCopy::Move)
    └── cpx.rs      # Copy binary: calls cli::main(MoveOrCopy::Copy)
```

### Key Design Patterns

- **Error context**: Use `anyhow::Context::with_context()` at call sites (not every `?`) to add file path info to errors. `cli::main()` displays errors with `{:?}` (Debug), which shows the full anyhow chain. Tests use `format!("{:#}", err)` to check error messages through context wrapping.
- **MoveOrCopy enum**: Drives behavior differences throughout the codebase
- **Fast path optimization**: Tries `rename()` (move) or `reflink()` (copy) first — thin wrappers in lib.rs over `fs::rename` and `reflink_copy::reflink` — and falls back to buffered I/O with progress bars on cross-device/unsupported errors
- **Directory merging**: `dir::merge_or_copy()` walks directories via recursive DFS, sorted entries per level, preserves unique destination files
- **Source validation**: `validate_sources()` rejects mixed file/dir sources and returns `SourceKind` (File or Dir)
- **Progress tracking**: `indicatif::MultiProgress` passed through call stack; hidden draw target in quiet mode
- **Ctrl-C handling**: `AtomicBool` checked between operations; the run stops with a `Cancelled` error, which `cli::main()` turns into exit code 130
- **Context struct**: `Ctx<'a>` bundles session state (`moc`, `force`, `dry_run`, `mp`, `ctrlc`) and is threaded through the call stack

### Module Responsibilities

- **lib.rs**: `run_batch()` validates inputs (returning `SourceKind`), dispatches to file/dir modules, handles Ctrl-C between sources
- **file.rs**: `move_or_copy()` handles destination resolution via `ensure_dest()`, creates intermediate directories, manages fast-path fallback
- **dir.rs**: `merge_or_copy()` walks directories via recursive DFS, tracks cumulative progress across files, cleans up empty source directories after move

## Testing Notes

- Tests use `tempfile::tempdir()` for isolation
- Tests marked `#[serial]` in file.rs and dir.rs change the working directory and must run serially
- `tests::fail_fast_paths(libc::EXDEV)` makes `rename()` and `reflink()` fail on the current test thread, which exercises the cross-device copy fallback on a single filesystem
- Run `cargo test -- --test-threads=1` if seeing flaky failures from parallel test execution

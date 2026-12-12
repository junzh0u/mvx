# mvx / cpx

Enhanced `mv` and `cp` commands with directory merging and progress bars.

## Installation

```bash
cargo install mvx              # From crates.io
cargo install --path .         # From local source
```

This installs both `mvx` (move) and `cpx` (copy) binaries.

## Usage

```
mvx [OPTIONS] <SOURCES>... <DEST>
cpx [OPTIONS] <SOURCES>... <DEST>
```

### Options

| Option | Description |
|--------|-------------|
| `-f, --force` | Overwrite existing files |
| `-n, --dry-run` | Show what would be done, and every conflict that would stop it, without doing anything; exits with an error if there are conflicts. Setting `MODE_DRY_RUN` to anything but empty, `0`, `n`, `no`, `f`, `false` or `off` (in any case) does the same |
| `-q, --quiet...` | Decrease verbosity (repeat for quieter: `-qq`) |
| `-v, --verbose...` | Increase verbosity (repeat for more: `-vv`) |
| `-h, --help` | Print help |
| `-V, --version` | Print version |

## Behavior Matrix

Key differences from `mv`/`cp`: directories are **merged** (not nested), destination directories are **created automatically**, and existing files are **never overwritten** unless `-f` is specified. Within a merge, a file meeting a directory of the same name (either way round) is an error, even with `-f`.

### Single source

| Source | Dest is file | Dest is directory | Dest doesn't exist | Dest doesn't exist (trailing `/`) |
|--------|-------------|-------------------|--------------------|------------------------------------|
| File | Overwrites (`-f`) | Moves/copies into dir | Creates file | Creates dir, moves/copies into it |
| Dir | Error | Merges contents | Creates dir, merges | Creates dir, merges |

### Multiple sources

All sources must be the same kind (all files or all directories).

| Sources | Dest is file | Dest is directory | Dest doesn't exist | Dest doesn't exist (trailing `/`) |
|---------|-------------|-------------------|--------------------|-----------------------------------|
| Files | Error | Moves/copies each into dir | Error | Creates dir, moves/copies each into dir |
| Dirs | Error | Merges each into dir | Creates dir, merges each | Creates dir, merges each |
| Mixed | Error | Error | Error | Error |

### Symlinks and special files

A symlink named on the command line is moved as the link itself by `mvx`, as `mv` does, and copied as what it points to by `cpx`, as `cp` does; to merge the directory a symlink points to, name that directory. Inside a source directory, symlinks are moved or copied as links and never followed, so a merge never reaches outside the source tree. FIFOs, sockets and device nodes are moved by rename; they are skipped with a warning when copying, or when moving across filesystems. An existing symlink at the destination, even a dangling one, is replaced only with `-f`.

## Features

### Progress Bars

Cross-device operations display progress bars with transfer speed and ETA:

```
   1.2 GiB [========>-------------------------------]  312 MiB (  45.2 MiB/s, ETA: 00:00:21 ) file.iso -> /mnt/backup/file.iso
```

Use `-q` to suppress progress output. When stderr isn't a terminal (a log file, cron), progress bars are hidden but each completion line still prints, without color.

### Fast Path Optimization

Same-device moves use `rename` (instant). Same-filesystem copies use `reflink` (copy-on-write clone on APFS/Btrfs). The buffered copy fallback with progress bars only kicks in when these fast paths aren't available.

Copies keep each file's permissions and access and modification times, and directories a merge creates get their source's permissions and modification time. Ownership, extended attributes and ACLs survive a rename or an APFS clone, but not a buffered copy.

### Ctrl+C Handling

Press Ctrl+C once to finish the current file and stop. Press again to force exit immediately; the file being copied is discarded.

Copies are written to a temporary file next to the destination and renamed into place once complete, so a failed or interrupted copy never leaves a partial file under the destination's name or damages a file being overwritten.

## Examples

```bash
# Move a single file
mvx file.txt /backup/

# Copy multiple files to a directory
cpx file1.txt file2.txt /dest/

# Merge directories (preserve existing, fail on conflicts)
mvx source_dir/ dest_dir/

# Merge directories (overwrite conflicts)
mvx -f source_dir/ dest_dir/

# Copy with progress bar suppressed
cpx -q large_file.iso /mnt/usb/
```

## License

[MIT License](LICENSE)

# TODO

Open findings from the [2026-12-11 code audit](docs/audits/2026-12-11-code-audit.md); the numbers refer to its sections.

- Reject copying or moving a file onto itself (#1).
- Write copies through a temporary sibling so a failed or interrupted copy never deletes, truncates or half-writes the destination (#2, #7).
- Stop directory merges from following symlinks, and handle broken symlinks and special files without aborting the merge (#3).
- Transfer merge entries to their exact counterpart path and report file/folder conflicts (#4).
- Reject a destination that is the source directory or lies inside it (#5).
- Keep dry run from creating the destination (#6).
- Preserve permissions and times on cross-device moves and fallback copies (#8).
- Fix the same-device check for relative destinations whose parent is the current directory (#9).
- Fall back to a buffered copy on any reflink error (#10).
- Stop swallowing directory-entry and `remove_dir` errors (#11).
- Decide whether completion messages should print when stderr isn't a terminal (#12).
- Settle and document how symlinks named on the command line are handled (#13).
- Add a test switch that forces the buffered-copy fallback (I1).
- Move `serial_test` to dev-dependencies; consider `reflink-copy` and dropping `chrono` (I2).
- Remove redundant tree walks and status calls (I3).
- Return a cancellation error instead of exiting from the library; tidy `run_batch`'s return type and the duplicated binaries (I4).
- Run pedantic clippy and a macOS test job in CI; ship an `aarch64-apple-darwin` binary (I5).
- Report conflicts in dry run; document `MODE_DRY_RUN` (I6).

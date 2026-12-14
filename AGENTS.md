# rustCopyCardApp project conventions

## Identity

- Package `rustcopycardapp`; library and binary are both `rcca` (`[lib]` / `[[bin]]` in
  `Cargo.toml`). Current version is `6.0.3`.
- Working branch `v6`; branch `v5` keeps the vendored-engine implementation for reference,
  and branches `v1`/`v2`/`v3`/`v4` keep the earlier engines (hand-written, embedded sy,
  embedded oc-rsync, external engine process). The v6 line removes the vendored engine
  entirely: the copy is manifest-driven and implemented in `src/copy.rs` with the standard
  library only; there is no vendored source in the repository any more.
- Remote `fork` is `git@github.com:winddyx/rustCopyCardApp.git`, the user's own public
  repository (`git push fork main`). Upstream nijaru/sy is never touched (no PRs, no
  issues, no feature requests).
- Behaviour changes bump `Cargo.toml` and add `git tag -a vX.Y.Z`.
- License: GPL-3.0-or-later (`LICENSE`, Copyright (c) 2026 winddyx). Since v6 no
  third-party engine code is linked; every remaining dependency is a permissively licensed
  crates.io crate. The licence was kept as GPL-3.0-or-later by choice; relaxing it needs an
  explicit decision from the user.

## Who does what

- `src/copy.rs` drives the copy in-process, manifest-driven: `scan` produces
  `files + dirs + links` and the copy applies them in a fixed order — create directories,
  transfer files (quick-check skip, otherwise stage in `<target>/.~tmp~`, `sync_all`,
  rename into place), recreate symlinks, delete scan, then metadata (permissions and
  timestamps; directories last, so deletions cannot disturb their mtime). The manifest is
  the only source of truth; the copy never re-traverses the source.
- Every dependency is pure Rust, so the cross builds have no C dependencies.
- Mirror semantics are fixed: delete is always on, with no percentage cap. There are no
  command-line switches at all: `rcca <source> <target>` is the entire interface. The copy
  runs on every invocation, including a source with no regular files: an empty source still
  has to delete the target's extra files, a symlink-only source still has to copy the
  links, and a tree of empty directories still has to be created. Never short-circuit the
  copy because the manifest is empty.
- Unreadable source files are always skipped (there is no `--skip-unreadable` any more):
  they are removed from the manifest, passed to the copy as a `HashSet<RelPath>` exclusion
  set (never read, and their old copies in the target are protected from the delete scan),
  counted in `Stats::files_skipped`, recorded as one problem each, and the run exits 1.
  Do not turn this back into a preflight failure, and do not go back to glob filter rules:
  set lookup treats every character in a file name literally.
- rcca owns the preflight (path nesting, writable target, free space, 4 GiB cap on FAT,
  special files), the manifest from `src/scan.rs`, the startup temp cleanup, XXH64
  verification in `src/verify.rs`, the single progress line in `src/ui.rs`, the summary in
  `src/report.rs` and the exit codes.
- The target is resolved without creating it (`resolve_target`), so a layout that is
  rejected with exit 2 never leaves a directory behind. It is created only after the
  nesting check, then canonicalised and checked once more.
- The writable-target probe (`check_writable`) is created with `create_new`, never with a
  plain `fs::write`: a pre-placed symlink named like the probe would otherwise redirect the
  write into whatever it points at. A taken candidate name means the next name is tried.
- Special files (fifo, socket, device) are a preflight failure with exit 3, naming the
  first one. The copy module handles only regular files and symlinks: it would read a fifo
  as a normal file and block on it forever. Do not turn this back into a note.

## Copy statistics

- `CopyStats` comes from `src/copy.rs`: `files_created` = new regular files + new
  directories + new symlinks (existing entries are neither recreated nor counted, so a
  re-run reports 0); `files_updated` = regular files that already existed at the final path
  and were retransferred; `files_skipped` = quick-check matches (size equal, mtime within
  `MTIME_TOLERANCE`); `files_deleted` = entries removed by the delete scan and by
  placeholder replacement (a file or directory standing where the manifest wants another
  entry), counted one by single — a failing delete aborts the run, so nothing undeleable
  is ever counted as deleted; `bytes_transferred` = source sizes of the retransferred files.
- The progress line's copy counter is `Stats::copied_files`, incremented by the observer
  only when a regular file finishes (`on_bytes(0, true)`); quick-check matches add
  bytes but not file counts.
- Skipped regular files in the summary are computed in `main.rs` as
  `manifest.files.len() - transferred_files`, plus the preflight's unreadable count.
- A copy error aborts the run with exit code 1 and prints `rcca: copy failed: ...`; no
  summary is printed. `Error::Copy`'s Display already prefixes "copy failed", so the
  messages inside `copy.rs` must not repeat it.

## Commands

- `make dist`: wipes `dist/`, then builds five targets: `aarch64-apple-darwin`,
  `x86_64-pc-windows-gnu`, `x86_64-unknown-linux-musl`,
  `armv7-unknown-linux-musleabihf`, `aarch64-unknown-linux-musl`. Artifacts are the five
  `dist/rcca-*` files and `SHA256SUMS` (five entries). Everything is inside the binary.
- Cross compiling needs the rustup targets above and Homebrew `mingw-w64` for Windows;
  `zig` is only used for the empty `libatomic.a` on armv7 (ARMv7 has native 64-bit
  atomics) that the recipe creates under `target/armv7-support`. v6 has no C
  dependencies, so `rust-lld` links the static musl targets directly.
- Every dist build passes `--remap-path-prefix=$HOME=/build` (the `HOME_REMAP`
  variable): panic-location metadata would otherwise embed the build machine's home
  directory, username included, into all five artifacts. The rule uses `$(HOME)` so no
  personal path is committed; a machine without `$HOME` simply gets no remap.
- `make test` (`cargo test`): unit tests in `src/` (70 at the time of writing). Nothing
  external is needed on the test machine.
- `make lint`: `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`.

## Invariants

- Exit codes: 0 success; 1 copy failure, verification failure, or skipped unreadable
  source files; 2 usage error (nesting, unknown option); 3 preflight failure; 130 Ctrl-C
  during the copy or verification.
- Verification hashes only when both sides are regular files (`symlink_metadata` +
  `is_file()` before any `File::open`, `describe_type` for the message). A target that is a
  symlink, directory or fifo is an `Outcome::Failed`, never `Matched`: following a link
  would hash the source through the target and report an un-copied file as verified, and
  opening a fifo blocks forever. Keep this check before the hashing.
- One Ctrl-C handler is installed before the copy starts, with a shared `copying` flag.
  During the copy any signal exits at once with 130 and no summary: the in-process copy
  cannot be paused mid-file (the read/write loop is not interruptible), and `.~tmp~`
  staging plus the next run's startup cleanup are the safety net. During
  verification the first signal asks for a graceful stop (finish the current file, print
  the summary, exit 130), a second one exits immediately with 130 without printing the
  summary. Verification only checks the flag between files, so the second signal is the way
  out of a long single-file hash.
- Startup cleanup removes temp-named files and entire `.~tmp~` staging directories (whose
  contents use normal file names). Do not go back to filtering only file names: that misses
  the directory the copy leaves behind after an interrupt.
- A copy error aborts the run without a summary. Per-file errors are therefore not
  individually accumulated by rcca; the error string from `copy.rs` is what the user sees.
- The copy stages new files in `.~tmp~`, flushes them with `sync_all`, and only then
  renames them into place, so a final name never holds half the content. A target symlink
  at a copied path is replaced, not followed (the link itself is removed first, on every
  platform).
- A mismatching target file is renamed to the quarantine name `<name>.error`; when that
  name is taken by another manifest entry (file, dir, symlink) or by an excluded unreadable
  file's old copy, a numbered variant (`.error2`, `.error3`, …) is used instead, so the
  rename never clobbers legitimate content. Unoccupied `.error` is overwritten, read-only
  bits cleared first via `clear_readonly`. A final file name therefore means "verified",
  except a file skipped as unreadable, which is never verified.
- Quick-check skips (same size and mtime) avoid the copy, but verification still re-reads
  the whole manifest: the hash is the only thing that catches a tampered target.

## Terminal output (easiest place to break things)

- Exactly one line, redrawn in place on stderr, no bars, no speed, no ETA:
  `label  percentage  done/total bytes  done/total files`. No file name is shown.
- Percentage denominator is twice the total source bytes: copy fills the first half,
  verification the second. The copy numerator grows from the copy module's byte updates
  and is aligned to the manifest total when the copy ends; the verify numerator is bytes
  read, halved because both sides are read. When the denominator is 0 (every source file is
  empty) the percentage column shows `-`.
- The byte columns after the percentage cover one phase against the total source bytes
  themselves (`ui::phase_bytes`), never the doubled percentage denominator: `COPY`
  measures copied bytes, `VERIFY` restarts at zero and measures verified bytes. Keep the
  two denominators separate.
- Labels `SCAN` / `COPY` / `VERIFY` are padded to 6 columns; the file-count column is the
  last field. The copy count is `Stats::copied_files`, the verification count is
  `Stats::verified_files`; both are capped at the manifest total.
- stdout carries the summary only, so `rcca source target > log` is clean text. Without a
  TTY on stderr, nothing is drawn, no thread starts, stderr is empty.
- The failure count in the result line comes from `Stats::failure_count()`, not from the
  length of the example list: the store is bounded (32 examples, 64 KiB), the count is
  not. Failure text is flattened to one line before printing. The count lives in an
  `AtomicUsize` (`failure_total`) so a poisoned examples mutex cannot turn a failed run
  into exit 0.
- The summary's `Transfer` row counts regular files only and pairs them with the copy
  module's byte totals; the `Verify` row's byte figure covers only the files whose source
  side was actually hashed (`checked_bytes`), so a missing target contributes 0.
- Symlinks are collected in `Manifest::links` and reported as a stderr note,
  never silently dropped. Their names go through the same path rules as regular entries
  (length, Windows-reserved names, temp-name pattern), so a bad link name fails the
  preflight instead of colliding with the startup cleanup later. A source that holds only
  symlinks has an empty file list but is still copied. Special files never reach the copy:
  they fail the preflight (`skipped_special` and `first_special` only build that message).
- Both phases are serial. Within each verification file, source and target are read and
  hashed simultaneously in two scoped threads; each side streams sequentially, so nothing
  random-accesses the card or the disk. Verification collects one outcome per file and
  reports in manifest order.
- The label is dim, everything else default colour. Colour follows the environment:
  `NO_COLOR`, `TERM=dumb` or a non-TTY stderr disable it.
- `fs_type_name` / `free_space` return `None` where rcca has no implementation (the current
  Windows build). Both volume guards (4 GiB on FAT, free space) are then skipped, and a
  stderr warning says so; never make them fail silently.

## Definition of done

- `make test` and `make lint` green; `make dist` rebuilt when the change is user visible,
  with `cd dist && shasum -a 256 -c SHA256SUMS` passing.
- Interface changes update the `src/ui.rs` unit tests (column alignment, degradation
  order, width bound) and the sample in `README.md`.
- Changes that touch copy semantics (mirror delete, progress accounting, excludes,
  verification outcomes) extend the unit tests in `src/` and keep the exit codes above
  intact.

## Documentation

- `README.md` is the user-facing document: build, usage, behaviour, exit codes, sample
  output, interface rules. There are no design documents; the code is the specification,
  so a behaviour change updates README and code together.
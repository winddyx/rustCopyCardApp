# rustCopyCardApp project conventions

## Identity

- Package `rustcopycardapp`; library and binary are both `rcca` (`[lib]` / `[[bin]]` in
  `Cargo.toml`). Current version is `4.0.1`.
- Working branch `main`; branches `v1`/`v2`/`v3` keep the earlier engines for reference
  (hand-written, embedded sy, embedded oc-rsync). The current line delegates the copy to
  an external `oc-rsync` or system `rsync` process.
- Remote `fork` is `git@github.com:winddyx/rustCopyCardApp.git`, the user's own public
  repository; its `main` carries this line of work (`git push fork main`). Upstream
  nijaru/sy is never touched (no PRs, no issues, no feature requests).
- Behaviour changes bump `Cargo.toml` and add `git tag -a vX.Y.Z`.
- License: MIT (`LICENSE`, Copyright (c) 2026 winddyx). The vendored `oc-rsync` source
  and the binaries built from it stay GPL-3.0-or-later, as separate programs; `rcca` must
  not link the engine.

## Who does what

- `src/engine/external.rs` resolves the engine: an executable whose name starts with
  `oc-rsync` in the directory of the running `rcca` executable first, then an executable
  `rsync` from `PATH`. The architecture suffix is ignored; multiple candidates are probed
  with `--version`, exact `oc-rsync` first, and candidates for another architecture are
  skipped. A present but non-executable local match is an error, not a silent fallback.
- The engine is invoked as
  `-rlpt --delete --delay-updates --progress --out-format=%i %l %n <source>/ <target>`.
  `-v` must not be used: `oc-rsync` does not handle it consistently. Byte counts and
  per-file records come from `--progress` plus `--out-format`; file names are not shown.
- `src/engine/output.rs` parses the engine's stdout. Itemized lines (`%i %l %n`) produce
  created/updated/deleted counts and transferred bytes; progress lines produce live byte
  increments; other lines are either a file name (only used to reset the byte baseline)
  or chatter. Never forward the engine's stdout to rcca's stderr.
- The source is passed by content (`<source>/`): the target receives the contents of the
  source directory, not an extra level named after it.
- Mirror semantics are fixed: `--delete`, with no percentage cap. No switch exposes
  anything else. The engine runs on every invocation, including a source with no regular
  files: an empty source still has to delete the target's extra files, a symlink-only
  source still has to copy the links, and a tree of empty directories still has to be
  created. Never short-circuit the copy because the manifest is empty.
- rcca owns the preflight (path nesting, writable target, free space, 4 GiB cap on FAT,
  unreadable sources, special files), the manifest from `src/scan.rs`, XXH64 verification
  in `src/verify.rs`, the single progress line in `src/ui.rs`, the summary in
  `src/report.rs` and the exit codes.
- The target is resolved without creating it (`resolve_target`), so a layout that is
  rejected with exit 2 never leaves a directory behind. It is created only after the
  nesting check, then canonicalised and checked once more.
- The writable-target probe (`check_writable`) is created with `create_new`, never with a
  plain `fs::write`: a pre-placed symlink named like the probe would otherwise redirect the
  write into whatever it points at. A taken candidate name means the next name is tried.
- Special files (fifo, socket, device) are a preflight failure with exit 3, naming the
  first one. The engine handles only regular files and symlinks: it would read a fifo as a
  normal file and block on it forever. Do not turn this back into a note.

## Engine output and statistics

- `%i` is an 11-column itemize string, followed by `%l` (source length) and `%n` (name).
  A `+` run in columns 3-11 means the entry is new; `*deleting` lines count deletions.
- `files_created` includes new directories and symlinks. `files_updated` counts only
  regular files whose content was moved. `bytes_transferred` sums `%l` for those regular
  files, not the engine's wire bytes.
- Skipped regular files are computed in `main.rs` as `manifest.files.len() -
  transferred_files`, plus the preflight's unreadable count. Do not take it from the
  engine's summary.
- A non-zero engine exit aborts the run with exit code 1 and prints the engine's stderr;
  no summary is printed. The full stdout parser must keep reading while stderr is being
  drained on a separate thread, otherwise a full pipe deadlocks the child.
- `--skip-unreadable` removes the files from rcca's manifest and passes literal anchored
  `--exclude` rules to the engine, so the file is not attempted and counts as exactly one
  problem. Escaping must cover `\ * ? [ ] { }`.

## vendor/oc-rsync

- Vendored from `oferchen/rsync` `v0.6.4` (commit `94226093b02650dde1e6f264dbfdf9f00716a078`).
  Keep the full source because `make dist` builds the `oc-rsync` binary from it.
- Four patches, documented in `vendor/oc-rsync/PATCHES.md`: acceptance of the outer
  repository when finding the workspace root, pure-Rust `zlib-rs` defaults, no jemalloc on
  musl, and no asm checksum backends on musl. Any vendor change updates `PATCHES.md` in the
  same commit.
- `oc-rsync` stays GPL-3.0-or-later (`vendor/oc-rsync/LICENSE`). It is a separate process;
  `rcca` itself remains MIT and must not link it.

## Commands

- `make dist`: wipes `dist/`, then builds five targets: `aarch64-apple-darwin`,
  `x86_64-pc-windows-gnu`, `x86_64-unknown-linux-musl`,
  `armv7-unknown-linux-musleabihf`, `aarch64-unknown-linux-musl`. For each target it
  builds both `rcca` and the vendored `oc-rsync` (`--no-default-features`, separate
  `target/oc-rsync` dir). Artifacts are the five `dist/rcca-*` files, the five matching
  `dist/oc-rsync-*` files and `SHA256SUMS`. All architectures land in one directory, and
  rcca selects the runnable `oc-rsync-*` by prefix plus a `--version` probe.
- Cross compiling needs the rustup targets above, Homebrew `mingw-w64` for Windows and
  `zig` for the musl Linux targets. `scripts/zig-cc.sh` / `scripts/zig-ar.sh` wrap zig as
  the C compiler and `rust-lld` links. armv7 additionally links an empty `libatomic.a`
  (ARMv7 has native 64-bit atomics) that the recipe creates under `target/armv7-support`.
- `make test` (`cargo test`): 67 unit tests in `src/`, 33 integration tests in `tests/`
  (`cli_flow.rs`, `failure_paths.rs`). Integration tests use whichever engine is installed
  on the test machine.
- `make lint`: `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`.

## Invariants

- Exit codes: 0 success; 1 copy failure (including a missing/unusable engine or engine
  errors) or verification failure; 2 usage error (nesting, unknown option); 3 preflight
  failure; 130 Ctrl-C during the copy or verification.
- Verification hashes only when both sides are regular files (`symlink_metadata` +
  `is_file()` before any `File::open`, `describe_type` for the message). A target that is a
  symlink, directory or fifo is an `Outcome::Failed`, never `Matched`: following a link
  would hash the source through the target and report an un-copied file as verified, and
  opening a fifo blocks forever. Keep this check before the hashing.
- One Ctrl-C handler is installed before the copy engine starts. The first signal sets the
  cancel flag and forwards `SIGINT` to the engine through `Stats::request_stop`, so a signal
  sent only to rcca cannot leave an engine writing to the target; the engine is reaped and
  the run exits 130 without a summary. The verification phase reuses the same handler: the
  first signal asks for a graceful stop (finish the current file, print the summary, exit
  130), a second one exits immediately with 130 without printing the summary. Verification
  only checks the flag between files, so the second signal is the way out of a long
  single-file hash.
- `--clean-stale` removes temp-named files and entire `.~tmp~` staging directories (whose
  contents use normal file names). Do not go back to filtering only file names: that misses
  the directory `--delay-updates` leaves behind after an interrupt.
- An engine error aborts the copy without a summary. Per-file errors are therefore not
  individually accumulated by rcca; the engine's stderr is what the user sees.
- `--delay-updates` stages new files in `.~tmp~` and renames them into place after the
  transfer, so a final name never holds half the content. A target symlink at a copied
  path is replaced, not followed.
- Verification deletes a mismatching target file by default; `--keep-bad` quarantines it
  as `.<name>.badhash`. A final file name therefore means "verified", except a file
  removed by `--skip-unreadable`, which is never verified.

## Terminal output (easiest place to break things)

- Exactly one line, redrawn in place on stderr, no bars, no speed, no ETA:
  `label  percentage  done/total bytes  done/total files`. No file name is shown.
- Percentage denominator is twice the total source bytes: copy fills the first half,
  verification the second. The copy numerator grows from the engine's progress lines and
  is aligned to the manifest total when the copy ends; the verify numerator is bytes read,
  halved because both sides are read. When the denominator is 0 (every source file is
  empty) the percentage column shows `-`.
- The byte columns after the percentage cover one phase against the total source bytes
  themselves (`ui::phase_bytes`), never the doubled percentage denominator: `COPY`
  measures copied bytes, `VERIFY` restarts at zero and measures verified bytes. Keep the
  two denominators separate.
- Labels `SCAN` / `COPY` / `VERIFY` are padded to 6 columns; the file-count column is the
  last field. The copy count is `Stats::copied_files`, the verification count is
  `Stats::verified_files`; both are capped at the manifest total.
- stdout carries the summary only, so `rcca source target > log` is clean text. Without a
  TTY on stderr or with `--quiet`, nothing is drawn, no thread starts, stderr is empty.
- The failure count in the result line comes from `Stats::failure_count()`, not from the
  length of the example list: the store is bounded (32 examples, 64 KiB), the count is
  not. `--verbose` raises both bounds so its list is complete. Failure text is flattened
  to one line before printing. The count lives in an `AtomicUsize` (`failure_total`) so a
  poisoned examples mutex cannot turn a failed run into exit 0.
- The summary's `Transfer` row counts regular files only and pairs them with the engine's
  `%l` totals; the `Verify` row's byte figure covers only the files whose source side was
  actually hashed (`checked_bytes`), so a missing target contributes 0.
- Symlinks are counted in `Manifest::skipped_symlinks` and reported as a stderr note,
  never silently dropped. A source that holds only symlinks has an empty manifest but is
  still copied. Special files never reach the copy: they fail the preflight
  (`skipped_special` and `first_special` only build that message).
- Both phases are serial. Verification collects one outcome per file and reports in
  manifest order.
- The label is dim, everything else default colour. `--color auto|always|never`; `NO_COLOR`
  or `TERM=dumb` disables colour.
- `fs_type_name` / `free_space` return `None` where rcca has no implementation (the current
  Windows build). Both volume guards (4 GiB on FAT, free space) are then skipped, and a
  stderr warning says so; never make them fail silently.

## Definition of done

- `make test` and `make lint` green; `make dist` rebuilt when the change is user visible,
  with `cd dist && shasum -a 256 -c SHA256SUMS` passing.
- Interface changes update the `src/ui.rs` unit tests (column alignment, degradation
  order, width bound) and the sample in `README.md`.
- Changes that touch engine semantics (mirror delete, progress parsing, excludes) run
  `tests/cli_flow.rs` and `tests/failure_paths.rs` and keep the exit codes above intact.

## Documentation

- `README.md` is the user-facing document: build, engine selection, options, exit codes,
  sample output, interface rules. There are no design documents; the code is the
  specification, so a behaviour change updates README and code together.

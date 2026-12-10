# rustCopyCardApp

Camera card mirror and verification tool, binary name `rcca`. Everything runs inside one
process: preflight checks, the source manifest, a serial single-file mirror, two-way
simultaneous XXH64 verification, the live progress line, the summary and the exit codes.
The copy itself reuses the local-copy module of the vendored `oc-rsync`
([oferchen/rsync](https://github.com/oferchen/rsync), GPL-3.0-or-later) under
`vendor/oc-rsync`; no external engine binary is started or needed.

## Build

```bash
make dist               # release build: wipe dist/, build every target, write checksums
cargo build --release   # current platform only, binary at target/release/rcca
```

`make dist` produces five `rcca` artifacts and `SHA256SUMS`:

- `dist/rcca-macos-arm64`: macOS arm64.
- `dist/rcca-windows-x64.exe`: Windows x64.
- `dist/rcca-linux-x64`: Linux x86-64, static musl.
- `dist/rcca-linux-armv7`: Linux ARMv7 hard-float (Raspberry Pi 2/3 in 32-bit mode),
  static musl.
- `dist/rcca-linux-armv8`: Linux ARMv8 / aarch64, static musl.
- `dist/SHA256SUMS`: SHA-256 of the five binaries, verify with
  `cd dist && shasum -a 256 -c SHA256SUMS`.

The copy engine is linked into `rcca` from the vendored source with
`default-features = false` plus `lazy-metadata`, so the cross builds stay pure Rust
(no zstd/lz4/xattr C dependencies). The four build patches needed for this repository
are documented in `vendor/oc-rsync/PATCHES.md`.

The three Linux binaries are fully static (no glibc, no OpenSSL shared library), so they
run on any distribution. Cross toolchains needed on macOS:

```bash
rustup target add x86_64-unknown-linux-musl armv7-unknown-linux-musleabihf aarch64-unknown-linux-musl
rustup target add x86_64-pc-windows-gnu     # Windows, plus: brew install mingw-w64
brew install zig                            # C compiler/sysroot for the musl targets
```

`scripts/zig-cc.sh` and `scripts/zig-ar.sh` wrap `zig` as the cross C compiler;
`rust-lld` from the toolchain does the linking. Every `make dist` run wipes `dist/` first,
so no stale artifact survives.

Other entry points: `make test` runs every test, `make lint` runs clippy plus the
format check, `make clean` removes `target/` and `dist/`.

## Usage

```bash
rcca <source> <target>
```

There are no options: `rcca` has exactly one job. The contents of the source directory
are mirrored into the target root (a one-way mirror: files and directories in the target
that do not exist in the source are deleted), then every regular file is verified by
reading both sides and comparing XXH64 hashes.

The mirror runs on every invocation, including a source that holds no regular files: an
empty source directory deletes the target's extra files, a source with only symlinks
copies those links, and a tree of empty directories is created on the target. Such a run
verifies nothing and reports `0/0 passed`.

At startup `rcca` removes leftover temp entries from the target (`.rsync-partial-*`,
`.~tmp~` staging directories and files, `.sy-*.tmp`, `.*.rcptmp`) left by an interrupted
previous run, and prints how many it removed.

## Behaviour

- The copy is single-file serial: the source is read sequentially and the target written
  sequentially, with buffered I/O backed by the system page cache. Nothing random-accesses
  the card or the disk. Symlinks, permission bits and modification times are preserved.
- Unreadable source files are skipped: each is excluded from the copy via a literal
  filter rule, listed once as a problem (with the reason the open failed), and the run
  exits 1. The rest of the tree is mirrored and verified as usual.
- A target file that fails verification is renamed to `<name>.error` in place (an existing
  `.error` file is overwritten), so a final file name always means "verified" while the
  rejected content stays on disk for inspection.
- The copy stages every new file in a `.~tmp~` holding directory and renames it into place
  only after the transfer completes, so the target never holds a final name with half the
  content. Files skipped because they are unchanged are left in place.
- A copy error aborts the run with exit code 1 and prints the error; no summary is printed
  in that case.
- Ctrl-C during the copy ends the process at once with 130 and no summary (the in-process
  copy cannot be paused mid-file); `.~tmp~` entries may remain and are removed at the
  start of the next run. During verification the first Ctrl-C stops after the file being
  hashed (summary printed, exit code 130), a second one ends the process at once with 130
  and no summary. Verification only checks the flag between files, so the second signal is
  the way out of a long single-file hash.
- Verification compares the XXH64 of source and target from `rcca`'s own manifest, and both
  sides must be regular files: a target that is a symlink, directory or fifo is reported
  as a problem instead of being hashed through. The copy replaces a symlink at the target
  path with the copied file instead of writing through it.
- Symbolic links are copied as links but are not verified (only regular files are); a
  one-line note on stderr says so.
- The free-space preflight assumes a full copy (102% of the source bytes plus 64 MiB). On
  platforms where `rcca` cannot read the volume (the current Windows build), the
  free-space and 4 GiB FAT checks are skipped and a warning is printed instead of failing
  silently.

## Terminal output

While running there is exactly one line of text, redrawn in place. No progress bars, no
speed, no ETA:

```
SCAN   128 files
COPY     23%    5.1/11.0 GiB  30/128
VERIFY   75%    5.5/11.0 GiB  96/128
VERIFY  100%   11.0/11.0 GiB  128/128
```

- Phase labels `SCAN` / `COPY` / `VERIFY` are padded to 6 columns, so the file column
  starts at column 8 and never moves when the phase changes.
- The percentage covers the whole run: the denominator is twice the total source bytes,
  the copy fills the first half and verification the second. During the copy the
  numerator grows in real time with the bytes reported by the copy module, and is aligned
  to the manifest total when the copy ends; during verification it grows with the bytes
  actually read (both sides are read, so that count is halved). A fully successful run
  ends with the numerator equal to the denominator. When the denominator is 0 (every
  source file is empty) the percentage column shows `-`.
- The byte columns after the percentage cover one phase only, so their denominator is the
  total source bytes itself, never twice that amount. The copy is measured in copied
  bytes, and verification restarts from zero and is measured in verified bytes (one side
  of the two reads). Numbers and denominator use the denominator's unit and a fixed width,
  so the digits never shift while the line is redrawn.
- The last column is the file count, `done/total`: during the copy it counts regular
  files actually transferred; during verification it counts files already checked
  (passed, failed or missing). No file name is shown. On a narrow terminal the count is
  dropped first, then the byte columns, leaving label and percentage.
- Colour follows the environment: `NO_COLOR`, `TERM=dumb` or a non-TTY stderr disable it.
  The label is dim, everything else uses the default colour.

The summary on stdout looks like this:

```
SRC  /Volumes/CARD/DCIM
DST  /backup/card-01

  Files      91 files · 5.6 GiB · 02:41
  Copy       0 created · 0 updated · 91 skipped · 0 deleted
  Transfer   0 files · 0 B
  Verify     91 files · 5.6 GiB · 91/91 passed

  ✓ All files copied and verified
```

`Files` is the manifest (elapsed time at the end), `Copy` is the copy module's accounting
(`created` includes directory and symlink entries), `Transfer` counts the regular files
actually moved (finished transfers only, symlinks excluded), and `Verify` reports the
files checked, their total size and how many passed; a file that was never hashed (target
missing, source changed) contributes nothing to that size. On failure the last line
becomes `! Failed: N problems, listed below` with an indented list of up to 20 examples;
the number is the real total. On Ctrl-C it becomes `! Interrupted: …` and the exit code
is 130.

Progress goes to stderr and stdout carries only the summary, so
`rcca source target > log.txt` yields clean text. When stderr is not a TTY nothing is
drawn and no thread is started: stderr stays empty.

Both phases process files serially. Within each file during `VERIFY`, source and target are read and hashed simultaneously
in two threads (`std::thread::scope`) to overlap reads across separate devices.

## Exit codes

- 0: copy and verification both succeeded.
- 1: copy failure, verification failure, or skipped unreadable source files.
- 2: usage error (source equals or nests with the target, unknown option, ...).
- 3: preflight failure (source unusable, not enough space, 4 GiB cap on FAT, special file
  in the source, path rule conflict, target not writable).
- 130: interrupted with Ctrl-C during the copy or verification.

## Tests

```bash
make test
make lint
```

`make test` reports 54 unit tests and 31 integration tests. The integration tests run the
real binary end to end; no engine installation is needed on the test machine.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE). `rcca` links the local-copy module of the
vendored `oc-rsync`, which is derived from [oferchen/rsync](https://github.com/oferchen/rsync)
v0.6.4 and licensed under GPL-3.0-or-later (`vendor/oc-rsync/LICENSE`); the combined work
is therefore distributed under the same license.
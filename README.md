# rustCopyCardApp

Camera card verification and copy tool, binary name `rcca`. The file copy is delegated to
an external engine: an `oc-rsync` binary placed next to `rcca` (any architecture suffix is
accepted), or the system `rsync` when there is none. Preflight checks, the source manifest,
two-way simultaneous XXH64 verification, the live progress line, the summary and the exit
codes are handled by `rcca` itself.

## Build

```bash
make dist               # release build: wipe dist/, build every target, write checksums
cargo build --release   # current platform only, binary at target/release/rcca
```

No copy engine is linked into `rcca`; the engine is chosen at run time (see below), so
building needs no `rsync` development files and no vendored engine source.

`make dist` produces five `rcca` artifacts, five matching `oc-rsync` artifacts and
`SHA256SUMS`:

- `dist/rcca-macos-arm64` / `dist/oc-rsync-macos-arm64`: macOS arm64.
- `dist/rcca-windows-x64.exe` / `dist/oc-rsync-windows-x64.exe`: Windows x64.
- `dist/rcca-linux-x64` / `dist/oc-rsync-linux-x64`: Linux x86-64, static musl.
- `dist/rcca-linux-armv7` / `dist/oc-rsync-linux-armv7`: Linux ARMv7 hard-float
  (Raspberry Pi 2/3 in 32-bit mode), static musl.
- `dist/rcca-linux-armv8` / `dist/oc-rsync-linux-armv8`: Linux ARMv8 / aarch64, static musl.
- `dist/SHA256SUMS`: SHA-256 of all ten binaries, verify with
  `cd dist && shasum -a 256 -c SHA256SUMS`.

`oc-rsync` is built from the vendored source under `vendor/oc-rsync` with
`--no-default-features`; the four build patches needed for this repository are documented
in `vendor/oc-rsync/PATCHES.md`. Both binaries are placed in the same directory, so the
`rcca` artifact picks the matching `oc-rsync` by filename prefix.

The three Linux binaries are fully static (no glibc, no OpenSSL shared library), so they
run on any distribution. Cross toolchains needed on macOS:

```bash
rustup target add x86_64-unknown-linux-musl armv7-unknown-linux-musleabihf aarch64-unknown-linux-musl
rustup target add x86_64-pc-windows-gnu     # Windows, plus: brew install mingw-w64
brew install zig                            # C compiler/sysroot for the musl targets
```

`scripts/zig-cc.sh` and `scripts/zig-ar.sh` wrap `zig` as the cross C compiler;
`rust-lld` from the toolchain does the linking. Every `make dist` run wipes `dist/` first,
so no stale artifact survives. All five architectures land in the same directory; `rcca`
ignores the ones it cannot execute.

Other entry points: `make test` runs every test, `make lint` runs clippy plus the
format check, `make clean` removes `target/` and `dist/`.

## Copy engine

The engine is resolved in this order:

1. An executable whose file name starts with `oc-rsync` in the directory that holds the
   running `rcca` executable. The architecture suffix is ignored: `oc-rsync`,
   `oc-rsync-macos-arm64` and `oc-rsync-windows-x64.exe` all match.
2. An executable named `rsync` (`rsync.exe` on Windows) found through `PATH`.

When the directory holds several prefixed candidates, the exact `oc-rsync` name wins,
then the others are tried in name order with `--version`; candidates for another
architecture are skipped. A matching file that is not executable is reported as a copy
failure instead of silently falling back to the system engine. If neither an
`oc-rsync` candidate nor a system `rsync` exists, the run fails with exit code 1 and says
where the engine is expected.

The engine is invoked with these arguments:

```
-rlpt --delete --delay-updates --progress --out-format=%i %l %n <source>/ <target>
```

`-rlpt` mirrors the contents recursively and keeps symlinks, permission bits and
modification times without requiring root (`-o`/`-g` are deliberately not used). Excluded
unreadable files are passed as literal anchored `--exclude` rules. `-v` is not used:
`oc-rsync` does not handle it consistently, so byte counts and per-file records come
from `--progress` and `--out-format` instead. rcca does not display file names.

## Usage

```bash
rcca <source> <target> [OPTIONS]
```

The contents of the source directory are copied into the target root;
`--keep-source-name` switches to `dst/<source name>/...`.

The copy is a one-way mirror: files and directories in the target that do not exist in
the source are deleted (`--delete` semantics, with no percentage cap).

The mirror runs on every invocation, including a source that holds no regular files: an
empty source directory deletes the target's extra files, a source with only symlinks
copies those links, and a tree of empty directories is created on the target. Such a run
verifies nothing and reports `0/0 passed`.

## Options

- `--keep-source-name`: keep the source directory name in the target layout.
- `--skip-unreadable`: carry on past unreadable source files instead of failing the
  preflight. Each such file is excluded from the copy via a literal filter rule, listed
  once as a problem (with the reason the open failed), and the run exits 1.
- `--force`: continue even when the target looks too small.
- `--fail-fast`: stop verification on the first failure (copy errors already abort
  immediately).
- `--quiet`: draw nothing, print the summary only.
- `--verbose`: keep and print the complete failure list instead of the first 20.
- `--keep-bad`: quarantine mismatching target files as `.<name>.badhash` instead of
  deleting them.
- `--verify-no-cache`: bypass the page cache while hashing (macOS `F_NOCACHE`, Linux
  `posix_fadvise`).
- `--clean-stale`: remove leftover temp entries (`.rsync-partial-*`, `.~tmp~` staging
  directories and files, `.sy-*.tmp`, `.*.rcptmp`) from the target before starting.
- `--color auto|always|never`: colour policy for the progress line, default `auto`.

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
  numerator grows in real time with the bytes reported by the engine's `--progress`
  lines, and is aligned to the manifest total when the copy ends; during verification it
  grows with the bytes actually read (both sides are read, so that count is halved). A
  fully successful run ends with the numerator equal to the denominator. When the
  denominator is 0 (every source file is empty) the percentage column shows `-`.
- The byte columns after the percentage cover one phase only, so their denominator is the
  total source bytes itself, never twice that amount. The copy is measured in copied
  bytes, and verification restarts from zero and is measured in verified bytes (one side
  of the two reads). Numbers and denominator use the denominator's unit and a fixed width,
  so the digits never shift while the line is redrawn.
- The last column is the file count, `done/total`: during the copy it counts regular
  files actually transferred; during verification it counts files already checked
  (passed, failed or missing). No file name is shown. On a narrow terminal the count is
  dropped first, then the byte columns, leaving label and percentage.
- The label is dim, everything else uses the default colour. `--color auto|always|never`,
  default `auto` (checks `NO_COLOR`, `TERM=dumb` and whether stderr is a TTY).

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

`Files` is the manifest (elapsed time at the end), `Copy` is the engine's accounting
(`created` includes directory and symlink entries), `Transfer` counts the regular files
actually moved (finished transfers only, symlinks excluded), and `Verify` reports the
files checked, their total size and how many passed; a file that was never hashed (target
missing, source changed) contributes nothing to that size. On failure the last line
becomes `! Failed: N problems, listed below` with an indented list of up to 20 examples;
the number is the real total, so `--verbose` is the way to see them all. On Ctrl-C it
becomes `! Interrupted: …` and the exit code is 130.

Symbolic links in the source are copied as links but are not verified (`rcca` can only
hash regular files); a one-line note on stderr (suppressed by `--quiet`) says so instead
of letting them disappear from the counts.

Special files (fifos, sockets, device nodes) are refused by the preflight with exit
code 3, naming the first one. Remove the file from the source and run again.

Progress goes to stderr and stdout carries only the summary, so
`rcca source target > log.txt` yields clean text. When stderr is not a TTY or `--quiet`
is given, nothing is drawn and no thread is started: stderr stays empty. The engine's own
stdout is consumed by `rcca` and never forwarded.

Both phases process files serially. Within each file during `VERIFY`, source and target are read and hashed simultaneously
in two threads (`std::thread::scope`) to overlap reads across separate devices.

## Exit codes

- 0: copy and verification both succeeded.
- 1: copy failure or verification failure (including a missing or unusable copy engine).
- 2: usage error (source equals or nests with the target, unknown option, ...).
- 3: preflight failure (source unusable, not enough space, 4 GiB cap on FAT, unreadable
  source file, special file in the source, path rule conflict, target not writable).
- 130: interrupted with Ctrl-C during the copy or verification.

## Behaviour notes

- `--delay-updates` stages every new file in a `.~tmp~` holding directory and renames it
  into place only after the transfer completes, so the target never holds a final name
  with half the content. A copy that is killed can leave `.~tmp~` entries behind; remove
  them with `--clean-stale`. Files skipped because they are unchanged are left in place.
- A non-zero exit from the engine aborts the run with exit code 1 and prints the engine's
  stderr; no summary is printed in that case.
- Ctrl-C during the copy sets the stop request and forwards `SIGINT` to the engine, so an
  interrupt sent only to `rcca` (`kill`, service managers, IDE stop buttons) still stops
  the copy instead of leaving the engine writing to the target. `rcca` waits for the engine
  and exits with 130 without a summary; `.~tmp~` staging entries may remain and are removed
  by `--clean-stale` on the next run. During verification the first Ctrl-C stops after the
  file being hashed (summary printed, exit code 130), a second one ends the process at once
  with 130 and no summary. Verification only checks the flag between files, so the second
  signal is the way out of a long single-file hash.
- Verification compares the XXH64 of source and target from `rcca`'s own manifest, and both
  sides must be regular files: a target that is a symlink, directory or fifo is reported
  as a problem instead of being hashed through. The copy engine replaces a symlink at the
  target path with the copied file instead of writing through it. Mismatching target files
  are deleted by default, `--keep-bad` quarantines them, so a final file name always means
  "verified".
- Symbolic links are copied as links but are not verified (only regular files are).
- Metadata: modification times (`-t`) and permission bits (`-p`) are preserved.
- The free-space preflight assumes a full copy (102% of the source bytes plus 64 MiB), so
  a re-run into a nearly full target can be refused even though most files will be
  skipped; `--force` overrides it. On platforms where `rcca` cannot read the volume (the
  current Windows build), the free-space and 4 GiB FAT checks are skipped and a warning
  is printed instead of failing silently.
- Without a TTY or with `--quiet` nothing is drawn, only the summary is printed.

## Tests

```bash
make test
make lint
```

The integration tests run against the engine that is installed on the test machine
(same-directory `oc-rsync` or system `rsync`). `make test` reports 67 unit tests and 33
integration tests.

## License

MIT, see [LICENSE](LICENSE).

The vendored copy engine under `vendor/oc-rsync` and the `oc-rsync-*` binaries built from
it are derived from [oferchen/rsync](https://github.com/oferchen/rsync) v0.6.4 and are
licensed under GPL-3.0-or-later (`vendor/oc-rsync/LICENSE`). They are separate programs:
`rcca` itself stays MIT and does not link the engine.

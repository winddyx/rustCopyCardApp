# Vendored oc-rsync patches

Vendored from [oferchen/rsync](https://github.com/oferchen/rsync) `v0.6.4`
(commit `94226093b02650dde1e6f264dbfdf9f00716a078`).

## 1. Build from inside another repository

`crates/branding/build.rs` asks git for the workspace root. When this source is vendored
inside the rcca repository, git reports the outer rcca root, whose `Cargo.toml` has no
`workspace.metadata.oc_rsync`, and the build panics.

The patch accepts the git answer only when that root carries the metadata, and otherwise
walks up from the branding crate to the nearest `Cargo.toml` that declares
`[workspace.metadata.oc_rsync]`. Upstream builds inside its own checkout are unaffected.

Reapply this patch when upgrading the vendored source.

## 2. Pure-Rust zlib default

`crates/compress/Cargo.toml` and `crates/protocol/Cargo.toml` default to `zlib-ng`,
whose C archives do not link with the direct `rust-lld` invocation used by the musl
cross builds. The vendored copies default to `zlib-rs` instead: pure Rust, no C compiler
on the link line, and still supports `--compress`. zstd/lz4 stay opt-in features and are
not used by the local copy path.

## 3. No jemalloc on musl

The binary selects jemalloc on every Unix target. Its C archive does not link through
the direct `rust-lld` invocation used by the musl cross builds (undefined `_rjem_*`
symbols). The vendored copy keeps jemalloc for non-musl Unix and uses the system
allocator on musl; the allocator tuning block is gated the same way.

## 4. No assembly checksum backends on musl

`crates/checksums` enables `sha1`/`sha2`/`md-5` asm on non-macOS Unix. The aarch64
`sha1-asm` build passes `-march=armv8-a+crypto` in a spelling zig rejects. The vendored
copy keeps asm for glibc Unix and uses the pure-Rust backends on musl; those still select
SHA-NI / crypto extensions at run time through `cpufeatures`.

## 5. Adaptive compression match gated on features

`crates/engine/src/local_copy/context_impl/state.rs` matches `CompressionAlgorithm`
handling `Zlib` and, behind `#[cfg(feature = "zstd")]`, `Zstd`, then a `_ => None`
wildcard. rcca builds the engine with `default-features = false`, so the enum has only
`Zlib` and the wildcard is an unreachable pattern warned about on every target. The
vendored copy gates the wildcard with `#[cfg(feature = "lz4")]`: `Lz4` is the only
variant beyond `Zlib`/`Zstd`, so the arm stays exhaustive in every feature combination
(zlib-only, lz4, zstd, lz4+zstd) with no warning.

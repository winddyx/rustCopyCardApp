//! 校验阶段：逐文件对源与目标同时（双端并发）计算 XXH64 摘要并比对。
//!
//! 仅按单文件串行调度（job=1），避免多文件并发对存储卡造成随机寻道抖动；
//! 对单个文件则在 `std::thread::scope` 内同时开启源端与目标端两条读取流水线。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use xxhash_rust::xxh64::Xxh64;

use crate::paths::{error_rel_path, error_rel_path_indexed, RelPath};
use crate::scan::{Entry, Manifest};
use crate::stats::Stats;

/// 校验结果汇总。
///
/// 三个 `Vec<String>` 分别对应"摘要不一致"、"目标缺失"和"读取或检查出错"，
/// 之所以存成字符串而不是枚举，是因为它们最终会直接拼进报告的失败列表。
#[derive(Debug, Default)]
pub struct VerifyReport {
    // 通过校验的文件数。
    pub matched: usize,
    /// 所有被检查过的文件字节数，与结果无关。
    pub checked_bytes: u64,
    // 摘要不一致的文件，每项是"路径: 原因"。
    pub mismatched: Vec<String>,
    // 目标文件缺失的文件。
    pub missing: Vec<String>,
    // 读取或检查过程中出错的文件。
    pub errors: Vec<String>,
}

/// 计算文件的 XXH64（种子为 0），不上报进度。
///
/// 这里临时分配了一个缓冲区交给 `hash_stream`；需要复用缓冲区以提升性能的调用方
/// （下面的并发循环）直接调用 `hash_stream`。
pub fn hash_file(path: &Path, chunk: usize) -> io::Result<u64> {
    // `vec![0u8; chunk]` 按块大小分配零初始化缓冲区，`u8` 保证每个字节都被定义。
    let mut buffer = vec![0u8; chunk];
    // 不需要进度的场合传一个空回调，避免把两种用法写成两份实现。
    hash_stream(path, &mut buffer, &mut |_| {})
}

/// 分块读取文件并计算哈希，每读完一块回调一次。
///
/// 参数设计值得注意：缓冲区由调用方提供（`&mut [u8]`），因此同一块内存能在多个文件之间
/// 复用，不必每个文件重新分配。回调写成 `&mut dyn FnMut(u64)`，用动态分发换取
/// 更少的单态化代码；`u64` 是本次读到的字节数。
pub fn hash_stream(
    // 要读取的文件路径。
    path: &Path,
    // 复用的缓冲区，长度决定每次最多读多少字节。
    buffer: &mut [u8],
    // 每块读取后的回调，参数是本次读到的字节数。
    on_chunk: &mut dyn FnMut(u64),
) -> io::Result<u64> {
    // `File::open` 失败会作为 `Err` 由 `?` 直接向上返回，错误类型都是 `io::Error`。
    let file = File::open(path)?;
    // 种子为 0，与 `hash_file` 以及外部工具的口径保持一致。
    let mut hasher = Xxh64::new(0);
    // 把文件移动进局部变量，后面用它的 `Read` 实现。
    let mut reader = file;
    loop {
        // `read` 尽量填满缓冲区，返回实际读到的字节数；不保证一次读完。
        let n = match reader.read(buffer) {
            // 返回 0 表示到达文件末尾，跳出循环。
            Ok(0) => break,
            Ok(n) => n,
            // `Interrupted` 表示读到一半被信号打断，重试即可，不算错误。
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            // 其他错误原样向上抛。
            Err(err) => return Err(err),
        };
        // `&buffer[..n]` 只取实际读到的部分；`Read::read` 不保证填满整个缓冲区。
        hasher.update(&buffer[..n]);
        // `n as u64` 显式转换，回调参数统一用 `u64`。
        on_chunk(n as u64);
    }
    // 取出最终摘要，作为函数返回值。
    Ok(hasher.digest())
}

/// Windows 上只读属性文件无法直接 `remove_file` 或被 `rename` 覆盖，操作前先清除只读位。
#[cfg(windows)]
fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(windows))]
fn clear_readonly(_path: &Path) {}

/// 单个文件的校验结果，先存起来，等全部结束后再按顺序组装报告。
///
/// 用枚举而不是元组，是为了让"匹配/缺失/不一致/出错"这四种情况在类型层面互斥。
enum Outcome {
    // 两侧摘要一致。
    Matched,
    // 目标文件不存在，载荷是相对路径。
    Missing(String),
    // 摘要不一致，载荷是解释文本。
    Mismatch(String),
    // 读取或检查出错，载荷是解释文本。
    Failed(String),
}

/// 按清单逐项校验目标文件（job=1 串行调度，单文件内源与目标双向同时读取哈希）。
///
/// `chunk` 是每次读取的块大小，也决定源端与目标端各自的缓冲区大小。
///
/// `excluded` 是 preflight 筛出的不可读文件集合：它们不在清单里，但目标里的旧副本
/// 受保护，校验失败的隔离改名不能覆盖它们，因此与清单条目一起构成"期望集合"。
pub fn run(
    manifest: &Manifest,
    excluded: &HashSet<RelPath>,
    source: &Path,
    target: &Path,
    chunk: usize,
    stats: &Stats,
) -> VerifyReport {
    let mut report = VerifyReport::default();
    let mut src_buf = vec![0u8; chunk];
    let mut dst_buf = vec![0u8; chunk];

    // 期望集合：清单里的文件、目录、符号链接，加上不可读文件，全部是相对路径。
    // 改名隔离前用它判断目标名字是否已被合法内容占用（见 `quarantine_path`）。
    let mut expected: HashSet<&Path> = HashSet::with_capacity(
        manifest.files.len() + manifest.dirs.len() + manifest.links.len() + excluded.len(),
    );
    expected.extend(manifest.files.iter().map(|e| e.rel.as_path()));
    expected.extend(manifest.dirs.iter().map(|d| d.as_path()));
    expected.extend(manifest.links.iter().map(|l| l.as_path()));
    expected.extend(excluded.iter().map(|e| e.as_path()));

    for entry in &manifest.files {
        if stats.stop_requested() {
            break;
        }
        let (outcome, checked_bytes) = verify_one(
            entry,
            &expected,
            source,
            target,
            stats,
            &mut src_buf,
            &mut dst_buf,
        );
        report.checked_bytes += checked_bytes;
        // 文件计数按“处理完”统计：通过、缺失、不一致和读取失败都算一个。
        stats.verified_files.fetch_add(1, Ordering::Relaxed);
        match outcome {
            Outcome::Matched => {
                report.matched += 1;
            }
            Outcome::Missing(message) => {
                report.missing.push(message);
            }
            Outcome::Mismatch(message) => {
                report.mismatched.push(message);
            }
            Outcome::Failed(message) => {
                report.errors.push(message);
            }
        }
    }
    report
}

/// 校验单个文件：在 `std::thread::scope` 内同时读取源与目标并计算 XXH64，
/// 返回结果以及"该文件是否真的被读过"的字节数。
fn verify_one(
    entry: &Entry,
    expected: &HashSet<&Path>,
    source: &Path,
    target: &Path,
    stats: &Stats,
    src_buf: &mut [u8],
    dst_buf: &mut [u8],
) -> (Outcome, u64) {
    let rel = entry.rel.display();
    let src = source.join(entry.rel.as_path());
    let dst = target.join(entry.rel.as_path());

    // 目标必须是常规文件，且必须在打开之前判掉，避免跟随符号链接或阻塞在 FIFO 上。
    match fs::symlink_metadata(&dst) {
        Ok(meta) if meta.is_file() => {}
        Ok(meta) => {
            return (
                Outcome::Failed(format!(
                    "{rel}: target is not a regular file ({})",
                    describe_type(&meta)
                )),
                0,
            )
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (Outcome::Missing(rel), 0),
        Err(err) => {
            return (
                Outcome::Failed(format!("{rel}: cannot inspect target: {err}")),
                0,
            )
        }
    }

    if let Ok(meta) = fs::symlink_metadata(&src) {
        if !meta.is_file() {
            return (
                Outcome::Failed(format!(
                    "{rel}: source is not a regular file ({})",
                    describe_type(&meta)
                )),
                0,
            );
        }
    }

    if let Some(issue) = stability_issue(source, entry) {
        return (Outcome::Failed(format!("{rel}: {}", issue.describe())), 0);
    }

    // 双向同时校验：源端在作用域子线程读取哈希，目标端在当前线程读取哈希。
    let (src_hash, dst_hash) = std::thread::scope(|scope| {
        let src_handle = scope.spawn(|| hash_counted(&src, src_buf, stats));
        let dst_res = hash_counted(&dst, dst_buf, stats);
        let src_res = match src_handle.join() {
            Ok(res) => res,
            Err(_) => Err(io::Error::other("source hash worker panicked")),
        };
        (src_res, dst_res)
    });

    let checked_bytes = if src_hash.is_ok() { entry.size } else { 0 };
    // 哈希结束后再核对一次源文件稳定性，防止哈希期间源被改写而误删目标。
    if let Some(issue) = stability_issue(source, entry) {
        return (
            Outcome::Failed(format!("{rel}: {}", issue.describe())),
            checked_bytes,
        );
    }

    let outcome = match (src_hash, dst_hash) {
        (Ok(a), Ok(b)) if a == b => Outcome::Matched,
        (Ok(a), Ok(b)) => {
            let mut message = format!("{rel}: hash mismatch (source {a:016X}, target {b:016X})");
            // 校验失败的目标文件改名为隔离名：保留现场便于排查，最终文件名从此只代表
            // "已校验通过"。隔离名若被清单里的其他合法条目或不可读文件的旧副本占用，
            // 改用带序号的变体（见 `quarantine_path`）；未被占用时直接覆盖同名 `.error`。
            let err_rel = quarantine_path(entry.rel.as_path(), expected);
            let bad = target.join(&err_rel);
            clear_readonly(&dst);
            clear_readonly(&bad);
            match fs::rename(&dst, &bad) {
                Ok(()) => message.push_str(&format!(", renamed to {}", err_rel.display())),
                Err(err) => {
                    message.push_str(&format!(", rename failed: {err}"));
                }
            }
            Outcome::Mismatch(message)
        }
        (Err(err), _) | (_, Err(err)) => Outcome::Failed(format!("{rel}: read failed: {err}")),
    };

    (outcome, checked_bytes)
}

/// 为校验失败的目标文件挑选隔离名。
///
/// 默认是 `<name>.error`；但这个名字若被期望集合（清单里的文件、目录、符号链接，
/// 或不可读文件的旧副本）占用，改名就会覆盖合法内容——被覆盖的条目随后校验又必然
/// 失配，制造虚假失败。此时追加数字序号（`.error2`、`.error3`……）直到找到未占用的
/// 名字。期望集合是有限的，序号循环必然在有限步内返回。
fn quarantine_path(rel: &Path, expected: &HashSet<&Path>) -> PathBuf {
    let first = error_rel_path(rel);
    if !expected.contains(first.as_path()) {
        return first;
    }
    let mut index = 2u32;
    loop {
        let candidate = error_rel_path_indexed(rel, index);
        if !expected.contains(candidate.as_path()) {
            return candidate;
        }
        index += 1;
    }
}

/// 把单个条目与复制前记录的清单比较。
///
/// `std::slice::from_ref(entry)` 把一个 `&Entry` 变成仅含一个元素的切片，
/// 从而复用 `check_stability`，不必为单条记录再写一份实现。
fn stability_issue(source: &Path, entry: &Entry) -> Option<crate::scan::SourceIssue> {
    // 返回值是 `Vec<Option<SourceIssue>>`，三步取出第一项：转迭代器、取首个、摊平 `Option`。
    crate::scan::check_stability(source, std::slice::from_ref(entry))
        .into_iter()
        .next()
        .flatten()
}

/// 描述一个条目的类型，用于"不是常规文件"这类错误信息。
fn describe_type(meta: &fs::Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "symlink"
    } else if kind.is_dir() {
        "directory"
    } else {
        "special file"
    }
}

/// 计算哈希，并把读到的字节数累加到进度行读取的计数器上。
///
/// 先取出 `&stats.hashed_bytes`，再在闭包里使用，避免闭包捕获整个 `stats`；
/// 闭包是 `FnMut`，因此可以用 `fetch_add` 修改计数。
fn hash_counted(path: &Path, buffer: &mut [u8], stats: &Stats) -> io::Result<u64> {
    // 借出字段的引用，闭包只捕获这一小段。
    let hashed = &stats.hashed_bytes;
    // 闭包按 `&mut dyn FnMut(u64)` 传入，`fetch_add` 原子累加读取字节数。
    hash_stream(path, buffer, &mut |n| {
        hashed.fetch_add(n, Ordering::Relaxed);
    })
}

// 测试模块只在 `cargo test` 时编译。
#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的块大小：4 KiB，足够小以覆盖多块读取的路径。
    const CHUNK: usize = 4096;

    #[test]
    fn empty_file_has_known_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty");
        // 空文件：`b""` 是长度为 0 的字节切片。
        fs::write(&path, b"").unwrap();
        // XXH64 对空输入的已知结果，用下划线分组的十六进制字面量便于阅读。
        assert_eq!(hash_file(&path, CHUNK).unwrap(), 0xEF46_DB37_51D8_E999);
    }

    #[test]
    fn hash_is_chunk_size_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        // 用取模构造一段可重复的伪随机数据，保证测试不依赖外部文件。
        // `0..100_000u32` 指定迭代元素的类型，`as u8` 截断成字节。
        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
        fs::write(&path, &payload).unwrap();
        // 极小的块、带余数的块和 1 MiB 的块，结果必须一致。
        let a = hash_file(&path, 1).unwrap();
        let b = hash_file(&path, 4093).unwrap();
        let c = hash_file(&path, 1024 * 1024).unwrap();
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn detection_of_mismatch() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // 源与目标内容只差一个字节，摘要必然不同。
        fs::write(src.path().join("f.bin"), b"abc").unwrap();
        fs::write(dst.path().join("f.bin"), b"abd").unwrap();
        // 用真实扫描生成清单，避免手工构造 `Entry`。
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let stats = Stats::new();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &stats,
        );
        assert_eq!(report.matched, 0);
        assert_eq!(report.mismatched.len(), 1);
        // 校验失败的目标文件被改名为 `.error`，原最终文件名不再存在。
        assert!(
            !dst.path().join("f.bin").exists(),
            "a mismatching target file is renamed away"
        );
        assert!(dst.path().join("f.bin.error").exists());
    }

    #[test]
    fn error_rename_overwrites_existing_error_file() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("f.bin"), b"abc").unwrap();
        fs::write(dst.path().join("f.bin"), b"abd").unwrap();
        // 目标位置已有一个同名 `.error` 文件：改名必须直接覆盖它。
        fs::write(dst.path().join("f.bin.error"), b"stale").unwrap();
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &Stats::new(),
        );
        assert_eq!(report.mismatched.len(), 1);
        // 覆盖后 `.error` 的内容是本次校验失败的文件（"abd"），不是旧内容。
        assert_eq!(fs::read(dst.path().join("f.bin.error")).unwrap(), b"abd");
    }

    #[test]
    fn mismatch_rename_does_not_clobber_another_manifest_file() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // 清单里同时有 `f.bin` 与 `f.bin.error`：前者校验失败时若直接改名到
        // `f.bin.error`，会覆盖后者的合法副本，后者随即又判失配，制造虚假失败。
        fs::write(src.path().join("f.bin"), b"abc").unwrap();
        fs::write(src.path().join("f.bin.error"), b"def").unwrap();
        // 目标：`f.bin` 被换（与源同大小，快检跳过，由校验抓出），
        // `f.bin.error` 是正确副本。
        fs::write(dst.path().join("f.bin"), b"xyz").unwrap();
        fs::write(dst.path().join("f.bin.error"), b"def").unwrap();
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let stats = Stats::new();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &stats,
        );
        // 只有 `f.bin` 失配；`f.bin.error` 正常通过。
        assert_eq!(report.matched, 1);
        assert_eq!(report.mismatched.len(), 1, "{:?}", report.mismatched);
        // 隔离名让开被占用的 `.error`，改用带序号的变体。
        assert!(
            report.mismatched[0].contains("f.bin.error2"),
            "{:?}",
            report.mismatched
        );
        // 合法的 `f.bin.error` 完好，坏副本落在 `f.bin.error2`，原最终名不再存在。
        assert_eq!(fs::read(dst.path().join("f.bin.error")).unwrap(), b"def");
        assert_eq!(fs::read(dst.path().join("f.bin.error2")).unwrap(), b"xyz");
        assert!(!dst.path().join("f.bin").exists());
    }

    /// 构造一对源/目标目录：`good` 个内容一致的文件，`bad` 个内容不一致的。
    fn fixture(good: usize, bad: usize) -> (tempfile::TempDir, tempfile::TempDir) {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // `{i:02}` 把序号补成两位，保证文件名排序与生成顺序一致。
        for i in 0..good {
            fs::write(src.path().join(format!("g{i:02}.bin")), b"same").unwrap();
            fs::write(dst.path().join(format!("g{i:02}.bin")), b"same").unwrap();
        }
        for i in 0..bad {
            fs::write(src.path().join(format!("b{i:02}.bin")), b"left").unwrap();
            fs::write(dst.path().join(format!("b{i:02}.bin")), b"right").unwrap();
        }
        // 返回元组，配套的临时目录会一起被移动出去，生命周期由调用方持有。
        (src, dst)
    }

    #[test]
    fn two_way_simultaneous_verification_detects_all_matches_and_mismatches() {
        let (src, dst) = fixture(12, 3);
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let stats = Stats::new();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &stats,
        );
        assert_eq!(report.matched, 12);
        assert_eq!(report.mismatched.len(), 3);
        assert_eq!(report.missing.len(), 0);
        assert_eq!(report.errors.len(), 0);
        // 12 matched files (4B src + 4B dst) + 3 mismatched files (4B src + 5B dst) = 123 bytes read.
        assert_eq!(stats.hashed_bytes.load(Ordering::Relaxed), 12 * 8 + 3 * 9);
    }

    #[test]
    fn mismatches_are_reported_in_manifest_order() {
        let (src, dst) = fixture(4, 6);
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &Stats::new(),
        );
        let names: Vec<&str> = report
            .mismatched
            .iter()
            .map(|m| m.split(':').next().unwrap())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "output order must follow manifest order");
    }

    #[test]
    fn checked_bytes_cover_every_file_that_was_looked_at() {
        let (src, dst) = fixture(3, 1);
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &Stats::new(),
        );
        assert_eq!(report.matched, 3);
        assert_eq!(report.mismatched.len(), 1);
        // 四个文件各 4 字节：失败的那一个也被读过，同样计入。
        assert_eq!(report.checked_bytes, 16);
    }

    #[test]
    fn a_missing_target_adds_no_checked_bytes() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("f.bin"), b"abc").unwrap();
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &Stats::new(),
        );
        assert_eq!(report.missing.len(), 1);
        // 目标不存在时一个字节都没读，"已检查字节"必须为 0。
        assert_eq!(report.checked_bytes, 0);
    }

    #[test]
    fn an_uninspectable_target_is_an_error_not_a_missing_file() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("f.bin"), b"abc").unwrap();
        // 目标位置上放一个目录：元数据能读到，但按文件读取会失败。
        fs::create_dir(dst.path().join("f.bin")).unwrap();
        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &Stats::new(),
        );
        // 应当归入 errors 而不是 missing。
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    }

    #[test]
    fn a_symlinked_target_is_not_verified() {
        #[cfg(unix)]
        {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            let source_file = src.path().join("f.bin");
            fs::write(&source_file, b"payload").unwrap();
            // 目标位置上放一个指回源的符号链接：跟过去哈希必然相同，
            // 但那不是"已经复制到目标卷"的证据。
            std::os::unix::fs::symlink(&source_file, dst.path().join("f.bin")).unwrap();

            let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
            let report = run(
                &manifest,
                &HashSet::new(),
                src.path(),
                dst.path(),
                CHUNK,
                &Stats::new(),
            );
            assert_eq!(report.matched, 0, "{:?}", report.mismatched);
            assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
            assert!(
                report.errors[0].contains("not a regular file"),
                "{:?}",
                report.errors
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_target_is_reported_instead_of_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // 0 字节的源文件与 0 字节的管道节点大小相同，拷贝模块会跳过它，
        // 于是打开目标做哈希时会永久阻塞——类型检查必须在这之前拦下。
        fs::write(src.path().join("f.bin"), b"").unwrap();
        let fifo = dst.path().join("f.bin");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);

        let manifest = crate::scan::scan(src.path(), dst.path()).unwrap();
        let report = run(
            &manifest,
            &HashSet::new(),
            src.path(),
            dst.path(),
            CHUNK,
            &Stats::new(),
        );
        assert_eq!(report.matched, 0);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(
            report.errors[0].contains("not a regular file"),
            "{:?}",
            report.errors
        );
    }
}

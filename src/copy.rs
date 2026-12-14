//! 复制阶段：清单驱动的目录镜像，全部用标准库实现，不内嵌任何第三方拷贝引擎。
//!
//! v6 起 rcca 不再链接外部引擎：`scan` 阶段已经遍历过源目录，拷贝模块因此直接
//! "应用清单"，不再自己遍历源。执行顺序即契约：
//!
//! 1. 建目录：清单里的每个目录都出现在目标里（含空目录）。
//! 2. 传文件：逐个常规文件快检或传输；新文件先写进 `<target>/.~tmp~` 暂存目录，
//!    `sync_all` 之后才改名到位，最终文件名因此不会承载半截内容。
//! 3. 重建符号链接：链接本身原样复制，不跟随、不解引用。
//! 4. 删除扫描：期望集合（目录、文件、链接）之外的条目全部清除；排除集合
//!    （preflight 筛出的不可读文件）在目标里的旧副本受保护不删。
//! 5. 元数据收尾：给文件与目录设置源端的权限与时间戳。目录放在删除扫描之后，
//!    避免删除操作改动目录的 mtime。
//!
//! 拷贝是单文件串行的：源端顺序读、目标端顺序写，缓冲 I/O 依赖系统页缓存，
//! 不对源或目标做随机访问。任何一步失败都直接中止运行（退出码 1），不打印汇总；
//! 删除失败同样中止——删不掉的条目不会被计为已删除。中断留下的暂存残留由下次
//! 运行开头的清理（`main.rs` 的 `clean_stale`）收走。

// 集合用于排除集合与期望集合的查找。
use std::collections::HashSet;
// 文件系统操作、时间戳类型；`Read`/`Write` 是传输循环需要的两个 trait。
use std::fs::{self, File, FileTimes};
use std::io::{self, Read, Write};
// 路径类型：`Path` 借用、`PathBuf` 拥有。
use std::path::{Path, PathBuf};

// 错误类型与清单类型：拷贝模块消费清单，失败统一转成 `Error::Copy`。
use crate::error::{Error, Result};
use crate::paths::RelPath;
use crate::scan::{Entry, Manifest, MTIME_TOLERANCE};

/// 传输缓冲区分块大小：1 MiB，与校验阶段的块大小同一量级。
///
/// 读写循环每次最多读这么多字节；缓冲区由调用方分配一次、所有文件复用。
const COPY_CHUNK: usize = 1024 * 1024;

/// 暂存目录名：与 `paths::looks_like_tmp` 和启动清理的约定一致。
///
/// 源文件名以 `.~tmp~` 开头会在 preflight 被拦下（路径规则冲突），因此暂存目录
/// 不会与镜像内容撞车。
const STAGING_DIR: &str = ".~tmp~";

/// 传给拷贝模块的选项。
#[derive(Debug, Clone)]
pub struct Options {
    /// 删除目标中源里已不存在的条目（镜像语义）。rcca 固定开启，命令行没有开关。
    pub delete: bool,
    /// 不复制、也不在删除扫描中清除的相对路径：preflight 筛出的不可读文件。
    /// 它们已从清单移除，这里只用于保护目标里的旧副本。
    pub excluded: HashSet<RelPath>,
}

/// 复制进度回调：通知界面已经搬运的字节数与完成的常规文件数。
///
/// 第一个参数是字节数，第二个参数为 `true` 表示"一个常规文件刚刚完成"：
/// 进度行据此分别累计字节与文件数。快检命中只计字节、不计文件。
pub struct Observers {
    pub on_bytes: Box<dyn Fn(u64, bool) + Send + Sync>,
}

impl Observers {
    /// 空回调，不进行任何通知（适用于不需要实时进度的测试或静默调用）。
    pub fn noop() -> Self {
        Self {
            on_bytes: Box::new(|_, _| {}),
        }
    }
}

/// 复制阶段的统计计数器。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyStats {
    /// 目标里新建的条目数，包含文件、目录与符号链接。
    pub files_created: u64,
    /// 内容被重新传输的常规文件数。
    pub files_updated: u64,
    /// 快检判定两侧一致、无需重传的常规文件数。
    pub files_skipped: u64,
    /// 目标里被删除的条目数：删除扫描与占位替换都逐项计数。
    pub files_deleted: u64,
    /// 重新传输的常规文件的总字节数（按源文件长度计）。
    pub bytes_transferred: u64,
}

/// 按清单把源目录镜像到目标目录，实时驱动进度回调并返回统计信息。
///
/// 五个步骤的顺序不能调换，理由见模块文档；每步的错误都直接上抛，
/// 调用方（`main.rs`）据此中止运行并返回退出码 1。
pub fn run(
    // 源根目录，已规范化。
    source: &Path,
    // 目标根目录，已创建并规范化。
    target: &Path,
    // `scan` 阶段生成的清单，是拷贝的唯一事实来源。
    manifest: &Manifest,
    // 删除开关与排除集合。
    opts: &Options,
    // 进度回调。
    observers: &Observers,
) -> Result<CopyStats> {
    let mut stats = CopyStats::default();
    // 暂存目录：新文件先落在这里，改名到位之后整体清除。
    let staging = target.join(STAGING_DIR);

    // 1. 建目录：清单里的每个目录都出现在目标里（含空目录）。
    create_directories(target, manifest, &mut stats)?;
    // 2. 传文件：快检命中即跳过，否则经暂存目录传输后改名到位。
    transfer_files(
        source, target, &staging, manifest, opts, observers, &mut stats,
    )?;
    // 暂存目录用完即清；删除失败无所谓——下次运行开头的清理会收走。
    let _ = fs::remove_dir_all(&staging);
    // 3. 重建符号链接：原样复制链接本身。
    create_symlinks(source, target, manifest, &mut stats)?;
    // 4. 删除扫描：期望集合之外的条目全部清除（镜像语义）。
    if opts.delete {
        delete_extraneous(target, manifest, opts, &mut stats)?;
    }
    // 5. 元数据收尾：权限与时间戳。放在删除之后，避免删除改动目录 mtime。
    apply_metadata(source, target, manifest, opts)?;

    Ok(stats)
}

/// 创建清单中的全部目录。
///
/// 已存在的目录不重建也不计数，重复运行时 `files_created` 因此为 0。
/// 占位条目不是目录时（文件或符号链接）先移除自身再建目录：与文件传输的
/// 口径一致，替换而不跟随。
fn create_directories(target: &Path, manifest: &Manifest, stats: &mut CopyStats) -> Result<()> {
    for rel in &manifest.dirs {
        let path = target.join(rel.as_path());
        // 用 `symlink_metadata` 而不是 `is_dir`：不跟随符号链接。
        match fs::symlink_metadata(&path) {
            // 已经是目录：跳过。
            Ok(meta) if meta.file_type().is_dir() => continue,
            // 文件或符号链接占位：移除自身（不跟随）并计数，再建目录。
            Ok(_) => {
                remove_entry(&path)?;
                stats.files_deleted += 1;
                fs::create_dir_all(&path).map_err(|err| directory_error(&path, err))?;
            }
            // 不存在：直接创建。
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&path).map_err(|err| directory_error(&path, err))?;
            }
            // 其他错误（权限等）如实上抛。
            Err(err) => {
                return Err(Error::copy(format!(
                    "cannot inspect {}: {err}",
                    path.display()
                )));
            }
        }
        stats.files_created += 1;
    }
    Ok(())
}

/// 建目录失败的统一错误文本。
fn directory_error(path: &Path, err: io::Error) -> Error {
    Error::copy(format!("cannot create directory {}: {err}", path.display()))
}

/// 逐个传输清单里的常规文件。
///
/// 快检命中（大小相等、mtime 在容差内）即跳过：字节计入进度但文件数不计，
/// 误跳过由后续的 XXH64 校验兜底。其余文件经 `.~tmp~` 暂存传输后改名到位。
fn transfer_files(
    source: &Path,
    target: &Path,
    staging: &Path,
    manifest: &Manifest,
    opts: &Options,
    observers: &Observers,
    stats: &mut CopyStats,
) -> Result<()> {
    // 复用的读写缓冲区：同一块内存在所有文件之间共享，不必每个文件重新分配。
    let mut buffer = vec![0u8; COPY_CHUNK];
    for entry in &manifest.files {
        // 双保险：不可读文件已由 preflight 移出清单，这里再挡一次。
        if opts.excluded.contains(&entry.rel) {
            continue;
        }
        let src = source.join(entry.rel.as_path());
        let final_path = target.join(entry.rel.as_path());
        let staged = staging.join(entry.rel.as_path());

        // 快检：目标已是常规文件、大小相等、mtime 差不超过容差 → 无需重传。
        if quick_check_matches(&final_path, entry) {
            // 字节计入前半程进度，文件数不计：与"真正搬运"的口径区分开。
            (observers.on_bytes)(entry.size, false);
            stats.files_skipped += 1;
            continue;
        }

        // 最终路径上原本就是常规文件算"更新"，其余（不存在、符号链接占位）算"新建"。
        let existed_as_file = fs::symlink_metadata(&final_path)
            .map(|meta| meta.file_type().is_file())
            .unwrap_or(false);

        transfer_one(&src, &staged, &final_path, entry, observers, &mut buffer)?;

        if existed_as_file {
            stats.files_updated += 1;
        } else {
            stats.files_created += 1;
        }
        stats.bytes_transferred += entry.size;
    }
    Ok(())
}

/// 传输单个文件：读源写暂存，`sync_all` 落盘之后改名到最终路径。
///
/// 读写循环里 `Interrupted` 是信号打断的正常现象，重试即可，不算错误。
/// 每读一块就写一块并上报进度；文件完成时以 `(0, true)` 通知"一个文件完成"。
fn transfer_one(
    src: &Path,
    staged: &Path,
    final_path: &Path,
    entry: &Entry,
    observers: &Observers,
    buffer: &mut [u8],
) -> Result<()> {
    // 暂存路径的父目录可能还不存在（暂存是另一棵树），按需创建。
    // `staged` 总在暂存目录之下，`parent` 必然存在；`unwrap_or` 只是免掉 panic 路径。
    let staged_parent = staged.parent().unwrap_or(staged);
    fs::create_dir_all(staged_parent).map_err(|err| {
        Error::copy(format!(
            "cannot create the staging directory for {}: {err}",
            entry.rel.display()
        ))
    })?;

    let mut reader = File::open(src)
        .map_err(|err| Error::copy(format!("cannot read {}: {err}", src.display())))?;
    let mut writer = File::create(staged)
        .map_err(|err| Error::copy(format!("cannot write {}: {err}", staged.display())))?;

    // 读写循环：`read` 不保证填满缓冲区，按实际读到的字节数写与上报。
    loop {
        let n = match reader.read(buffer) {
            // 返回 0 表示到达文件末尾。
            Ok(0) => break,
            Ok(n) => n,
            // 信号打断：重试，不算错误。
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(Error::copy(format!("cannot read {}: {err}", src.display())));
            }
        };
        writer
            .write_all(&buffer[..n])
            .map_err(|err| Error::copy(format!("cannot write {}: {err}", staged.display())))?;
        (observers.on_bytes)(n as u64, false);
    }

    // 数据落盘之后才改名：最终文件名从此只承载完整内容。
    writer
        .sync_all()
        .map_err(|err| Error::copy(format!("cannot flush {}: {err}", staged.display())))?;
    // 先关闭句柄再改名：Windows 上句柄未关闭时改名会失败。
    drop(writer);
    place_file(final_path, staged)?;
    // 第二个参数 `true`：一个常规文件完成，进度行据此计数。
    (observers.on_bytes)(0, true);
    Ok(())
}

/// 把暂存文件改名到最终路径。
///
/// 目标位置的符号链接先删链接本身（不穿过它），只读文件先清只读位；
/// 目录占位时 `rename` 自然报错，如实上抛。两种平台统一"先删再改名"，
/// 不依赖 `rename` 对链接的差异行为。
fn place_file(final_path: &Path, staged: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(final_path) {
        if meta.file_type().is_symlink() {
            fs::remove_file(final_path).map_err(|err| {
                Error::copy(format!(
                    "cannot remove the symlink at {}: {err}",
                    final_path.display()
                ))
            })?;
        } else {
            clear_readonly(final_path);
        }
    }
    fs::rename(staged, final_path).map_err(|err| {
        Error::copy(format!(
            "cannot move {} into place: {err}",
            final_path.display()
        ))
    })
}

/// 快检：目标已是常规文件、大小相等、mtime 差不超过容差 → 无需重传。
///
/// 用 `symlink_metadata`：目标是符号链接时不算命中（它不是常规文件）。
/// mtime 任一侧未知时不跳过——宁可多传一次，由校验兜底。
fn quick_check_matches(final_path: &Path, entry: &Entry) -> bool {
    let meta = match fs::symlink_metadata(final_path) {
        Ok(meta) => meta,
        Err(_) => return false,
    };
    if !meta.file_type().is_file() {
        return false;
    }
    if meta.len() != entry.size {
        return false;
    }
    let Some(src_mtime) = entry.mtime else {
        return false;
    };
    let Some(dst_mtime) = meta.modified().ok() else {
        return false;
    };
    // `duration_since` 在时间倒退时返回 `Err`，取 `err.duration()` 得到的仍是差值，
    // 两个方向都能比较。
    let delta = match dst_mtime.duration_since(src_mtime) {
        Ok(d) => d,
        Err(err) => err.duration(),
    };
    delta <= MTIME_TOLERANCE
}

/// 按清单原样重建符号链接：链接内容（指向）照抄，不跟随、不解引用。
///
/// 目标位置已有相同指向的链接时跳过（重复运行不重复计数）；占位条目先移除：
/// 目录连同内容整体移除（源在这个位置是链接，其下不可能有其文件，内容必然
/// 都是镜像外的多余项），文件与链接只移除自身。占位移除与删除扫描同一口径，
/// 逐项计入 `files_deleted`。
fn create_symlinks(
    source: &Path,
    target: &Path,
    manifest: &Manifest,
    stats: &mut CopyStats,
) -> Result<()> {
    for rel in &manifest.links {
        let src_link = source.join(rel.as_path());
        let dst_link = target.join(rel.as_path());
        let point_to = fs::read_link(&src_link).map_err(|err| {
            Error::copy(format!(
                "cannot read the symlink {}: {err}",
                src_link.display()
            ))
        })?;

        // 已存在且指向相同：跳过，不重建也不计数。
        if let Ok(existing) = fs::read_link(&dst_link) {
            if existing == point_to {
                continue;
            }
        }

        // 占位条目先移除。目录占位用逐项计数的 `remove_subtree`：源在这个
        // 位置是链接，其下不可能有源条目，也不可能有受保护条目，整体删除安全。
        if let Ok(meta) = fs::symlink_metadata(&dst_link) {
            if meta.file_type().is_dir() {
                remove_subtree(&dst_link, stats)?;
            } else {
                remove_entry(&dst_link)?;
                stats.files_deleted += 1;
            }
        }

        make_symlink(&dst_link, &point_to, &src_link).map_err(|err| {
            Error::copy(format!(
                "cannot create the symlink {}: {err}",
                dst_link.display()
            ))
        })?;
        stats.files_created += 1;
    }
    Ok(())
}

/// 创建符号链接（Unix）：`symlink(指向, 链接位置)`。
///
/// `source_link` 只被 Windows 版用于类型判定，Unix 的 `symlink(2)` 不需要它，
/// 因此参数加下划线前缀表示未使用。
#[cfg(unix)]
fn make_symlink(link: &Path, point_to: &Path, _source_link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(point_to, link)
}

/// 创建符号链接（Windows）：区分文件链接与目录链接。
///
/// 类型判定跟随源链接本身（`source_link`）：相对指向与 `..` 由操作系统按链接
/// 所在目录的真实语义解析。原实现对 `point_to`（链接里存的原始内容，通常是
/// 相对路径）直接 `fs::metadata`，会按进程当前工作目录解析——几乎总是错的位置，
/// 把目录链接误建成文件链接。悬空链接无法判定类型，缺省按文件链接处理。
#[cfg(windows)]
fn make_symlink(link: &Path, point_to: &Path, source_link: &Path) -> io::Result<()> {
    if fs::metadata(source_link)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        std::os::windows::fs::symlink_dir(link, point_to)
    } else {
        std::os::windows::fs::symlink_file(link, point_to)
    }
}

/// 其余平台没有符号链接实现，如实报错而不是静默跳过。
#[cfg(not(any(unix, windows)))]
fn make_symlink(_link: &Path, _point_to: &Path, _source_link: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "symlinks are not supported on this platform",
    ))
}

/// 删除扫描：遍历目标，清除期望集合之外的全部条目（镜像语义）。
///
/// 期望集合是清单里的目录、文件与符号链接；排除集合（不可读文件）的旧副本
/// 受保护不删。每个被删除的条目都计入统计——删除失败直接中止运行，不会把
/// 删不掉的文件计为已删除。
fn delete_extraneous(
    target: &Path,
    manifest: &Manifest,
    opts: &Options,
    stats: &mut CopyStats,
) -> Result<()> {
    // 期望集合按 `PathBuf` 形态保存：遍历目标时逐条目比较，避免重建 `RelPath`。
    let mut expected: HashSet<PathBuf> =
        HashSet::with_capacity(manifest.dirs.len() + manifest.files.len() + manifest.links.len());
    expected.extend(manifest.dirs.iter().map(|rel| rel.as_path().to_path_buf()));
    expected.extend(
        manifest
            .files
            .iter()
            .map(|entry| entry.rel.as_path().to_path_buf()),
    );
    expected.extend(manifest.links.iter().map(|rel| rel.as_path().to_path_buf()));
    // 保护集合：不可读文件在目标里的旧副本不随镜像删除。
    let protected: HashSet<PathBuf> = opts
        .excluded
        .iter()
        .map(|rel| rel.as_path().to_path_buf())
        .collect();

    // 显式栈遍历目标（与扫描阶段同一写法），不递归。栈项是（目录，相对前缀）：
    // 相对路径逐层拼出来，不必对每个条目做 `strip_prefix`。
    let mut pending = vec![(target.to_path_buf(), PathBuf::new())];
    while let Some((directory, prefix)) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|err| {
            Error::copy(format!(
                "cannot read the target directory {}: {err}",
                directory.display()
            ))
        })?;
        for item in entries {
            let entry = item.map_err(|err| {
                Error::copy(format!(
                    "cannot read a target entry under {}: {err}",
                    directory.display()
                ))
            })?;
            let path = entry.path();
            // 相对路径 = 父前缀 + 本段名字；根层的前缀是空路径。
            let rel = prefix.join(entry.file_name());
            let file_type = entry.file_type().map_err(|err| {
                Error::copy(format!("cannot read the type of {}: {err}", path.display()))
            })?;

            if expected.contains(&rel) {
                // 期望目录还要进去看：里面的子条目可能是多余项。
                if file_type.is_dir() {
                    pending.push((path, rel));
                }
                continue;
            }
            if protected.contains(&rel) {
                // 受保护的旧副本：整体保留（万一是目录，其下内容同样保留，
                // 与过滤规则保护 descendants 的语义一致）。
                continue;
            }

            // 多余条目：目录连同内容整体删除，文件与链接删除自身。
            if file_type.is_dir() {
                remove_subtree(&path, stats)?;
            } else {
                remove_entry(&path)?;
                stats.files_deleted += 1;
            }
        }
    }
    Ok(())
}

/// 递归删除一棵子树并逐项计数。
///
/// 栈项带一个"已清空"标记：目录第一次弹出时删除其下的文件并把子目录压栈，
/// 第二次弹出（标记为真）时内容已删完，删除目录本身。这样保证子目录先于
/// 父目录被删除，且每一项都计数。
///
/// 多余子树里不会有受保护条目（保护条目都在期望目录之下），因此整体删除是安全的。
/// 另一个调用方是符号链接的目录占位：源在该位置是链接，其下同样不可能有受保护条目。
fn remove_subtree(path: &Path, stats: &mut CopyStats) -> Result<()> {
    let mut pending = vec![(path.to_path_buf(), false)];
    while let Some((directory, emptied)) = pending.pop() {
        if emptied {
            // 内容已删完：删除目录本身。
            clear_readonly(&directory);
            fs::remove_dir(&directory).map_err(|err| {
                Error::copy(format!("cannot remove {}: {err}", directory.display()))
            })?;
            stats.files_deleted += 1;
            continue;
        }
        // 先压入自己的"删除标记"，再压入子条目：子树全部处理完才轮到自己。
        pending.push((directory.clone(), true));
        let entries = fs::read_dir(&directory)
            .map_err(|err| Error::copy(format!("cannot read {}: {err}", directory.display())))?;
        for item in entries {
            let entry = item.map_err(|err| {
                Error::copy(format!(
                    "cannot read an entry under {}: {err}",
                    directory.display()
                ))
            })?;
            let child = entry.path();
            let file_type = entry.file_type().map_err(|err| {
                Error::copy(format!(
                    "cannot read the type of {}: {err}",
                    child.display()
                ))
            })?;
            if file_type.is_dir() {
                pending.push((child, false));
            } else {
                remove_entry(&child)?;
                stats.files_deleted += 1;
            }
        }
    }
    Ok(())
}

/// 收尾元数据：给清单里的文件与目录设置源端的权限与时间戳。
///
/// 排除的文件不动（它们没有被复制）；符号链接没有可保留的元数据。
/// 目录放在最后：删除扫描可能改动目录内容，时间戳要在所有内容操作之后设置。
fn apply_metadata(source: &Path, target: &Path, manifest: &Manifest, opts: &Options) -> Result<()> {
    for entry in &manifest.files {
        if opts.excluded.contains(&entry.rel) {
            continue;
        }
        let src = source.join(entry.rel.as_path());
        let dst = target.join(entry.rel.as_path());
        apply_one_metadata(&src, &dst)?;
    }
    for rel in &manifest.dirs {
        let src = source.join(rel.as_path());
        let dst = target.join(rel.as_path());
        apply_one_metadata(&src, &dst)?;
    }
    Ok(())
}

/// 把 `src` 的权限与时间戳复制到 `dst`（文件与目录通用）。
///
/// 时间戳需要打开句柄：Unix 上只读打开即可（`futimens` 不要求写权限）；
/// Windows 的 `SetFileTime` 要求句柄带 `FILE_WRITE_ATTRIBUTES`，打开目录还
/// 需要 `FILE_FLAG_BACKUP_SEMANTICS`——与标准库路径版 `set_times` 同一组合。
/// 创建时间不保留，与 rsync 一致。
fn apply_one_metadata(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::metadata(src)
        .map_err(|err| Error::copy(format!("cannot read metadata for {}: {err}", src.display())))?;
    fs::set_permissions(dst, meta.permissions()).map_err(|err| {
        Error::copy(format!(
            "cannot set permissions on {}: {err}",
            dst.display()
        ))
    })?;

    // 时间戳能取到哪个就设哪个；一个都取不到时不必打开句柄。
    let mtime = meta.modified().ok();
    let atime = meta.accessed().ok();
    if mtime.is_none() && atime.is_none() {
        return Ok(());
    }
    // Windows：只带写属性权限打开，目录靠 `FILE_FLAG_BACKUP_SEMANTICS`。
    // 两个常量的值与标准库内部定义一致（256 与 0x0200_0000）。
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 256;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dst)
            .map_err(|err| Error::copy(format!("cannot open {}: {err}", dst.display())))?
    };
    // 其余平台：只读打开即可。
    #[cfg(not(windows))]
    let file = File::open(dst)
        .map_err(|err| Error::copy(format!("cannot open {}: {err}", dst.display())))?;
    let mut times = FileTimes::new();
    if let Some(atime) = atime {
        times = times.set_accessed(atime);
    }
    if let Some(mtime) = mtime {
        times = times.set_modified(mtime);
    }
    file.set_times(times)
        .map_err(|err| Error::copy(format!("cannot set timestamps on {}: {err}", dst.display())))?;
    Ok(())
}

/// 移除一个文件或符号链接条目（不跟随链接）。Windows 上先清只读位。
fn remove_entry(path: &Path) -> Result<()> {
    clear_readonly(path);
    fs::remove_file(path)
        .map_err(|err| Error::copy(format!("cannot remove {}: {err}", path.display())))
}

/// Windows 上只读文件无法直接删除或被改名覆盖，操作前先清除只读位。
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

// 测试模块只在 `cargo test` 时编译。
#[cfg(test)]
mod tests {
    use super::*;

    /// 建一个临时目录，`TempDir` 在离开作用域时会自动删除它（RAII）。
    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write_file(root: &Path, rel: &str, data: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    /// 扫描源目录生成清单：测试里拷贝模块的唯一输入。
    fn manifest_of(root: &Path) -> Manifest {
        crate::scan::scan(root, root).unwrap()
    }

    fn options() -> Options {
        Options {
            delete: true,
            excluded: HashSet::new(),
        }
    }

    #[test]
    fn mirrors_a_small_tree_and_deletes_extras() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "a/b/one.bin", b"1");
        write_file(src.path(), "top.txt", b"hello");
        fs::create_dir_all(src.path().join("empty")).unwrap();
        // 目标里的多余条目：一个文件、一棵子树。
        write_file(dst.path(), "stale.bin", b"old");
        write_file(dst.path(), "extra/nested/deep.bin", b"deep");

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        // 内容到位。
        assert_eq!(fs::read(dst.path().join("a/b/one.bin")).unwrap(), b"1");
        assert_eq!(fs::read(dst.path().join("top.txt")).unwrap(), b"hello");
        // 空目录也建出来了。
        assert!(dst.path().join("empty").is_dir());
        // 多余条目被清除：stale.bin + extra/ 里的两个文件与两个目录，共 4 项。
        assert!(!dst.path().join("stale.bin").exists());
        assert!(!dst.path().join("extra").exists());
        assert_eq!(stats.files_deleted, 4);
        // 新建计数：2 个文件 + 3 个目录（a、a/b、empty）。
        assert_eq!(stats.files_created, 5);
        assert_eq!(stats.bytes_transferred, 6);
        // 暂存目录不残留。
        assert!(!dst.path().join(STAGING_DIR).exists());
    }

    #[test]
    fn a_second_run_skips_unchanged_files() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "a.bin", b"payload");
        let manifest = manifest_of(src.path());

        let first = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();
        assert_eq!(first.files_created, 1);
        assert_eq!(first.files_skipped, 0);

        // 第二次运行：快检命中，不重传、不新建。
        let second = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();
        assert_eq!(second.files_created, 0);
        assert_eq!(second.files_updated, 0);
        assert_eq!(second.files_skipped, 1);
        assert_eq!(second.bytes_transferred, 0);
        assert_eq!(fs::read(dst.path().join("a.bin")).unwrap(), b"payload");
    }

    #[test]
    fn an_empty_source_deletes_everything() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(dst.path(), "stale.bin", b"old");
        fs::create_dir_all(dst.path().join("stale-dir")).unwrap();

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        assert!(!dst.path().join("stale.bin").exists());
        assert!(!dst.path().join("stale-dir").exists());
        assert_eq!(stats.files_deleted, 2);
        assert_eq!(stats.files_created, 0);
    }

    #[test]
    fn excluded_files_are_protected_from_deletion() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "ok.bin", b"good");
        // 源里的 `secret.bin` 不可读（模拟），目标里有一份旧副本。
        write_file(dst.path(), "secret.bin", b"old-copy");
        let secret = RelPath::new("secret.bin").unwrap();

        let mut manifest = manifest_of(src.path());
        // 与 preflight 的行为一致：不可读文件从清单移除，进入排除集合。
        manifest.files.retain(|entry| entry.rel != secret);
        let opts = Options {
            delete: true,
            excluded: HashSet::from([secret]),
        };

        run(src.path(), dst.path(), &manifest, &opts, &Observers::noop()).unwrap();

        assert!(dst.path().join("ok.bin").exists());
        assert_eq!(
            fs::read(dst.path().join("secret.bin")).unwrap(),
            b"old-copy",
            "the excluded file's old copy must survive the delete scan"
        );
    }

    #[test]
    fn a_symlinked_target_is_replaced_not_followed() {
        let src = tmpdir();
        let dst = tmpdir();
        let outside = tmpdir();
        write_file(src.path(), "f.bin", b"AAAAA");
        let victim = outside.path().join("victim.bin");
        fs::write(&victim, b"ORIGINAL").unwrap();
        let link = dst.path().join("f.bin");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let manifest = manifest_of(src.path());
        run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        assert!(
            !fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the final target entry must be the copied regular file"
        );
        assert_eq!(fs::read(&link).unwrap(), b"AAAAA");
        assert_eq!(
            fs::read(&victim).unwrap(),
            b"ORIGINAL",
            "the file behind the link must not be touched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_copied_as_links() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "real.bin", b"data");
        std::os::unix::fs::symlink("real.bin", src.path().join("link.bin")).unwrap();

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        let link = dst.path().join("link.bin");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlinks are copied as links"
        );
        assert_eq!(
            fs::read_link(&link).unwrap(),
            std::path::Path::new("real.bin")
        );
        // 链接计入新建，但传输字节只算常规文件。
        assert_eq!(stats.files_created, 2);
        assert_eq!(stats.bytes_transferred, 4);

        // 重复运行：指向相同的链接已存在，不重复计数。
        let again = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();
        assert_eq!(again.files_created, 0);
    }

    #[cfg(unix)]
    #[test]
    fn placeholder_removal_counts_as_deleted() {
        let src = tmpdir();
        let dst = tmpdir();
        // 源在这个位置是链接，目标却放了文件与目录占位：两种占位都要移除并计数。
        write_file(src.path(), "real.bin", b"data");
        std::os::unix::fs::symlink("real.bin", src.path().join("link.bin")).unwrap();
        write_file(dst.path(), "link.bin", b"placeholder");
        write_file(dst.path(), "dir-link/inner.bin", b"nested");

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        let link = dst.path().join("link.bin");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link replaces the file placeholder"
        );
        // 文件占位计 1 项；多余的 dir-link 子树（1 个文件 + 1 个目录）由删除扫描计 2 项。
        assert_eq!(stats.files_deleted, 3);
    }

    #[cfg(unix)]
    #[test]
    fn directory_placeholder_for_a_link_is_removed_and_counted() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "real.bin", b"data");
        std::os::unix::fs::symlink("real.bin", src.path().join("x")).unwrap();
        // 目标在这个位置放了一棵目录：源是链接，其下内容都是镜像外的多余项。
        write_file(dst.path(), "x/inner.bin", b"nested");

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        let x = dst.path().join("x");
        assert!(
            fs::symlink_metadata(&x).unwrap().file_type().is_symlink(),
            "the link replaces the directory placeholder"
        );
        // 目录占位的 1 个文件与目录本身，逐项计 2 项。
        assert_eq!(stats.files_deleted, 2);
    }

    #[test]
    fn directory_replaces_a_file_placeholder_and_counts_it() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "d/inner.bin", b"x");
        // 目标在目录位置放了一个文件：先移除占位再建目录，占位计入删除。
        write_file(dst.path(), "d", b"placeholder");

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        assert!(dst.path().join("d").is_dir());
        assert_eq!(fs::read(dst.path().join("d/inner.bin")).unwrap(), b"x");
        // 文件占位计 1 项删除；目录 d 与 inner.bin 计 2 项新建。
        assert_eq!(stats.files_deleted, 1);
        assert_eq!(stats.files_created, 2);
    }

    #[cfg(unix)]
    #[test]
    fn mtime_and_permissions_are_preserved() {
        use std::os::unix::fs::PermissionsExt;

        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "a.bin", b"payload");
        let stamp = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(src.path().join("a.bin"), stamp).unwrap();
        fs::set_permissions(src.path().join("a.bin"), fs::Permissions::from_mode(0o640)).unwrap();

        let manifest = manifest_of(src.path());
        run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        let copied = dst.path().join("a.bin");
        let meta = fs::metadata(&copied).unwrap();
        let mtime = filetime::FileTime::from_last_modification_time(&meta);
        assert_eq!(mtime.unix_seconds(), 1_700_000_000);
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn progress_reports_bytes_and_completed_files() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "a.bin", b"12345");

        let manifest = manifest_of(src.path());
        // 收集回调：(字节, 是否完成一个文件)。
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let observers = Observers {
            on_bytes: Box::new(move |bytes, done| sink.lock().unwrap().push((bytes, done))),
        };

        run(src.path(), dst.path(), &manifest, &options(), &observers).unwrap();

        let events = seen.lock().unwrap().clone();
        // 传输中的字节上报之和等于文件大小，且恰好有一个"完成"事件。
        let transferred: u64 = events
            .iter()
            .filter(|(_, done)| !done)
            .map(|(n, _)| n)
            .sum();
        assert_eq!(transferred, 5);
        assert_eq!(events.iter().filter(|(_, done)| *done).count(), 1);
    }

    #[test]
    fn a_directory_at_a_file_path_fails_the_run() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "a.bin", b"x");
        // 目标在同一相对路径上放一个目录：改名无法覆盖目录，运行必须如实失败。
        fs::create_dir_all(dst.path().join("a.bin")).unwrap();

        let manifest = manifest_of(src.path());
        let result = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        );
        assert!(
            result.is_err(),
            "a directory placeholder must fail the copy"
        );
    }

    #[test]
    fn empty_files_are_copied_and_counted() {
        let src = tmpdir();
        let dst = tmpdir();
        write_file(src.path(), "empty.bin", b"");

        let manifest = manifest_of(src.path());
        let stats = run(
            src.path(),
            dst.path(),
            &manifest,
            &options(),
            &Observers::noop(),
        )
        .unwrap();

        assert!(dst.path().join("empty.bin").is_file());
        assert_eq!(stats.files_created, 1);
        assert_eq!(stats.bytes_transferred, 0);
    }

    #[test]
    fn quick_check_ignores_mtime_when_unknown() {
        // mtime 未知的清单条目不跳过：宁可多传一次。
        let dst = tmpdir();
        write_file(dst.path(), "a.bin", b"data");
        let entry = Entry {
            rel: RelPath::new("a.bin").unwrap(),
            size: 4,
            mtime: None,
        };
        assert!(!quick_check_matches(
            dst.path().join("a.bin").as_path(),
            &entry
        ));
    }
}

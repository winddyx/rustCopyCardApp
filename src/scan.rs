//! 前置检查与复制后稳定性检查所用的目录遍历：生成清单、检查路径规则，
//! 并识别复制过程中被改动的源文件。

// 文件系统操作与错误类型；`io::Result` 会在签名里出现。
use std::fs;
use std::io;
// 路径相关的借用与拥有类型。
use std::path::Path;
// 时间类型用于记录并复核修改时间。
use std::time::{Duration, SystemTime};

// 复用 paths 模块的规则检查，避免同一套判断写两遍。
use crate::paths::{looks_like_tmp, path_problems, windows_name_problems, RelPath};

/// mtime 容差：exFAT 的时间戳精度是 10 ms，FAT 是 2 s，取 2 s 可以覆盖两者。
///
/// `Duration` 是标准库的时长类型，`const` 上下文中可以直接调用它的构造方法。
pub const MTIME_TOLERANCE: Duration = Duration::from_secs(2);

/// 清单里的一条记录：相对路径、大小和可选的修改时间。
///
/// `mtime` 用 `Option<SystemTime>`：某些文件系统或平台取不到修改时间，
/// 用 `None` 表示"未知"比用哨兵值（比如 0）更安全，后续比较也不至于误判。
#[derive(Clone, Debug)]
pub struct Entry {
    pub rel: RelPath,
    // `u64` 与 `Metadata::len()` 的返回类型一致，避免来回转换。
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

/// 源目录的完整清单。
///
/// `#[derive(Default)]` 自动生成"所有字段取默认值"的构造：`Vec` 是空向量，
/// `u64`/`usize` 是 0。因此 `Manifest::default()` 就等于一份空清单。
#[derive(Debug, Default)]
pub struct Manifest {
    // 所有普通文件的条目，最后会按相对路径排序。
    pub files: Vec<Entry>,
    // 全部目录的相对路径（含空目录）：拷贝模块按清单建立目录结构，根目录本身不在其中。
    pub dirs: Vec<RelPath>,
    // 全部符号链接的相对路径：拷贝模块原样重建它们，但 rcca 无法校验。
    pub links: Vec<RelPath>,
    // 文件大小之和，用于进度分母与剩余空间检查。
    pub total_bytes: u64,
    // 特殊文件数（管道、套接字、设备节点）：preflight 直接拒绝，这里只用于给出原因。
    pub skipped_special: usize,
    /// 第一个特殊文件的相对路径，供错误信息指路。
    pub first_special: Option<RelPath>,
    /// 遍历过程中读不到的目录或文件。
    pub errors: Vec<String>,
    /// 路径规则冲突：临时文件名撞车、路径过长、非法 Windows 文件名。
    pub conflicts: Vec<String>,
}

/// 复制完成后再核对源文件时可能发现的问题。
///
/// `Changed(String)` 携带原因，`Vanished` 不带：枚举变体可以各自带不同的载荷，
/// 这是枚举比"错误码加字符串"更好用的地方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceIssue {
    // 源文件在复制期间消失。
    Vanished,
    // 源文件内容或时间戳发生变化，圆括号里是原因描述。
    Changed(String),
}

// 问题类型的方法：只负责转成给人看的文本。
impl SourceIssue {
    /// 把问题转成给人看的一句话。返回 `String` 而不是 `&str`，
    /// 因为部分分支需要拼接原因，生命周期上没法借用。
    pub fn describe(&self) -> String {
        // `&self` 匹配时不必写 `&`：默认绑定模式会自动按引用匹配变体。
        match self {
            SourceIssue::Vanished => "source file disappeared".to_string(),
            // `d` 是 `&String`，可以直接用于格式化。
            SourceIssue::Changed(d) => {
                format!("source file changed during the copy ({d})")
            }
        }
    }
}

/// 遍历源目录树，生成清单并检查路径规则。
///
/// 这是个便捷包装：不需要进度回调时传一个空闭包 `&mut |_| {}`，
/// 从而让调用点只关心结果。空闭包的类型由参数位置推断出来。
pub fn scan(root: &Path, target_root: &Path) -> io::Result<Manifest> {
    // `&mut |_| {}` 现场构造一个忽略参数的闭包，`&mut` 把它当作可变引用的 trait 对象传入。
    scan_with_progress(root, target_root, &mut |_| {})
}

/// 与 `scan` 相同，用标准库递归遍历（不跟随符号链接），
/// 每扫描 256 个条目回调一次已收集的文件数。
pub fn scan_with_progress(
    // 源根目录，已规范化。
    root: &Path,
    // 目标根目录，只用于路径长度检查，因此不要求存在。
    target_root: &Path,
    // 进度回调：参数是"目前已收集的文件数"。
    progress: &mut dyn FnMut(usize),
) -> io::Result<Manifest> {
    let mut manifest = Manifest::default();
    let mut seen = 0usize;
    // 显式栈代替递归：目录很深时不会耗尽调用栈，也不依赖第三方遍历库。
    let mut pending = vec![root.to_path_buf()];

    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) => {
                manifest.errors.push(format!(
                    "cannot read directory {}: {err}",
                    directory.display()
                ));
                continue;
            }
        };
        for item in entries {
            let entry = match item {
                Ok(entry) => entry,
                Err(err) => {
                    manifest.errors.push(format!("{err}"));
                    continue;
                }
            };
            let path = entry.path();
            let child_rel = match path.strip_prefix(root) {
                Ok(rel) if !rel.as_os_str().is_empty() => rel.to_path_buf(),
                Ok(_) => continue,
                Err(err) => {
                    manifest.errors.push(format!(
                        "cannot compute relative path for {}: {err}",
                        path.display()
                    ));
                    continue;
                }
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) => {
                    manifest
                        .errors
                        .push(format!("cannot read the type of {}: {err}", path.display()));
                    continue;
                }
            };
            // 符号链接由拷贝模块原样重建，但 rcca 无法对它计算哈希：记入清单，
            // 由调用方计数并提示，而不是静默丢弃。
            if file_type.is_symlink() {
                let rel = match RelPath::new(child_rel) {
                    Ok(r) => r,
                    Err(err) => {
                        manifest.conflicts.push(err);
                        continue;
                    }
                };
                // 链接名同样要过路径规则：与临时文件规则撞车的名字会被下次
                // 运行开头的清理删掉再重建，Windows 非法名则在拷贝时失败，
                // 都在 preflight 一并挡住，与常规条目同一口径。
                if let Some(problem) = path_problems(rel.as_path(), target_root) {
                    manifest.conflicts.push(problem);
                }
                if let Some(problem) = windows_name_problems(rel.as_path()) {
                    manifest.conflicts.push(problem);
                }
                if looks_like_tmp(rel.file_name()) {
                    manifest.conflicts.push(format!(
                        "source symlink name collides with the reserved temp file pattern: {}",
                        rel.display()
                    ));
                }
                manifest.links.push(rel);
                continue;
            }
            let rel = match RelPath::new(child_rel) {
                Ok(r) => r,
                Err(err) => {
                    manifest.conflicts.push(err);
                    continue;
                }
            };
            if let Some(problem) = path_problems(rel.as_path(), target_root) {
                manifest.conflicts.push(problem);
            }
            if let Some(problem) = windows_name_problems(rel.as_path()) {
                manifest.conflicts.push(problem);
            }
            if looks_like_tmp(rel.file_name()) {
                manifest.conflicts.push(format!(
                    "source file name collides with the reserved temp file pattern: {}",
                    rel.display()
                ));
            }

            seen += 1;
            if seen.is_multiple_of(256) {
                progress(manifest.files.len());
            }
            if file_type.is_dir() {
                // 目录本身也是镜像的一部分：记入清单（含空目录），拷贝模块据此建立目录结构。
                manifest.dirs.push(rel);
                pending.push(path);
            } else if file_type.is_file() {
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(err) => {
                        manifest
                            .errors
                            .push(format!("cannot read metadata for {}: {err}", rel.display()));
                        continue;
                    }
                };
                manifest.total_bytes += meta.len();
                manifest.files.push(Entry {
                    rel,
                    size: meta.len(),
                    mtime: meta.modified().ok(),
                });
            } else {
                manifest.skipped_special += 1;
                if manifest.first_special.is_none() {
                    manifest.first_special = Some(rel);
                }
            }
        }
    }

    manifest.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    // 目录与链接同样排序：显式栈的遍历顺序不确定，排序保证多次运行的输出一致。
    manifest.dirs.sort();
    manifest.links.sort();
    progress(manifest.files.len());
    Ok(manifest)
}

/// 逐个打开源文件检查可读性，返回读不到的那些及其原因。
///
/// 只 `open` 不读取：权限不足、文件已删除等问题在这一步就会暴露，
/// 而不会等到复制中途才发现。
pub fn probe_readable(root: &Path, files: &[Entry]) -> Vec<(RelPath, String)> {
    // 结果向量：每项是"相对路径 + 错误原因"。
    let mut bad = Vec::new();
    for entry in files {
        // `File::open` 成功后句柄会立刻析构关闭；这里只需要知道能否打开。
        if let Err(err) = fs::File::open(root.join(entry.rel.as_path())) {
            // `entry.rel` 需要克隆：`bad` 要拥有自己的数据，借用的条目生命周期不够长。
            bad.push((entry.rel.clone(), err.to_string()));
        }
    }
    bad
}

/// 按复制前记录的清单重新核对每个源文件。
///
/// 返回值与 `files` 按下标一一对应：`None` 表示正常，`Some(issue)` 表示有问题。
/// 用"同长度的结果向量"而不是只返回出错项，调用方（verify.rs）才能按索引取用，
/// 且不必关心顺序。
pub fn check_stability(root: &Path, files: &[Entry]) -> Vec<Option<SourceIssue>> {
    files
        .iter()
        // `map` 加 `collect` 是 Rust 里最常见的"逐项转换再收成容器"组合：
        // 目标容器的类型由函数返回类型 `Vec<Option<SourceIssue>>` 推断。
        .map(|entry| {
            // 按相对路径还原绝对路径，与复制前记录的清单对比。
            let abs = root.join(entry.rel.as_path());
            let meta = match fs::symlink_metadata(&abs) {
                Ok(m) => m,
                Err(err) => {
                    // `ErrorKind::NotFound` 说明文件在复制期间消失，其余情况归为读取失败。
                    // 闭包里的 `return` 只从这个闭包返回，不会提前结束外层函数。
                    return if err.kind() == io::ErrorKind::NotFound {
                        Some(SourceIssue::Vanished)
                    } else {
                        Some(SourceIssue::Changed(format!("cannot read metadata: {err}")))
                    };
                }
            };
            // 大小变化说明内容已经不同，不必再读。
            if meta.len() != entry.size {
                return Some(SourceIssue::Changed(format!(
                    "size changed from {} to {}",
                    entry.size,
                    meta.len()
                )));
            }
            // 大小相同但修改时间变了，也可能内容已改，需要报告。
            let now_mtime = meta.modified().ok();
            if mtime_changed(entry.mtime, now_mtime) {
                return Some(SourceIssue::Changed(
                    "modification time changed".to_string(),
                ));
            }
            // 走到这里说明该文件与清单一致。
            None
        })
        .collect()
}

/// 判断修改时间的变化是否超出容差。
///
/// 两个 `Option<SystemTime>` 用元组匹配一次处理完三种组合，
/// 比嵌套 `if let` 更清楚。
fn mtime_changed(before: Option<SystemTime>, after: Option<SystemTime>) -> bool {
    // 匹配的是"两个 `Option` 组成的元组"，因此模式里也是元组。
    match (before, after) {
        (Some(a), Some(b)) => {
            // `duration_since` 在时间倒退时返回 `Err`，此时取 `err.duration()`
            // 得到的仍是差值的绝对值，因此两个方向都能比较。
            let delta = match b.duration_since(a) {
                Ok(d) => d,
                Err(err) => err.duration(),
            };
            // `>` 直接比较两个 `Duration`，正好是"超出容差"的含义。
            delta > MTIME_TOLERANCE
        }
        (None, None) => false,
        // 只有一侧已知时无从比较，不报变化，避免误报；`_` 覆盖剩下两种组合。
        _ => false,
    }
}

// 测试模块只在 `cargo test` 时编译。
#[cfg(test)]
mod tests {
    use super::*;
    // `Write` trait 必须在作用域内，`f.write_all(...)` 才能调用。
    use std::io::Write;
    // 测试断言按路径片段比较（Windows 上 `\` 与 `/` 因此等价），需要 `PathBuf`。
    use std::path::PathBuf;

    /// 建一个临时目录，`TempDir` 在离开作用域时会自动删除它（RAII）。
    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn scan_collects_files() {
        // 源与目标各用一个临时目录，二者平级，避免触发嵌套检查。
        let src = tmpdir();
        let dst = tmpdir();
        // 建两层目录并各放一个文件，另外建一个空目录验证它不计入文件数。
        fs::create_dir_all(src.path().join("a/b")).unwrap();
        fs::write(src.path().join("a/b/c.MOV"), b"hello").unwrap();
        fs::write(src.path().join("top.txt"), b"x").unwrap();
        fs::create_dir_all(src.path().join("empty")).unwrap();

        let manifest = scan(src.path(), dst.path()).unwrap();
        // 空目录不计入文件数，只统计普通文件。
        assert_eq!(manifest.files.len(), 2);
        // 5 + 1 = 6 字节。
        assert_eq!(manifest.total_bytes, 6);
        assert!(manifest.errors.is_empty());
        // 目录也进入清单：`a`、`a/b` 与 `empty` 共三个（源根目录本身不在其中）。
        let dirs: Vec<PathBuf> = manifest
            .dirs
            .iter()
            .map(|d| d.as_path().to_path_buf())
            .collect();
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("a"),
                PathBuf::from("a/b"),
                PathBuf::from("empty")
            ]
        );
        // 清单按路径排序，所以断言可以直接写出期望顺序。
        // 期望值用 `PathBuf` 而不是 `display()` 的字符串：`Path` 的比较按路径片段进行，
        // Windows 上的 `a\b\c.MOV` 与 `a/b/c.MOV` 因此相等，断言不必跟着平台换分隔符。
        let rels: Vec<PathBuf> = manifest
            .files
            .iter()
            .map(|f| f.rel.as_path().to_path_buf())
            .collect();
        assert_eq!(
            rels,
            vec![PathBuf::from("a/b/c.MOV"), PathBuf::from("top.txt")]
        );
    }

    #[test]
    fn scan_collects_symlinks_and_special() {
        let src = tmpdir();
        let dst = tmpdir();
        fs::write(src.path().join("real.txt"), b"data").unwrap();
        // 符号链接只在 Unix 上创建；`#[cfg(unix)]` 让测试在其他平台上依然能编译运行。
        // 第一个参数是链接内容（相对路径），第二个是链接自身的路径。
        #[cfg(unix)]
        std::os::unix::fs::symlink("real.txt", src.path().join("link.txt")).unwrap();
        let manifest = scan(src.path(), dst.path()).unwrap();
        // 只有真实文件进入文件清单。
        assert_eq!(manifest.files.len(), 1);
        // 链接进入清单而不是静默消失。
        #[cfg(unix)]
        {
            assert_eq!(manifest.links.len(), 1);
            assert_eq!(manifest.links[0].display(), "link.txt");
        }
    }

    #[cfg(unix)]
    #[test]
    fn scan_records_the_first_special_file() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let src = tmpdir();
        let dst = tmpdir();
        fs::write(src.path().join("real.txt"), b"x").unwrap();
        // 管道节点：`is_file()` 为假且不是链接，因此归入特殊文件。
        let fifo = src.path().join("pipe.fifo");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);

        let manifest = scan(src.path(), dst.path()).unwrap();
        assert_eq!(manifest.skipped_special, 1);
        // 记录第一个路径，preflight 才能指出该删哪个文件。
        assert_eq!(
            manifest.first_special.as_ref().map(|rel| rel.display()),
            Some("pipe.fifo".to_string())
        );
        // 常规文件照旧进入清单。
        assert_eq!(manifest.files.len(), 1);
    }

    #[test]
    fn scan_flags_tmp_name_conflict() {
        let src = tmpdir();
        let dst = tmpdir();
        // 故意造一个形如 sy 临时文件的源文件。
        let mut f = fs::File::create(src.path().join(".sy-0badc0de.tmp")).unwrap();
        // `write_all` 来自 `Write` trait，需要上面 `use std::io::Write;` 才能调用。
        f.write_all(b"x").unwrap();
        let manifest = scan(src.path(), dst.path()).unwrap();
        // 形如 sy 临时文件的源文件必须被报告为冲突。
        assert!(!manifest.conflicts.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_names_go_through_the_same_path_rules() {
        let src = tmpdir();
        let dst = tmpdir();
        fs::write(src.path().join("real.txt"), b"data").unwrap();
        // 与临时文件规则撞车的链接名：会被下次运行开头的清理删掉再重建，
        // 必须与常规文件同一口径挡住。
        std::os::unix::fs::symlink("real.txt", src.path().join(".sy-0badc0de.tmp")).unwrap();

        let manifest = scan(src.path(), dst.path()).unwrap();
        assert!(
            !manifest.conflicts.is_empty(),
            "a tmp-named symlink must be a conflict: {:?}",
            manifest.links
        );
    }

    #[test]
    fn mtime_change_is_detected() {
        let src = tmpdir();
        let dst = tmpdir();
        let path = src.path().join("f.bin");
        fs::write(&path, b"abc").unwrap();
        let manifest = scan(src.path(), dst.path()).unwrap();
        // 刚开始时源与清单一致。
        let issues = check_stability(src.path(), &manifest.files);
        assert!(issues[0].is_none());

        // 大小改变后应当被识别为"已变化"。
        // `matches!` 用模式判断变体，同时忽略内部的原因文本。
        fs::write(&path, b"abcdef").unwrap();
        let issues = check_stability(src.path(), &manifest.files);
        assert!(matches!(issues[0], Some(SourceIssue::Changed(_))));

        // 文件消失后应当被识别为 `Vanished`。
        // `SourceIssue` 派生了 `PartialEq`，因此可以直接比较相等。
        fs::remove_file(&path).unwrap();
        let issues = check_stability(src.path(), &manifest.files);
        assert_eq!(issues[0], Some(SourceIssue::Vanished));
    }
}

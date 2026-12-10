//! 复制阶段：用内置的 oc-rsync 本地拷贝模块把源目录镜像到目标目录。
//!
//! v5 起不再调用任何外部引擎进程：遍历、拷贝、校验全部在 rcca 进程内完成。
//! 拷贝本体复用 vendor 下 `oc-rsync`（GPL-3.0-or-later）的 `local_copy` 模块：
//! 单文件串行，源端顺序读、目标端顺序写，缓冲 I/O 由系统页缓存充当缓存层。
//! rcca 自己负责前置检查、目录清单、XXH64 校验、进度显示与结果汇总。

pub mod local;

use std::path::Path;

use crate::error::Result;

/// 传给拷贝引擎的选项。
#[derive(Debug, Clone)]
pub struct Options {
    /// 删除目标中源里已不存在的文件（镜像语义）。
    pub delete: bool,
    /// 需要排除的源相对路径（如 preflight 筛出的不可读文件，使用 `/` 分隔）。
    pub exclude: Vec<String>,
}

impl Options {
    /// 默认的镜像选项：开启删除语义。
    pub fn mirror() -> Self {
        Self {
            delete: true,
            exclude: Vec::new(),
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
    /// 目标里被删除的条目数。
    pub files_deleted: u64,
    /// 重新传输的常规文件的总字节数（按源文件长度计）。
    pub bytes_transferred: u64,
}

/// 复制进度回调：通知界面已经搬运的字节数与完成的常规文件数。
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

/// 把源目录单向镜像到目标目录（无进度回调）。
pub fn copy_tree(source: &Path, target: &Path, opts: &Options) -> Result<CopyStats> {
    local::run(source, target, opts, &Observers::noop())
}

/// 把源目录单向镜像到目标目录，并通过 `observers` 实时上报进度。
pub fn copy_tree_with_observers(
    source: &Path,
    target: &Path,
    opts: &Options,
    observers: &Observers,
) -> Result<CopyStats> {
    local::run(source, target, opts, observers)
}

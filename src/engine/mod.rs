//! 复制阶段：调用外部拷贝引擎完成目录镜像。
//!
//! 引擎按固定顺序选择：先找 `rcca` 可执行文件同目录下的 `oc-rsync`，找不到再在
//! `PATH` 里找系统 `rsync`。`rcca` 自己不再链接任何拷贝引擎，前置检查、目录清单、
//! XXH64 校验、进度显示与结果汇总仍由本 crate 负责。

pub mod external;
pub mod output;

use std::path::Path;

use crate::error::Result;
use crate::stats::Stats;

/// 传给外部拷贝引擎的选项。
#[derive(Debug, Clone)]
pub struct Options {
    /// 删除目标中源里已不存在的文件（镜像语义）。
    pub delete: bool,
    /// 需要排除的源相对路径（如 `--skip-unreadable` 筛出的不可读文件，使用 `/` 分隔）。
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
///
/// 没有外部信号来源，因此使用一份独立的统计：取消标志永远不会被置位。
pub fn copy_tree(source: &Path, target: &Path, opts: &Options) -> Result<CopyStats> {
    let stats = Stats::new();
    copy_tree_with_observers(source, target, opts, &Observers::noop(), &stats)
}

/// 把源目录单向镜像到目标目录，并通过 `observers` 实时上报进度。
///
/// `stats` 同时承载取消标志和引擎进程号：Ctrl-C 到来时，rcca 通过它把 SIGINT
/// 转发给引擎，并在引擎被回收后返回 `Error::Interrupted`（退出码 130）。
pub fn copy_tree_with_observers(
    source: &Path,
    target: &Path,
    opts: &Options,
    observers: &Observers,
    stats: &Stats,
) -> Result<CopyStats> {
    external::run(source, target, opts, observers, stats)
}

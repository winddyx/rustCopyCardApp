//! 内嵌 `oc-rsync`（vendor 的 `crates/engine`）本地拷贝后端。
//!
//! v5 起 rcca 不再启动任何外部引擎进程：直接调用 `LocalCopyPlan` 与
//! `LocalCopyOptions`，在 rcca 进程内执行确定性本地目录镜像。拷贝是单文件串行的：
//! 源端顺序读、目标端顺序写，缓冲 I/O 依赖系统页缓存，不对源或目标做随机访问。
//! 权限、时间戳与符号链接由引擎保留；`delay_updates` 把新文件先放进 `.~tmp~`
//! 暂存目录，传输完成后统一改名到位，最终文件名不会承载半截内容。

use std::ffi::OsString;
use std::path::Path;

use oc_rsync_engine::local_copy::{
    LocalCopyAction, LocalCopyExecution, LocalCopyFileKind, LocalCopyOptions, LocalCopyPlan,
    LocalCopyProgress, LocalCopyRecord, LocalCopyRecordHandler,
};
use oc_rsync_filters::{FilterRule, FilterSet};

use crate::error::{Error, Result};

use super::{CopyStats, Observers, Options};

/// 在路径末尾追加平台路径分隔符，使引擎按"目录内容"而非"目录本身"复制：
/// 目标收到的是源目录里的东西，而不是多出一层与源同名的目录。
fn append_trailing_sep(path: &Path) -> OsString {
    let mut os = path.as_os_str().to_os_string();
    let sep = std::path::MAIN_SEPARATOR_STR;
    if !os.to_string_lossy().ends_with(sep) {
        os.push(sep);
    }
    os
}

/// 转义 filter 规则中的 glob 元字符，确保按字面路径排除文件。
///
/// 传入路径须已将平台分隔符统一规范为 `/`（调用方 `main.rs` 已做）。
fn escape_filter_glob(rel: &str) -> String {
    let mut escaped = String::with_capacity(rel.len());
    for ch in rel.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// 把 `LocalCopyRecord` 与 `LocalCopyProgress` 翻译成 rcca 的进度回调。
///
/// 引擎在传输每个文件期间多次调用 `handle_progress`（累计字节），文件完成后
/// 调用一次 `handle`（最终记录）。`in_flight_bytes` 记录前者已上报的量，
/// `handle` 里只补差额，避免同一份字节被计数两次。
struct RecordBridge<'a> {
    observers: &'a Observers,
    /// 当前文件已通过 `handle_progress` 上报的累计字节数。
    in_flight_bytes: u64,
}

impl LocalCopyRecordHandler for RecordBridge<'_> {
    fn handle(&mut self, record: LocalCopyRecord) {
        match record.action() {
            LocalCopyAction::DataCopied | LocalCopyAction::ReferenceCopied => {
                // 内容真正移动（或经引用复制）的常规文件：补上进度未报的差额，
                // 第二个参数 `true` 表示"完成了一个文件"，进度行据此计数。
                let remaining = record
                    .bytes_transferred()
                    .saturating_sub(self.in_flight_bytes);
                (self.observers.on_bytes)(remaining, true);
            }
            LocalCopyAction::MetadataReused => {
                // 快检（大小 + 时间戳）判定两侧一致的常规文件：不重传，
                // 但字节计入前半程进度，让进度条走完；文件数不计数。
                let is_regular_file = !record.is_directory()
                    && record
                        .metadata()
                        .is_some_and(|m| m.kind() == LocalCopyFileKind::File);
                if is_regular_file {
                    let size = record
                        .total_bytes()
                        .or_else(|| record.metadata().map(|m| m.len()))
                        .unwrap_or(0);
                    (self.observers.on_bytes)(size, false);
                }
            }
            _ => {}
        }
        self.in_flight_bytes = 0;
    }

    fn handle_progress(&mut self, progress: LocalCopyProgress<'_>) {
        let delta = progress
            .bytes_transferred()
            .saturating_sub(self.in_flight_bytes);
        if delta > 0 {
            self.in_flight_bytes = progress.bytes_transferred();
            (self.observers.on_bytes)(delta, false);
        }
    }
}

/// 调用内嵌引擎执行目录镜像，实时驱动进度回调并返回统计信息。
pub fn run(
    source: &Path,
    target: &Path,
    opts: &Options,
    observers: &Observers,
) -> Result<CopyStats> {
    // 源带尾部分隔符：复制目录内容而不是目录本身。
    let operands = [
        append_trailing_sep(source),
        target.as_os_str().to_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands)
        .map_err(|err| Error::copy(format!("plan error: {err}")))?;

    // preflight 筛出的不可读文件以锚定的字面规则排除，引擎不会尝试读取它们。
    let filter_set = if opts.exclude.is_empty() {
        None
    } else {
        let rules = opts
            .exclude
            .iter()
            .map(|rel| FilterRule::exclude(format!("/{}", escape_filter_glob(rel))));
        Some(
            FilterSet::from_rules(rules)
                .map_err(|err| Error::copy(format!("filter error: {err}")))?,
        )
    };

    // 镜像语义固定：递归、保留链接/权限/时间戳、`delay_updates` 暂存、可选删除。
    let local_opts = LocalCopyOptions::builder()
        .recursive(true)
        .links(true)
        .permissions(true)
        .times(true)
        .delay_updates(true)
        .delete(opts.delete)
        .filters(filter_set)
        .build()
        .map_err(|err| Error::copy(format!("options error: {err}")))?;

    let mut handler = RecordBridge {
        observers,
        in_flight_bytes: 0,
    };
    let summary = plan
        .execute_with_options_and_handler(LocalCopyExecution::Apply, local_opts, Some(&mut handler))
        .map_err(|err| Error::copy(format!("engine error: {err}")))?;

    // 汇总口径：`created_regular_files` 是新建的常规文件，`files_copied` 是全部
    // 移动的常规文件（新建 + 更新），差值即被更新的旧文件数。
    let created_reg = summary.created_regular_files();
    let updated_reg = summary.files_copied().saturating_sub(created_reg);
    let created = created_reg + summary.directories_created() + summary.created_symlinks();

    Ok(CopyStats {
        files_created: created,
        files_updated: updated_reg,
        files_skipped: summary.regular_files_matched(),
        files_deleted: summary.items_deleted(),
        bytes_transferred: summary.bytes_copied(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_glob_metacharacters_in_exclude_paths() {
        assert_eq!(
            escape_filter_glob(r"100MEDIA/clip_[1]*?{a}\b.mp4"),
            r"100MEDIA/clip_\[1\]\*\?\{a\}\\b.mp4"
        );
    }

    #[test]
    fn trailing_separator_is_added_once() {
        // Unix 上分隔符是 `/`；Windows 上追加 `\` 也不会重复。
        let with = append_trailing_sep(Path::new("/card/DCIM"));
        let without = append_trailing_sep(Path::new("/card/DCIM/"));
        assert_eq!(with, without);
        assert!(with.to_string_lossy().ends_with(std::path::MAIN_SEPARATOR));
    }
}

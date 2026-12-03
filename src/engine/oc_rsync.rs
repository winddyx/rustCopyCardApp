//! 内嵌 `oferchen/rsync` (`oc-rsync` `crates/engine`) 本地拷贝后端。
//!
//! 直接通过 `LocalCopyPlan` 与 `LocalCopyOptions` 在进程内执行确定性本地目录镜像，
//! 保留权限、时间戳与符号链接，并通过 `LocalCopyRecordHandler` 实时上报进度。

use std::ffi::OsString;
use std::path::Path;

use oc_rsync_engine::local_copy::{
    LocalCopyAction, LocalCopyExecution, LocalCopyFileKind, LocalCopyOptions, LocalCopyPlan,
    LocalCopyProgress, LocalCopyRecord, LocalCopyRecordHandler,
};
use oc_rsync_filters::{FilterRule, FilterSet};

use crate::error::{Error, Result};

use super::{CopyStats, Observers, Options};

/// 在路径末尾追加平台路径分隔符，使 `oc-rsync` 按"目录内容"而非"目录本身"复制。
fn append_trailing_sep(path: &Path) -> OsString {
    let mut os = path.as_os_str().to_os_string();
    let sep = std::path::MAIN_SEPARATOR_STR;
    if !os.to_string_lossy().ends_with(sep) {
        os.push(sep);
    }
    os
}

/// 转义 rsync filter 规则中的 glob 元字符，确保按字面路径排除不可读文件。
///
/// 传入路径须已将平台分隔符统一规范为 `/`。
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

/// 将 `LocalCopyRecord` 与 `LocalCopyProgress` 转发给 `rcca` 的进度回调。
struct RecordBridge<'a> {
    observers: &'a Observers,
    /// 当前正在传输的文件已通过 `handle_progress` 上报的累计字节数，用于计算增量，避免重复计数。
    in_flight_bytes: u64,
    /// 标记是否已为当前正在传输的文件触发过 `on_file`。
    in_flight_notified: bool,
}

impl LocalCopyRecordHandler for RecordBridge<'_> {
    fn handle(&mut self, record: LocalCopyRecord) {
        match record.action() {
            LocalCopyAction::DataCopied | LocalCopyAction::ReferenceCopied => {
                if !self.in_flight_notified {
                    (self.observers.on_file)(record.relative_path());
                }
                let remaining = record
                    .bytes_transferred()
                    .saturating_sub(self.in_flight_bytes);
                (self.observers.on_bytes)(remaining, true);
            }
            LocalCopyAction::MetadataReused => {
                let is_regular_file = !record.is_directory()
                    && record
                        .metadata()
                        .is_none_or(|m| m.kind() == LocalCopyFileKind::File);
                if is_regular_file {
                    let size = record
                        .total_bytes()
                        .or_else(|| record.metadata().map(|m| m.len()))
                        .unwrap_or(0);
                    if size > 0 {
                        (self.observers.on_bytes)(size, false);
                    }
                }
            }
            _ => {}
        }
        self.in_flight_bytes = 0;
        self.in_flight_notified = false;
    }

    fn handle_progress(&mut self, progress: LocalCopyProgress<'_>) {
        if !self.in_flight_notified {
            (self.observers.on_file)(progress.relative_path());
            self.in_flight_notified = true;
        }
        let delta = progress
            .bytes_transferred()
            .saturating_sub(self.in_flight_bytes);
        if delta > 0 {
            self.in_flight_bytes = progress.bytes_transferred();
            (self.observers.on_bytes)(delta, false);
        }
    }
}

/// 调用内嵌 `oc-rsync` 引擎执行目录镜像，实时驱动进度回调并返回统计信息。
pub fn run(
    source: &Path,
    target: &Path,
    opts: &Options,
    observers: &Observers,
) -> Result<CopyStats> {
    let operands = [
        append_trailing_sep(source),
        target.as_os_str().to_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands)
        .map_err(|err| Error::copy(format!("oc-rsync plan error: {err}")))?;

    let filter_set = if opts.exclude.is_empty() {
        None
    } else {
        let rules = opts
            .exclude
            .iter()
            .map(|rel| FilterRule::exclude(format!("/{}", escape_filter_glob(rel))));
        Some(
            FilterSet::from_rules(rules)
                .map_err(|err| Error::copy(format!("oc-rsync filter error: {err}")))?,
        )
    };

    let local_opts = LocalCopyOptions::builder()
        .recursive(true)
        .links(true)
        .permissions(true)
        .times(true)
        .delay_updates(true)
        .delete(opts.delete)
        .filters(filter_set)
        .build()
        .map_err(|err| Error::copy(format!("oc-rsync options error: {err}")))?;

    let mut handler = RecordBridge {
        observers,
        in_flight_bytes: 0,
        in_flight_notified: false,
    };
    let summary = plan
        .execute_with_options_and_handler(LocalCopyExecution::Apply, local_opts, Some(&mut handler))
        .map_err(|err| Error::copy(format!("oc-rsync: {err}")))?;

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
}

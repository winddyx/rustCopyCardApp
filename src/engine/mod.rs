//! 复制阶段：驱动内嵌的 `oc-rsync`（`oferchen/rsync` `v0.6.4`）本地拷贝引擎。
//!
//! rcca 自身聚焦于前置检查、目录清单、XXH64 校验、进度显示与结果汇总。

pub mod oc_rsync;

use std::path::Path;

use crate::error::Result;

/// 传给内嵌拷贝引擎的选项。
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
#[derive(Debug, Clone, Default)]
pub struct CopyStats {
    pub files_created: u64,
    pub files_updated: u64,
    pub files_skipped: u64,
    pub files_deleted: u64,
    pub bytes_transferred: u64,
}

/// 复制进度回调：用于通知界面当前正在处理的文件名以及已完成字节数。
pub struct Observers {
    pub on_file: Box<dyn Fn(&Path) + Send + Sync>,
    pub on_bytes: Box<dyn Fn(u64, bool) + Send + Sync>,
}

impl Observers {
    /// 空回调，不进行任何通知（适用于不需要实时进度的测试或静默调用）。
    pub fn noop() -> Self {
        Self {
            on_file: Box::new(|_| {}),
            on_bytes: Box::new(|_, _| {}),
        }
    }
}

/// 把源目录单向镜像到目标目录（无进度回调）。
pub fn copy_tree(source: &Path, target: &Path, opts: &Options) -> Result<CopyStats> {
    copy_tree_with_observers(source, target, opts, &Observers::noop())
}

/// 把源目录单向镜像到目标目录，并通过 `observers` 实时上报进度。
pub fn copy_tree_with_observers(
    source: &Path,
    target: &Path,
    opts: &Options,
    observers: &Observers,
) -> Result<CopyStats> {
    oc_rsync::run(source, target, opts, observers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn mirror_options_enable_delete() {
        let opts = Options::mirror();
        assert!(opts.delete);
        assert!(opts.exclude.is_empty());
    }

    #[test]
    fn observers_track_multichunk_progress_and_metadata_reused() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::sync::Arc;

        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("sub")).unwrap();
        let payload = vec![0x5Au8; 512 * 1024];
        std::fs::write(src.path().join("sub/big.bin"), &payload).unwrap();

        let file_events = Arc::new(AtomicUsize::new(0));
        let transferred_events = Arc::new(AtomicUsize::new(0));
        let total_bytes = Arc::new(AtomicU64::new(0));
        let observers = Observers {
            on_file: {
                let c = Arc::clone(&file_events);
                Box::new(move |_| {
                    c.fetch_add(1, Ordering::Relaxed);
                })
            },
            on_bytes: {
                let b = Arc::clone(&total_bytes);
                let t = Arc::clone(&transferred_events);
                Box::new(move |n, transferred| {
                    b.fetch_add(n, Ordering::Relaxed);
                    if transferred {
                        t.fetch_add(1, Ordering::Relaxed);
                    }
                })
            },
        };

        copy_tree_with_observers(src.path(), dst.path(), &Options::mirror(), &observers).unwrap();
        assert_eq!(file_events.load(Ordering::Relaxed), 1);
        assert_eq!(transferred_events.load(Ordering::Relaxed), 1);
        assert_eq!(total_bytes.load(Ordering::Relaxed), payload.len() as u64);

        // Rerun on unchanged tree: MetadataReused should report file bytes (not dir size)
        // with transferred_file = false.
        file_events.store(0, Ordering::Relaxed);
        transferred_events.store(0, Ordering::Relaxed);
        total_bytes.store(0, Ordering::Relaxed);
        copy_tree_with_observers(src.path(), dst.path(), &Options::mirror(), &observers).unwrap();
        assert_eq!(transferred_events.load(Ordering::Relaxed), 0);
        assert_eq!(total_bytes.load(Ordering::Relaxed), payload.len() as u64);
    }

    #[test]
    fn exclude_with_glob_metacharacters_matches_literally() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("sub/clip_[1].bin"), b"excluded").unwrap();
        std::fs::write(src.path().join("sub/clip_1.bin"), b"copied").unwrap();
        std::fs::write(src.path().join("sub/clip_{1.bin"), b"excluded-brace").unwrap();

        let opts = Options {
            delete: true,
            exclude: vec![
                "sub/clip_[1].bin".to_string(),
                "sub/clip_{1.bin".to_string(),
            ],
        };
        copy_tree(src.path(), dst.path(), &opts).unwrap();
        assert!(!dst.path().join("sub/clip_[1].bin").exists());
        assert!(!dst.path().join("sub/clip_{1.bin").exists());
        assert_eq!(
            std::fs::read(dst.path().join("sub/clip_1.bin")).unwrap(),
            b"copied"
        );
    }

    #[test]
    fn mirror_deletes_majority_or_all_extra_target_files() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("keep.txt"), b"1").unwrap();
        std::fs::write(dst.path().join("keep.txt"), b"1").unwrap();
        std::fs::write(dst.path().join("extra1.txt"), b"2").unwrap();
        std::fs::write(dst.path().join("extra2.txt"), b"3").unwrap();

        let stats = copy_tree(src.path(), dst.path(), &Options::mirror()).unwrap();
        assert!(!dst.path().join("extra1.txt").exists());
        assert!(!dst.path().join("extra2.txt").exists());
        assert_eq!(stats.files_deleted, 2);
    }

    #[test]
    fn observers_see_copied_files() {
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        let observers = Observers {
            on_file: Box::new(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
            }),
            on_bytes: Box::new(|_, _| {}),
        };

        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), b"a").unwrap();
        std::fs::write(src.path().join("b.txt"), b"b").unwrap();

        copy_tree_with_observers(src.path(), dst.path(), &Options::mirror(), &observers).unwrap();
        assert!(
            seen.load(Ordering::Relaxed) >= 2,
            "every file should be reported: {}",
            seen.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn copies_directory_contents() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();

        std::fs::create_dir_all(src.path().join("a/b")).unwrap();
        std::fs::write(src.path().join("a/b/clip.MP4"), b"payload").unwrap();
        std::fs::write(src.path().join("root.txt"), b"root").unwrap();

        let stats = copy_tree(src.path(), dst.path(), &Options::mirror()).unwrap();

        assert_eq!(
            std::fs::read(dst.path().join("a/b/clip.MP4")).unwrap(),
            b"payload"
        );
        assert_eq!(std::fs::read(dst.path().join("root.txt")).unwrap(), b"root");
        assert!(stats.files_created + stats.files_updated >= 2);
    }

    #[test]
    fn mirror_deletes_files_missing_in_source() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();

        std::fs::write(src.path().join("keep1.txt"), b"1").unwrap();
        std::fs::write(src.path().join("keep2.txt"), b"2").unwrap();
        std::fs::write(dst.path().join("keep1.txt"), b"1").unwrap();
        std::fs::write(dst.path().join("keep2.txt"), b"2").unwrap();
        std::fs::write(dst.path().join("stale.txt"), b"old").unwrap();

        let stats = copy_tree(src.path(), dst.path(), &Options::mirror()).unwrap();

        assert!(
            !dst.path().join("stale.txt").exists(),
            "extra files must be deleted"
        );
        assert_eq!(stats.files_deleted, 1);
    }

    #[test]
    fn empty_source_deletes_all_target_files() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::write(dst.path().join("stale.txt"), b"old").unwrap();

        let stats = copy_tree(src.path(), dst.path(), &Options::mirror()).unwrap();
        assert!(!dst.path().join("stale.txt").exists());
        assert_eq!(stats.files_deleted, 1);
    }

    #[test]
    fn leftover_partial_temp_files_do_not_trigger_delete_guard() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("clip.mp4"), b"complete").unwrap();
        std::fs::write(dst.path().join(".rsync-partial-clip.mp4"), b"part").unwrap();

        let stats = copy_tree(src.path(), dst.path(), &Options::mirror()).unwrap();
        assert_eq!(
            std::fs::read(dst.path().join("clip.mp4")).unwrap(),
            b"complete"
        );
        assert!(stats.files_created >= 1);
    }

    #[test]
    fn mirror_deletes_extra_subdirectory_under_threshold() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();

        std::fs::write(src.path().join("keep1.txt"), b"1").unwrap();
        std::fs::write(src.path().join("keep2.txt"), b"2").unwrap();
        std::fs::write(dst.path().join("keep1.txt"), b"1").unwrap();
        std::fs::write(dst.path().join("keep2.txt"), b"2").unwrap();
        std::fs::create_dir_all(dst.path().join("old_dir")).unwrap();
        std::fs::write(dst.path().join("old_dir/extra.txt"), b"old").unwrap();

        copy_tree(src.path(), dst.path(), &Options::mirror()).unwrap();
        assert!(!dst.path().join("old_dir").exists());
    }
}

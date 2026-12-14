//! rcca 的入口：前置检查与遍历，用清单驱动的拷贝模块镜像目录，
//! 再做 rcca 核心的双向 XXH64 校验，
//! 最后把结果映射成退出码。

// 标准库：集合、文件操作、路径借用与拥有、原子内存序、共享所有权、计时器。
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

// clap 的 `Parser` trait 提供 `Cli::parse()`。
use clap::Parser;

// 库 crate（`lib.rs` 声明的 `rcca`）里的各模块。二进制把它当外部依赖引用，
// 因此路径前缀是 `rcca::` 而不是 `crate::`。
use rcca::cli::Cli;
// 控制台准备：Windows 上的 UTF-8 代码页切换与恢复。
use rcca::console;
// `Options as CopyOptions` 起了别名：本文件后面还有一个 `verify::Options`，
// 重名时用别名能避免写全路径。
use rcca::copy::{self, Observers, Options as CopyOptions};
use rcca::error::{Error, Result};
use rcca::paths;
use rcca::report::{self, Summary};
use rcca::scan;
use rcca::stats::{human_bytes, Stats};
use rcca::ui::{self, Live, Phase};
use rcca::verify;

/// 计算哈希时使用的分块大小。
///
/// `1024 * 1024` 在编译期就求得结果，不会产生运行时代价。
const VERIFY_CHUNK: usize = 1024 * 1024;

fn main() {
    // `parse()` 在参数非法时会打印帮助并直接结束进程，因此返回类型是 `Cli` 而不是 `Result`。
    // 它排在最前面：用法错误不该留下任何副作用，包括下面要改的控制台代码页。
    let cli = Cli::parse();
    // 之后打印的都是 UTF-8 字节：中文目录名、`·` 与 `✓` 都依赖控制台按 UTF-8 解码。
    console::use_utf8();
    // 失败统一在这里打印并转成退出码，`run` 内部因此只负责返回错误。
    let code = match run(cli) {
        // 成功时 `run` 直接给出退出码（0 或 130 等）。
        Ok(code) => code,
        Err(err) => {
            // 错误信息统一带 `rcca:` 前缀，便于在日志里和其他行区分。
            eprintln!("rcca: {err}");
            // `err` 在上一行被借用打印后，仍然可以在下一行按引用调用方法。
            err.exit_code()
        }
    };
    // 控制台代码页是全局状态，退出前恢复成原来的值，别影响同一窗口里之后的程序。
    console::restore();
    // 用 `std::process::exit` 而不是从 `main` 返回：它会立刻结束进程，不执行析构函数。
    // 因此所有需要收尾的资源（比如进度行）都必须在 `run` 里显式结束。
    std::process::exit(code);
}

fn run(cli: Cli) -> Result<i32> {
    // 计时从函数入口开始，覆盖扫描、复制、校验三个阶段。
    let started = Instant::now();
    // `Arc<Stats>` 让主流程、进度线程、复制回调共用同一份统计。
    // `Arc` 是原子引用计数，可以被多个线程同时持有（`Rc` 不能跨线程）。
    let stats = Arc::new(Stats::new());
    // 颜色按环境决定：NO_COLOR、TERM=dumb 或 stderr 非终端时不着色。
    let style = ui::Style {
        color: ui::color_enabled(),
    };

    // ---------- 阶段 1：参数与卷的前置检查 ----------
    let (source, target_root) = prepare_paths(&cli)?;
    // 真正写一个探测文件来确认可写，而不是只看权限位。
    check_writable(&target_root)?;
    // 每次运行都清理上次中断留下的临时文件（替代旧版的 `--clean-stale`）：
    // `.~tmp~` 暂存目录与半截的临时文件如果不先清掉，可能混进镜像结果。
    let removed = clean_stale(&target_root);
    if removed > 0 {
        eprintln!(
            "rcca: removed {removed} leftover temp file{}",
            plural(removed)
        );
    }
    // 目标卷的文件系统类型与可用空间快照；拿不到时 `probe_volume` 已打印警告。
    let (fs_type, free) = probe_volume(&target_root);

    // ---------- 阶段 2：遍历源目录，检查目标 ----------
    // 在 preflight 警告打印完毕后再启动单行进度线程，避免 stderr 上的提示文本与进度行交错。
    let (mut live, view) = Live::start(Arc::clone(&stats), ui::interactive(), style);
    // 扫描、清单检查与可读性探测都在 `scan_and_filter` 里；返回过滤后的清单
    // 与不可读文件的排除集合。
    let (manifest, excluded) = scan_and_filter(&source, &target_root, &stats, &live, &view)?;
    check_space_and_fat(&manifest, free, fs_type.as_deref())?;

    // 这里刻意没有"清单为空就早退"的分支：清单为空也照常跑一遍拷贝模块，因为它还要建立空目录、
    // 复制符号链接、按镜像语义删除目标里多出来的文件。

    // ---------- 阶段 3：用内置拷贝模块镜像 ----------
    // 总数拿到后才能计算百分比，因此在这一步才告诉进度行。
    view.set_total(manifest.total_bytes);
    view.set_files(manifest.files.len());
    view.set_phase(Phase::Copy);

    // 不可读文件以相对路径集合传入：拷贝模块不读取它们，删除扫描也保护它们在
    // 目标里的旧副本。集合查找代替 glob 规则，文件名里的任何字符都按字面处理。
    // 这里克隆一份：`excluded` 本身还要留给校验阶段，隔离改名不能覆盖这些旧副本。
    let copy_opts = CopyOptions {
        // 镜像语义固定开启，命令行不提供关闭的开关。
        delete: true,
        excluded: excluded.clone(),
    };
    // 复制阶段之前就安装信号处理。v6 的拷贝在进程内执行且无法中途安全暂停
    // （读写循环不能被打断后继续），因此复制期间的任何信号都直接退出（130）；
    // `.~tmp~` 暂存与下次运行开头的清理是安全网。
    let copying = Arc::new(AtomicBool::new(true));
    install_signal_handler(&stats, &copying);

    // 复制失败会作为 `Err` 直接返回（退出码 1）；中断则返回 130 并跳过汇总。
    let copy = copy::run(
        &source,
        &target_root,
        &manifest,
        &copy_opts,
        &progress_observer(&stats),
    )?;
    // 复制结束，信号处理从此进入"校验阶段"语义：第一次信号优雅停止。
    copying.store(false, Ordering::SeqCst);
    // 复制完成后对齐进度条的前半程字节数，使校验阶段从 50% 起步。
    stats
        .copied_bytes
        .store(manifest.total_bytes, Ordering::Relaxed);

    // 进度进入后半程（校验占另外一半）。
    view.set_phase(Phase::Verify);
    // 校验、停进度行、组装汇总与退出码映射都在 `verify_and_report` 里。
    Ok(verify_and_report(
        &manifest,
        &excluded,
        &source,
        &target_root,
        &copy,
        &stats,
        &mut live,
        started,
    ))
}

/// 阶段 1 的路径准备：规范化源与目标、做嵌套检查、创建目标目录。
///
/// 返回（源根目录，目标根目录），两者都已规范化。目标在嵌套检查通过之后
/// 才创建，被拒绝的命令因此不会在源介质上留下空目录。
fn prepare_paths(cli: &Cli) -> Result<(PathBuf, PathBuf)> {
    // `canonicalize` 把路径转成绝对路径并解析符号链接与 `.`/`..`，
    // 这样后续的嵌套判断和哈希都基于同一份真实路径。
    // `map_err` 把 `io::Error` 换成带上下文的 `Error::Preflight`，再用 `?` 提前返回。
    let source = fs::canonicalize(&cli.source).map_err(|err| {
        Error::preflight_io(format!("source unavailable: {}", cli.source.display()), err)
    })?;
    // Windows 上 canonicalize 的结果带 `\\?\` 前缀；去掉它，后续的显示与提示才和用户
    // 给的路径一致（长度上限已由清单检查保证，去掉前缀不会引入超长路径）。
    let source = paths::strip_verbatim(&source);
    // 源必须是目录：文件、设备节点等都不能作为复制来源。
    if !source.is_dir() {
        return Err(Error::preflight(format!(
            "source is not a directory: {}",
            source.display()
        )));
    }
    // v5 按内容复制：目标根就是用户给的目标目录，不再多套一层源目录名。
    let requested_target = cli.target.clone();
    // 先把目标解析成规范绝对路径（不创建任何东西），再做嵌套判断：
    // 被拒绝的命令因此不会在源介质上留下空目录。
    let resolved_target = resolve_target(&requested_target).map_err(|err| {
        Error::preflight_io(
            format!("cannot resolve the target: {}", requested_target.display()),
            err,
        )
    })?;
    // 源与目标不能相同、不能互相嵌套，否则复制会递归或互相污染。
    if let Some(problem) = paths::nesting_problem(&source, &resolved_target) {
        // 布局错误属于参数问题（退出码 2），不是运行期的前置检查失败。
        return Err(Error::usage(problem));
    }
    // 通过检查后才建目录，让用户不必事先建好。
    fs::create_dir_all(&resolved_target).map_err(|err| {
        Error::preflight_io(
            format!(
                "cannot create the target directory: {}",
                resolved_target.display()
            ),
            err,
        )
    })?;
    // 目标也规范一次，否则同一个目录的两种写法会让后续判断失效。
    let target_root = fs::canonicalize(&resolved_target)
        .map_err(|err| Error::preflight_io("cannot resolve the target root", err))?;
    // 与源同样的处理：去掉 Windows 的 `\\?\` 前缀，汇总与错误提示因此只显示普通路径。
    let target_root = paths::strip_verbatim(&target_root);
    // 规范化之后再做一次同样的判断：符号链接可能让两次结果不同。
    if let Some(problem) = paths::nesting_problem(&source, &target_root) {
        return Err(Error::usage(problem));
    }
    Ok((source, target_root))
}

/// 取目标卷的文件系统类型与可用空间快照；拿不到时打印警告。
///
/// 这两项检查依赖平台能力：拿不到类型或容量时必须明说，不能让用户以为
/// 已经检查过。Windows 上两者都返回 `None`，因此那里每次运行都会看到
/// 这两行提示。
fn probe_volume(target_root: &Path) -> (Option<String>, Option<u64>) {
    // 取目标卷的文件系统类型：FAT 系列有 4 GiB 单文件上限，需要提前拦截。
    let fs_type = fs_type_name(target_root);
    // 目标卷的可用空间在扫描结束后才能算需求，这里先取一次快照。
    let free = free_space(target_root);
    if fs_type.is_none() {
        eprintln!(
            "rcca: warning: the target filesystem type is unknown on this platform, \
             the 4 GiB FAT check is skipped"
        );
    }
    if free.is_none() {
        eprintln!(
            "rcca: warning: free space on the target is unknown on this platform, \
             the space check is skipped"
        );
    }
    (fs_type, free)
}

/// 阶段 2：扫描源目录、挡住清单问题、探测可读性。
///
/// 返回过滤后的清单与不可读文件的排除集合。排除集合交给拷贝模块：那些文件
/// 不被读取，删除扫描也保护它们在目标里的旧副本。
fn scan_and_filter(
    source: &Path,
    target_root: &Path,
    stats: &Arc<Stats>,
    live: &Live,
    view: &ui::LiveHandle,
) -> Result<(scan::Manifest, HashSet<paths::RelPath>)> {
    // 传入闭包把扫描进度接到进度行上；`|files|` 借用外层的 `view`。
    // `&mut` 是因为回调参数的类型是 `&mut dyn FnMut(usize)`，闭包要能被反复调用。
    let mut manifest =
        scan::scan_with_progress(source, target_root, &mut |files| view.set_scanned(files))
            .map_err(|err| Error::preflight_io("traversing the source failed", err))?;

    // 遍历本身出错（目录读不到等）：报出总数与第一条原因。
    if !manifest.errors.is_empty() {
        return Err(Error::preflight(format!(
            "{} errors while traversing the source, first: {}",
            manifest.errors.len(),
            // 索引取第一个元素；前面的 `is_empty` 判断保证不会越界。
            manifest.errors[0]
        )));
    }
    // 路径规则冲突（过长、非法名、与临时文件规则撞车）同样挡住。
    if !manifest.conflicts.is_empty() {
        return Err(Error::preflight(format!(
            "{} path rule conflicts, first: {}",
            manifest.conflicts.len(),
            manifest.conflicts[0]
        )));
    }

    // 拷贝会复制符号链接但 rcca 无法对其计算哈希，因此要明确提示，不能从计数里悄悄消失。
    let symlink_count = manifest.links.len();
    if symlink_count > 0 {
        let (noun, verb) = if symlink_count == 1 {
            ("symlink is", "was")
        } else {
            ("symlinks are", "were")
        };
        live.println(&format!(
            "rcca: {} {noun} copied but not verified ({verb} not checked)",
            symlink_count
        ));
    }
    // 特殊文件（管道、套接字、设备节点）不能进镜像：前置检查直接拒绝，并指出第一个条目的位置。
    if manifest.skipped_special > 0 {
        let first = manifest
            .first_special
            .as_ref()
            .map(|rel| rel.display())
            .unwrap_or_else(|| "<unknown>".to_string());
        return Err(Error::preflight(format!(
            "{} special file{} (fifo, socket, device) cannot be copied, remove {} from the source",
            manifest.skipped_special,
            plural(manifest.skipped_special),
            first
        )));
    }

    // 逐个打开源文件确认可读；结果只包含失败项，因此列表为空即全部可读。
    // v5 起不可读文件一律跳过：计数并记入失败列表，运行结束时退出码为 1，
    // 其余文件照常镜像与校验，不因个别坏文件让整次运行前功尽弃。
    let unreadable = scan::probe_readable(source, &manifest.files);
    if !unreadable.is_empty() {
        let bad: HashSet<&paths::RelPath> = unreadable.iter().map(|(rel, _)| rel).collect();
        manifest.files.retain(|entry| !bad.contains(&entry.rel));
        manifest.total_bytes = manifest.files.iter().map(|e| e.size).sum();
        for (rel, err) in &unreadable {
            stats.files_skipped.fetch_add(1, Ordering::Relaxed);
            stats.note_failure(format!("skipping unreadable file {}: {err}", rel.display()));
        }
        live.println(&format!(
            "rcca: skipped {} unreadable file{}",
            unreadable.len(),
            plural(unreadable.len())
        ));
    }

    // 集合查找代替 glob 规则，文件名里的任何字符都按字面处理。
    let excluded: HashSet<paths::RelPath> = unreadable.iter().map(|(rel, _)| rel.clone()).collect();
    Ok((manifest, excluded))
}

/// 剩余空间与 FAT 上限检查：扫描结束、清单总量确定后才能算需求。
fn check_space_and_fat(
    manifest: &scan::Manifest,
    free: Option<u64>,
    fs_type: Option<&str>,
) -> Result<()> {
    // 剩余空间检查：`saturating_mul` 在上溢时停在最大值，不会 panic。
    if let Some(free) = free {
        // 需要 102%（给临时文件和原地替换留余量）再加 64 MiB 余量。
        let needed = manifest.total_bytes.saturating_mul(102) / 100 + 64 * 1024 * 1024;
        if free < needed {
            return Err(Error::preflight(format!(
                "not enough space on the target: {} available, {} needed",
                human_bytes(free),
                human_bytes(needed)
            )));
        }
    }

    // FAT 系列文件系统单文件上限 4 GiB，超过就提前拒绝，避免复制到一半失败。
    if is_fat_family(fs_type) {
        // `4 * 1024 * 1024 * 1024 - 1`：4 GiB 减一字节，是能写入的最大值。
        const FAT32_MAX: u64 = 4 * 1024 * 1024 * 1024 - 1;
        // `find` 找到第一个超限文件就停，返回 `Option`。
        if let Some(big) = manifest.files.iter().find(|e| e.size > FAT32_MAX) {
            return Err(Error::preflight(format!(
                "the target volume is FAT, which caps files at 4 GiB, but the manifest holds {} ({})",
                human_bytes(big.size),
                big.rel.display()
            )));
        }
    }
    Ok(())
}

/// 进度回调：把拷贝模块的字节与文件完成事件接到统计上。
///
/// 快检命中只计字节、不计文件数；常规文件完成时才递增文件计数。
fn progress_observer(stats: &Arc<Stats>) -> Observers {
    let stats_for_bytes = Arc::clone(stats);
    Observers {
        on_bytes: Box::new(move |bytes, transferred_file| {
            stats_for_bytes
                .copied_bytes
                .fetch_add(bytes, Ordering::Relaxed);
            if transferred_file {
                stats_for_bytes.copied_files.fetch_add(1, Ordering::Relaxed);
            }
        }),
    }
}

/// 阶段 4 与汇总：校验、停进度行、组装汇总、映射退出码。
///
/// 退出码：130 中断（优先）；1 有失败；0 全部通过。
// 阶段 4 的入口要同时拿到清单、排除集合、两个根目录、拷贝统计、全局统计、进度行与
// 起始时刻，参数天然多；为凑参数个数再包一层结构体没有收益。
#[allow(clippy::too_many_arguments)]
fn verify_and_report(
    manifest: &scan::Manifest,
    excluded: &HashSet<paths::RelPath>,
    source: &Path,
    target_root: &Path,
    copy_stats: &copy::CopyStats,
    stats: &Arc<Stats>,
    live: &mut Live,
    started: Instant,
) -> i32 {
    // 校验阶段复用同一个处理函数：第一次 Ctrl-C 在文件之间停下并打印汇总，第二次立即退出。
    // 这里同时借用清单、排除集合、两个根目录、块大小与统计；返回一份报告，不抛错误。
    let verify_report = verify::run(manifest, excluded, source, target_root, VERIFY_CHUNK, stats);
    // 校验结束后立刻停掉进度行，让随后的汇总独占输出。
    live.finish();

    // 中断标志会被校验线程写入，这里用 `SeqCst` 读取，确保看到的是最终值。
    let interrupted = stats.cancel.load(Ordering::SeqCst);
    if interrupted {
        // 中断本身也算一个问题，因此计入失败列表。
        stats.note_failure("verification was interrupted".to_string());
    }

    // 本次真正搬运的常规文件数：进度回调只对完成的常规文件递增。
    let transferred_files = stats.copied_files.load(Ordering::Relaxed);
    // 样例列表有上限，计数没有上限：因此计数用 `failure_count`，列表只作为样例。
    let mut failures = stats.failure_examples();
    let mut failure_count = stats.failure_count();
    // 校验阶段的三类问题也要并进同一份列表。
    // `clone()` 是因为 `verify_report` 后面还要用到（取 `matched` 等字段）。
    failures.extend(verify_report.mismatched.clone());
    failures.extend(
        verify_report
            .missing
            .iter()
            // `map` 把每个缺失路径转成一句话，`extend` 直接把这些项追加进 `Vec`。
            .map(|p| format!("{p}: target file missing")),
    );
    failures.extend(verify_report.errors.clone());
    // 计数同样要加上校验失败数，才能与列表口径一致。
    failure_count += verify_failed(&verify_report);

    // 汇总结构体在这里一次性组装好，随后交给 `report::print` 排版。
    let summary = Summary {
        source: source.to_path_buf(),
        target: target_root.to_path_buf(),
        // 清单里的文件数与总字节数即"应复制"的口径。
        files_total: manifest.files.len(),
        bytes_total: manifest.total_bytes,
        // 到此为止的总耗时。
        elapsed: started.elapsed(),
        // 下面四个计数来自内置拷贝模块的汇总。
        created: copy_stats.files_created,
        updated: copy_stats.files_updated,
        // 跳过的常规文件 = 清单总数 - 本次真正搬运的常规文件数，再加上 preflight 跳过的不可读文件。
        skipped: manifest.files.len().saturating_sub(transferred_files)
            + stats.files_skipped.load(Ordering::Relaxed),
        deleted: copy_stats.files_deleted as usize,
        // 实际搬运的文件数与字节数来自 rcca 自己的回调统计与拷贝模块汇总。
        transferred_files,
        bytes_transferred: copy_stats.bytes_transferred,
        // 校验结果：通过数、失败数、检查过的字节数。
        verified: verify_report.matched,
        verify_failed: verify_failed(&verify_report),
        checked_bytes: verify_report.checked_bytes,
        failure_count,
        failures,
        interrupted,
    };
    // 汇总写到 stdout；stderr 上此时已经没有进度行。
    report::print(&summary);

    // 中断优先：即使同时有失败，也返回 130 表明结果不完整。
    if interrupted {
        return 130;
    }
    // 有失败返回 1，全部通过返回 0；这里返回退出码而不是结束进程，
    // 由 `main` 统一调用 `std::process::exit`。
    if summary.failure_count == 0 {
        0
    } else {
        1
    }
}

/// 统计未通过校验的文件数。
fn verify_failed(report: &verify::VerifyReport) -> usize {
    // 三类问题之和：摘要不一致、目标缺失、读取或检查出错。
    report.mismatched.len() + report.missing.len() + report.errors.len()
}

/// 安装 Ctrl-C 处理函数，按阶段区分语义。
///
/// 复制阶段（`copying` 为真）：拷贝在进程内执行，读写循环无法中途安全暂停，
/// 因此任何信号都直接结束进程（退出码 130）。拷贝模块把新文件暂存在
/// `.~tmp~` 里，最终文件名不会承载半截内容；下次运行开头的清理会收走残留。
///
/// 校验阶段：第一次信号置位取消标志，校验循环在当前文件结束后停下并打印汇总；
/// 第二次信号立即退出（同样 130）。校验只在文件之间检查取消标志，单个超大文件
/// 的哈希期间无法中断，第二个信号因此是强制收尾的手段。
///
/// `ctrlc::set_handler` 要求闭包 `'static` 且可在其他线程执行，
/// 因此同样用 `move` 把 `Arc` 的克隆送入闭包。返回值忽略：
/// 重复安装会失败，但这里没有更好的补救措施。
fn install_signal_handler(stats: &Arc<Stats>, copying: &Arc<AtomicBool>) {
    // 克隆两份 `Arc` 交给闭包，原引用留给调用方。
    let stats = Arc::clone(stats);
    let copying = Arc::clone(copying);
    let _ = ctrlc::set_handler(move || {
        if copying.load(Ordering::SeqCst) {
            // 复制期间：直接退出，不打印汇总，目标里可能留着未校验的文件。
            // 这条路径绕过了 `main` 的收尾，所以自己把控制台代码页恢复回去。
            console::restore();
            std::process::exit(130);
        }
        // 校验期间：第一次信号请求优雅停止；`swap` 返回旧值，
        // 旧值为真说明这是第二次信号，立即退出。
        if stats.cancel.swap(true, Ordering::SeqCst) {
            console::restore();
            std::process::exit(130);
        }
    });
}

/// 把可能还不存在的路径解析成规范绝对路径，且不创建任何目录。
///
/// 分两步：先做纯字面的规范化（`.` 丢掉、`..` 弹掉上一段），再找到最长的已存在前缀并
/// 规范化它（解析符号链接），最后把剩余片段拼回去。这样嵌套判断看到的路径与
/// `create_dir_all` 将要创建的路径一致，既不会漏判，也不会在判断之前往源介质里写目录。
fn resolve_target(path: &Path) -> std::io::Result<PathBuf> {
    // 相对路径先拼上当前目录，后续判断都基于绝对路径。
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    // 字面规范化：`..` 必须在这里消解，否则它会活到拼回阶段，
    // 让 `starts_with` 判断与真实的创建位置对不上（例如 `missing/../card/out`）。
    let mut lexical = PathBuf::new();
    for comp in absolute.components() {
        match comp {
            // `CurDir` 没有意义，直接跳过。
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(lexical.components().next_back(), Some(Component::Normal(_))) {
                    lexical.pop();
                } else if !matches!(lexical.components().next_back(), Some(Component::RootDir)) {
                    // Windows 盘符相对路径（如 `C:..\out`）在没有普通目录段时保留 `..`，
                    // 避免退化为 `C:out`。
                    lexical.push(Component::ParentDir.as_os_str());
                }
            }
            // 其余片段（根、Windows 前缀、普通名字）原样拼上。
            other => lexical.push(other.as_os_str()),
        }
    }
    // 从完整路径往回退，直到找到一个已存在的前缀；`rest` 按从深到浅的顺序记录退掉的片段。
    let mut existing = lexical.as_path();
    let mut rest: Vec<&OsStr> = Vec::new();
    while !existing.exists() {
        // 退到没有父目录或没有名字（根目录）时停止，此时字面结果已经是能给的最优答案。
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            // 这条路径会进错误提示，因此同样去掉 Windows 的 `\\?\` 前缀。
            return Ok(paths::strip_verbatim(&lexical));
        };
        rest.push(name);
        existing = parent;
    }
    // 已存在的前缀规范化后再把退掉的片段按原顺序拼回。
    let mut resolved = fs::canonicalize(existing)?;
    for name in rest.iter().rev() {
        resolved.push(name);
    }
    // `canonicalize` 在 Windows 上带 `\\?\` 前缀；调用方会把它写进提示，先还原成普通写法。
    Ok(paths::strip_verbatim(&resolved))
}

/// 单复数后缀：1 时为空串，其余为 `s`。
///
/// 提示语里的计数都用它拼后缀，避免出现 "1 unreadable files" 这类写法。
fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// 写入一个探测文件来确认目标目录可写。
///
/// 之所以真的写一次而不是检查权限位：ACL、只读挂载、磁盘配额等问题
/// 只有实际写入才会暴露。探测文件名带上进程号，避免并发运行时互相干扰。
///
/// 创建用 `create_new`：如果事先存在同名条目（典型情况是别人放好的符号链接），
/// 普通的创建会顺着链接写到别处去，而只接受"此名尚不存在"的打开不会跟随链接，
/// 于是这种情况落到"换一个名字重试"，不会去碰链接指向的文件。
fn check_writable(root: &Path) -> Result<()> {
    // `write_all` 来自 `Write` trait，须在本函数内引入；这样不会污染整个文件的作用域。
    use std::io::Write;

    // 每个候选名字只用一次；名字全被占用时如实报告，不能谎称可写。
    const ATTEMPTS: usize = 4;
    let mut last = None;
    for attempt in 0..ATTEMPTS {
        let probe = root.join(probe_name(attempt));
        // 先打开再写：打开失败与写入失败都说明"这个目录写不进去"，但错误来源不同。
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(mut file) => {
                // `b"probe"` 是字节字面量，`write_all` 接受任意 `&[u8]`。
                let written = file.write_all(b"probe");
                // 先关闭再删除：Windows 上句柄未关闭时删不掉文件。
                drop(file);
                // 用完删除；即使删除失败也不影响可写性的判断，所以忽略结果。
                let _ = fs::remove_file(&probe);
                // 写入失败说明目标写不进去，把上下文和原始错误一起返回（退出码 3）。
                return written.map_err(|err| {
                    Error::preflight_io(
                        format!("target directory is not writable: {}", root.display()),
                        err,
                    )
                });
            }
            // 名字被占用（残留文件、pid 复用或预先放好的同名条目）：换下一个名字。
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => last = Some(err),
            // 其余错误（权限、只读挂载等）直接就是答案。
            Err(err) => {
                return Err(Error::preflight_io(
                    format!("target directory is not writable: {}", root.display()),
                    err,
                ))
            }
        }
    }
    Err(Error::preflight_io(
        format!(
            "cannot run the writability probe in the target, every candidate name is taken: {}",
            root.display()
        ),
        last.unwrap_or_else(|| std::io::Error::other("no probe name was available")),
    ))
}

/// 探测文件名：第一个候选是 `.rcca-probe-<pid>`，之后的候选再加序号后缀。
fn probe_name(attempt: usize) -> String {
    // `std::process::id()` 返回当前进程号，拼进文件名即可让并发运行互不干扰。
    let pid = std::process::id();
    if attempt == 0 {
        format!(".rcca-probe-{pid}")
    } else {
        format!(".rcca-probe-{pid}-{attempt}")
    }
}

/// 删除目标卷上遗留的临时条目，返回删除的临时文件数量。
///
/// 覆盖两种形态：直接以临时名命名的文件，以及拷贝暂存留下的
/// `.~tmp~` 目录。后者必须整目录删除——里面的文件名是原始文件名，按名字
/// 逐个判断不会命中，这正是旧实现清不掉中断残留的原因。
fn clean_stale(root: &Path) -> usize {
    let mut removed = 0usize;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            // 目录按名字判断：暂存目录内的文件名是正常的，不能再逐个筛。
            if file_type.is_dir() {
                if paths::looks_like_tmp(&name) {
                    let files = count_stale_files(&path);
                    if fs::remove_dir_all(&path).is_ok() {
                        removed += files;
                    }
                } else {
                    pending.push(path);
                }
                continue;
            }
            // 符号链接即使是目录也按普通条目删除，不跟随它进入目标之外。
            if paths::looks_like_tmp(&name) && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// 数出暂存目录里的文件数，用于"已清理 N 个残留文件"的提示。
///
/// 读目录失败时返回 0：宁可少报，也不因为统计失败而放弃删除整个暂存目录。
fn count_stale_files(root: &Path) -> usize {
    let mut count = 0usize;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                Ok(_) => count += 1,
                Err(_) => {}
            }
        }
    }
    count
}

/// 取目标卷的文件系统类型名。
///
/// 三个平台分支靠 `#[cfg]` 在编译期择一保留，函数签名保持一致，
/// 因此调用点（`fs_type_name(&target_root)`）无需关心平台。
#[cfg(target_os = "macos")]
fn fs_type_name(path: &Path) -> Option<String> {
    // C 字符串与把 `OsStr` 转成字节的扩展 trait。
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    // 调用 C 接口需要以空字节结尾的字符串；路径里含空字节时 `CString::new` 返回 `Err`，
    // 用 `ok()?` 直接放弃检查（`?` 在返回 `Option` 的函数里遇到 `None` 就提前返回）。
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // 这里的 `buf` 是 C 结构体，先全部置零再交给 C 填充。`unsafe` 是必须的：
    // 零初始化后立即由 C 写入，且字段类型都是整数数组，没有无效值风险。
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    // C 函数返回 0 表示成功，非 0 表示失败（通常路径不可访问）。
    if unsafe { libc::statfs(c.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    // `from_ptr` 从 C 字符串构造 `&CStr`，其有效期依赖 `buf` 仍然存活。
    let name = unsafe { std::ffi::CStr::from_ptr(buf.f_fstypename.as_ptr()) };
    // 转成 `String` 后 `buf` 的生命周期就不再牵连返回值。
    Some(name.to_string_lossy().into_owned())
}

// Linux 分支：`statfs` 返回的是魔数而不是名字，需要自己映射。
#[cfg(target_os = "linux")]
fn fs_type_name(path: &Path) -> Option<String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    // 这里返回的名字与 macOS 分支保持同一套词汇，`is_fat_family` 才能统一判断。
    const MSDOS_SUPER_MAGIC: i64 = 0x4d44; // FAT12/16/32
    const EXFAT_SUPER_MAGIC: i64 = 0x2011_bab0;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    // Linux 用魔数标识文件系统类型；未知类型返回 `magic:0x...` 便于排查。
    // `{other:#x}` 是带 `0x` 前缀的十六进制输出。
    match buf.f_type as i64 {
        MSDOS_SUPER_MAGIC => Some("msdos".to_string()),
        EXFAT_SUPER_MAGIC => Some("exfat".to_string()),
        other => Some(format!("magic:{other:#x}")),
    }
}

/// 其他平台没有实现，返回 `None` 表示"未知"，后续检查因此会被跳过。
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn fs_type_name(_path: &Path) -> Option<String> {
    // 参数名带下划线前缀，明确表示未使用，避免编译警告。
    None
}

/// 判断是否属于 FAT 族文件系统，这类文件系统有 4 GiB 单文件上限。
///
/// `matches!` 把模式匹配写成表达式，等价于 `match ... { ... => true, _ => false }`。
fn is_fat_family(name: Option<&str>) -> bool {
    // `Some("msdos") | Some("vfat") | Some("fat")` 是 or 模式，命中任意一个即为真。
    matches!(name, Some("msdos") | Some("vfat") | Some("fat"))
}

/// 查询目标路径所在卷的可用字节数。
///
/// `#[cfg(unix)]` 写在函数体内部，两种实现都在同一函数里，避免为不同平台写两个签名相同的函数。
fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
        // `statvfs` 与 `statfs` 类似，但提供的是文件系统统计而不是类型信息。
        if unsafe { libc::statvfs(c.as_ptr(), &mut buf) } != 0 {
            return None;
        }
        let block_size = if buf.f_frsize > 0 {
            buf.f_frsize as u64
        } else {
            buf.f_bsize as u64
        };
        if block_size == 0 {
            return None;
        }
        (buf.f_bavail as u64).checked_mul(block_size)
    }
    #[cfg(not(unix))]
    {
        // 非 Unix 平台直接报告"未知"，前置检查会跳过容量判断。
        // `let _ = path;` 显式声明"参数未使用"，避免未使用变量的警告。
        let _ = path;
        None
    }
}

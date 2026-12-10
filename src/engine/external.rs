//! 外部拷贝引擎的定位、调用与输出收集。
//!
//! 查找顺序固定：`rcca` 所在目录的 `oc-rsync`，然后是 `PATH` 里的 `rsync`。
//! 引擎只负责搬运文件；rcca 自己决定参数、解析输出并统计结果。

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use crate::error::{Error, Result};
use crate::stats::Stats;

use super::output::Parser;
use super::{CopyStats, Observers, Options};

/// 找到的引擎种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 与 rcca 同目录的 `oc-rsync`。
    OcRsync,
    /// `PATH` 里的系统 `rsync`。
    Rsync,
}

impl Kind {
    fn program_name(self) -> &'static str {
        #[cfg(windows)]
        match self {
            Kind::OcRsync => "oc-rsync.exe",
            Kind::Rsync => "rsync.exe",
        }
        #[cfg(not(windows))]
        match self {
            Kind::OcRsync => "oc-rsync",
            Kind::Rsync => "rsync",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::OcRsync => "oc-rsync",
            Kind::Rsync => "rsync",
        }
    }
}

/// 实际要执行的拷贝引擎。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engine {
    pub program: PathBuf,
    pub kind: Kind,
}

/// 按固定顺序定位引擎：先同目录的 `oc-rsync`，再 `PATH` 里的 `rsync`。
pub fn find_engine() -> Result<Engine> {
    let executable = env::current_exe()
        .map_err(|err| Error::copy(format!("cannot locate the rcca executable: {err}")))?;
    let directory = executable.parent().ok_or_else(|| {
        Error::copy(format!(
            "cannot determine the directory of {}",
            executable.display()
        ))
    })?;
    locate(directory, env::var_os("PATH").as_deref())
}

/// 在显式给出的目录与 `PATH` 中定位引擎，便于测试。
///
/// 同目录的候选按文件名前缀 `oc-rsync` 匹配，因此 `oc-rsync`、
/// `oc-rsync-macos-arm64`、`oc-rsync-windows-x64.exe` 都算；架构后缀不参与解析。
/// 多个候选时用 `--version` 试跑，跳过不能在本机执行的其它架构。
fn locate(directory: &Path, path: Option<&OsStr>) -> Result<Engine> {
    let (candidates, unusable) = local_candidates(directory)?;
    let mut failures = Vec::new();
    for candidate in candidates {
        if spawns(&candidate) {
            return Ok(Engine {
                program: candidate,
                kind: Kind::OcRsync,
            });
        }
        failures.push(candidate.display().to_string());
    }
    if !failures.is_empty() {
        return Err(Error::copy(format!(
            "no oc-rsync next to rcca can run on this host: {}",
            failures.join(", ")
        )));
    }
    if !unusable.is_empty() {
        return Err(Error::copy(format!(
            "found {} next to rcca but it is not an executable file",
            unusable[0].display()
        )));
    }

    let path = path.ok_or_else(|| {
        Error::copy("no copy engine found: PATH is unset and no oc-rsync sits next to rcca")
    })?;
    for directory in env::split_paths(path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let candidate = directory.join(Kind::Rsync.program_name());
        if is_executable(&candidate) {
            return Ok(Engine {
                program: candidate,
                kind: Kind::Rsync,
            });
        }
    }
    Err(Error::copy(
        "no copy engine found: put oc-rsync next to rcca or install rsync in PATH",
    ))
}

/// 列出同目录里名字以 `oc-rsync` 开头的文件。
///
/// 返回 (可执行候选, 存在但不可执行的候选)。候选按“精确 `oc-rsync` 优先，
/// 其余按名字排序”排列，保证同一目录下结果稳定。
fn local_candidates(directory: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) => {
            return Err(Error::copy(format!(
                "cannot list {} to find oc-rsync: {err}",
                directory.display()
            )));
        }
    };
    let exact = Kind::OcRsync.program_name();
    let mut candidates = Vec::new();
    let mut unusable = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            continue;
        };
        if !name_text.starts_with("oc-rsync") {
            continue;
        }
        let path = entry.path();
        if is_executable(&path) {
            candidates.push(path);
        } else {
            unusable.push(path);
        }
    }
    candidates.sort_by(|left, right| {
        let left_exact = left.file_name() == Some(OsStr::new(exact));
        let right_exact = right.file_name() == Some(OsStr::new(exact));
        // `true` 排在前面：相等时比较名字，保证顺序确定。
        right_exact.cmp(&left_exact).then_with(|| left.cmp(right))
    });
    unusable.sort();
    Ok((candidates, unusable))
}

/// 试跑候选的 `--version`，确认它能在本机执行。
///
/// 直接执行实际复制参数也能发现架构不符，但那时可能已经动过目标目录；
/// 版本探测只读，且 oc-rsync 与 rsync 都支持这个参数。
fn spawns(program: &Path) -> bool {
    Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 是否是当前用户可执行的常规文件。
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

/// 拼出传给引擎的参数。
fn build_args(source: &Path, target: &Path, opts: &Options) -> Vec<OsString> {
    // `-rlpt` 对应递归、保留符号链接、权限与时间戳；不带 `-o/-g/-D`，普通用户也能跑。
    let mut args: Vec<OsString> = vec!["-rlpt".into()];
    if opts.delete {
        args.push("--delete".into());
    }
    // 先把内容写进 `.~tmp~`，全部完成后统一改名：目标里不会出现半截的最终文件。
    args.push("--delay-updates".into());
    // `--progress` 提供实时字节数；`--out-format` 提供完成条目的类型、长度与名字。
    // 不依赖 `-v`：oc-rsync 对该参数的处理不稳定，而这两个参数在两种引擎上都可用。
    args.push("--progress".into());
    args.push("--out-format=%i %l %n".into());
    for rel in &opts.exclude {
        args.push(format!("--exclude=/{}", escape_filter_glob(rel)).into());
    }
    args.push(append_trailing_sep(source));
    args.push(target.as_os_str().to_os_string());
    args
}

/// 在路径末尾追加平台路径分隔符，让引擎复制目录内容而不是目录本身。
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

/// 调用外部引擎执行目录镜像，解析输出并返回统计信息。
///
/// `stats` 用于登记引擎进程号：Ctrl-C 到达 rcca 时，信号处理线程据此把 SIGINT
/// 转发给引擎，并置位取消标志。引擎结束或启动失败时通过 `EngineSlot` 清除进程号。
pub fn run(
    source: &Path,
    target: &Path,
    opts: &Options,
    observers: &Observers,
    stats: &Stats,
) -> Result<CopyStats> {
    let engine = find_engine()?;
    let args = build_args(source, target, opts);

    // 信号可能在定位引擎期间到达：此时不必再启动一个马上要被停掉的进程。
    if stats.stop_requested() {
        return Err(interrupted());
    }

    let mut command = Command::new(&engine.program);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|err| {
        Error::copy(format!(
            "cannot start {} ({}): {err}",
            engine.kind.label(),
            engine.program.display()
        ))
    })?;

    // 登记后立即持有清理守卫：此后任何提前返回都会清掉进程号，不会误伤复用的 pid。
    stats.attach_engine(child.id());
    let _slot = EngineSlot { stats };
    // 如果信号恰好在 spawn 与 attach 之间到达，处理线程当时看不到进程号，
    // 这里补发一次，保证引擎同样收到 SIGINT。
    if stats.stop_requested() {
        stats.request_stop();
    }

    // stderr 与 stdout 必须同时读，否则任一管道写满后子进程会阻塞。
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::copy("cannot capture the copy engine's stderr"))?;
    let stderr = thread::spawn(move || read_lossy(stderr));

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::copy("cannot capture the copy engine's stdout"))?;
    let mut parser = Parser::new();
    if let Err(err) = stream_lines(stdout, |line| parser.feed(line, observers)) {
        // 读输出失败时不能让引擎继续在后台写目标：先终止再回收。
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::copy(format!(
            "reading {} output failed: {err}",
            engine.kind.label()
        )));
    }

    let status = child
        .wait()
        .map_err(|err| Error::copy(format!("waiting for {} failed: {err}", engine.kind.label())))?;
    // 引擎已被回收，先清掉进程号：此后到达的信号不应再向这个（可能被复用的）pid 发信号。
    stats.detach_engine();
    let stderr = stderr.join().unwrap_or_default();

    // 中断优先：引擎可能因为收到 SIGINT 而以非零状态退出，这不算复制失败。
    if stats.stop_requested() {
        return Err(interrupted());
    }

    if !status.success() {
        return Err(Error::copy(format!(
            "{}: {}",
            engine.kind.label(),
            describe_failure(status, &stderr)
        )));
    }

    Ok(parser.finish())
}

/// 中断时的统一错误：不打印汇总，由 `main` 映射成退出码 130。
fn interrupted() -> Error {
    Error::interrupted("the copy was stopped; the target may hold unverified files")
}

/// 引擎进程号的清理守卫：`run` 的每条返回路径都会经过 `Drop`。
struct EngineSlot<'a> {
    stats: &'a Stats,
}

impl Drop for EngineSlot<'_> {
    fn drop(&mut self) {
        self.stats.detach_engine();
    }
}

/// 把输出流同时按 `\r` 与 `\n` 切成行。
fn stream_lines<R: Read>(mut reader: R, mut on_line: impl FnMut(&str)) -> std::io::Result<()> {
    let mut buffer = [0u8; 8192];
    let mut line = Vec::new();
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        for byte in &buffer[..read] {
            if *byte == b'\n' || *byte == b'\r' {
                if !line.is_empty() {
                    on_line(&String::from_utf8_lossy(&line));
                    line.clear();
                }
            } else {
                line.push(*byte);
            }
        }
    }
    if !line.is_empty() {
        on_line(&String::from_utf8_lossy(&line));
    }
    Ok(())
}

/// 读取整个流，非法 UTF-8 用替换字符表示。
fn read_lossy<R: Read>(mut reader: R) -> String {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 把退出状态与 stderr 压成一行，便于放进 `rcca: copy failed: ...`。
fn describe_failure(status: std::process::ExitStatus, stderr: &str) -> String {
    let detail = stderr.trim();
    if detail.is_empty() {
        return format!("exited with {status}");
    }
    // 只保留末尾一段，避免极端情况下把整段错误塞进一行。
    const LIMIT: usize = 4096;
    let tail: String = if detail.chars().count() > LIMIT {
        detail
            .chars()
            .skip(detail.chars().count() - LIMIT)
            .collect()
    } else {
        detail.to_string()
    };
    let flattened = tail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    format!("{flattened} (exit status {status})")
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
    fn args_carry_mirror_progress_and_literal_excludes() {
        let args = build_args(
            Path::new("/card"),
            Path::new("/backup"),
            &Options {
                delete: true,
                exclude: vec!["sub/clip_[1].bin".to_string()],
            },
        );
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-rlpt".to_string()));
        assert!(args.contains(&"--delete".to_string()));
        assert!(args.contains(&"--progress".to_string()));
        assert!(args.contains(&r"--exclude=/sub/clip_\[1\].bin".to_string()));
        assert!(args.last().unwrap().ends_with("backup"));
    }

    #[cfg(unix)]
    #[test]
    fn prefers_oc_rsync_in_the_same_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("oc-rsync");
        fs::write(&local, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&local, fs::Permissions::from_mode(0o755)).unwrap();

        let path_dir = tempfile::tempdir().unwrap();
        let rsync = path_dir.path().join("rsync");
        fs::write(&rsync, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();

        let engine = locate(dir.path(), Some(path_dir.path().as_os_str())).unwrap();
        assert_eq!(engine.kind, Kind::OcRsync);
        assert_eq!(engine.program, local);
    }

    #[cfg(unix)]
    #[test]
    fn matches_the_oc_rsync_prefix_and_ignores_the_arch_suffix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("oc-rsync-macos-arm64");
        fs::write(&local, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&local, fs::Permissions::from_mode(0o755)).unwrap();

        let engine = locate(dir.path(), None).unwrap();
        assert_eq!(engine.kind, Kind::OcRsync);
        assert_eq!(engine.program, local);
    }

    #[cfg(unix)]
    #[test]
    fn skips_a_prefixed_binary_that_cannot_run_here() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let foreign = dir.path().join("oc-rsync-linux-armv7");
        fs::write(&foreign, b"not a native executable").unwrap();
        fs::set_permissions(&foreign, fs::Permissions::from_mode(0o755)).unwrap();
        let native = dir.path().join("oc-rsync-macos-arm64");
        fs::write(&native, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&native, fs::Permissions::from_mode(0o755)).unwrap();

        let engine = locate(dir.path(), None).unwrap();
        assert_eq!(engine.program, native);
    }

    #[cfg(unix)]
    #[test]
    fn falls_back_to_system_rsync() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let rsync = path_dir.path().join("rsync");
        fs::write(&rsync, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&rsync, fs::Permissions::from_mode(0o755)).unwrap();

        let engine = locate(dir.path(), Some(path_dir.path().as_os_str())).unwrap();
        assert_eq!(engine.kind, Kind::Rsync);
        assert_eq!(engine.program, rsync);
    }

    #[cfg(unix)]
    #[test]
    fn a_present_but_unusable_oc_rsync_is_an_error_not_a_silent_fallback() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("oc-rsync"), b"not executable").unwrap();

        let err = locate(dir.path(), None).unwrap_err();
        assert!(format!("{err}").contains("not an executable"));
    }

    #[test]
    fn missing_engines_report_both_places() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let err = locate(dir.path(), Some(empty.path().as_os_str())).unwrap_err();
        assert!(format!("{err}").contains("oc-rsync"));
        assert!(format!("{err}").contains("rsync"));
    }
}

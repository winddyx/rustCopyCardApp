//! Failure paths: preflight failures, copy conflicts, skipped unreadable files, interrupts.

use std::fs;
use std::path::Path;
// 这两个 import 只服务于 Unix 上的 SIGINT 测试；不加 `#[cfg]` 会让其他目标上出现
// "unused import" 警告，`clippy -D warnings` 因此在 Windows 上失败。
#[cfg(unix)]
use std::process::{Command as StdCommand, Stdio};
#[cfg(unix)]
use std::time::Duration;

use assert_cmd::Command;
use tempfile::TempDir;

fn rcca() -> Command {
    Command::cargo_bin("rcca").expect("building the rcca binary")
}

fn write_file(root: &Path, rel: &str, data: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, data).unwrap();
}

/// 伪终端会话：进度行只在 stderr 是终端时绘制，所以测试给子进程一对伪终端，
/// 再从主端读到阶段文本，把它当作"复制已结束、校验已开始"的确定信号。
#[cfg(unix)]
mod pty {
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{FromRawFd, RawFd};
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// 子进程，以及它写在 stderr 上的原始字节。
    pub struct Session {
        child: Child,
        // 进度行带 `\r` 与转义序列，且可能被拆成多次读取，因此按字节累积后再匹配。
        seen: Arc<Mutex<Vec<u8>>>,
    }

    impl Session {
        /// 用伪终端的从端作 stderr 启动命令；stdout 仍是管道，留给汇总。
        pub fn spawn(mut command: Command) -> Self {
            let (master, slave) = open_pty();
            command.stdout(Stdio::piped());
            // `from_raw_fd` 接管从端的所有权；`command` 析构时父进程这一侧随之关闭。
            command.stderr(unsafe { Stdio::from_raw_fd(slave) });
            let child = command.spawn().expect("spawning rcca under a pty");
            drop(command);

            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut master = unsafe { File::from_raw_fd(master) };
                let mut buffer = [0u8; 512];
                // 子进程退出后主端读到 EOF 或 EIO，两种都按读取结束处理。
                while let Ok(read) = master.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    match sink.lock() {
                        Ok(mut seen) => seen.extend_from_slice(&buffer[..read]),
                        Err(_) => break,
                    }
                }
            });
            Self { child, seen }
        }

        /// 子进程号，供测试发送信号。
        pub fn id(&self) -> u32 {
            self.child.id()
        }

        /// 等 stderr 上出现指定文本；超时返回 `false`。
        pub fn wait_for(&self, needle: &str, within: Duration) -> bool {
            let needle = needle.as_bytes();
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                if let Ok(seen) = self.seen.lock() {
                    if seen.windows(needle.len()).any(|window| window == needle) {
                        return true;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }

        /// 收集退出状态与 stdout 上的汇总。
        pub fn finish(self) -> Output {
            self.child.wait_with_output().expect("waiting for rcca")
        }
    }

    /// 分配一对伪终端，返回主端与从端。
    ///
    /// 终端固定成 100 列：进度行会按终端宽度省略字段，太窄时连阶段标签都会被截断，
    /// 固定尺寸让测试不依赖运行环境的终端宽度。两侧都设 `FD_CLOEXEC`，否则测试期间
    /// 启动的其他子进程会继承它们，主端等不到 EOF。
    fn open_pty() -> (RawFd, RawFd) {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        // `ws_col` 至少要能放下标签与百分比，100 列足够显示全部字段。
        let mut size = libc::winsize {
            ws_row: 40,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // 两个平台只有参数常量性不同：Linux 收 `*const`，macOS 收 `*mut`。
        #[cfg(target_os = "macos")]
        let created = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        #[cfg(not(target_os = "macos"))]
        let created = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &mut size as *mut libc::winsize as *const libc::winsize,
            )
        };
        assert_eq!(
            created,
            0,
            "openpty failed: {}",
            std::io::Error::last_os_error()
        );
        for fd in [master, slave] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0, "fcntl(F_GETFD) failed");
            let updated = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
            assert_eq!(updated, 0, "fcntl(F_SETFD) failed");
        }
        (master, slave)
    }
}

#[test]
fn target_inside_source_is_usage_error() {
    let src = TempDir::new().unwrap();
    write_file(src.path(), "a.bin", b"x");
    let nested = src.path().join("out");

    rcca().arg(src.path()).arg(&nested).assert().code(2);
    // 被拒绝的命令不能在源介质上留下痕迹：目标目录要到检查通过之后才创建。
    assert!(
        !nested.exists(),
        "a rejected target must not be created inside the source"
    );
}

#[test]
fn a_parent_component_in_the_target_cannot_smuggle_it_into_the_source() {
    // `missing/../card/out` 里的 `..` 必须先消解，否则嵌套判断与真实的创建位置对不上。
    let parent = TempDir::new().unwrap();
    let src = parent.path().join("card");
    fs::create_dir_all(&src).unwrap();
    write_file(&src, "a.bin", b"x");
    let target = parent.path().join("missing/../card/out");

    rcca().arg(&src).arg(&target).assert().code(2);
    assert!(
        !src.join("out").exists(),
        "the rejected target must not appear inside the source"
    );
    assert!(
        !parent.path().join("missing").exists(),
        "not even the intermediate directory may be created"
    );
}

#[test]
fn source_equals_target_is_usage_error() {
    let src = TempDir::new().unwrap();
    write_file(src.path(), "a.bin", b"x");

    rcca().arg(src.path()).arg(src.path()).assert().code(2);
}

#[test]
fn missing_source_is_preflight_error() {
    let dst = TempDir::new().unwrap();
    rcca()
        .arg("/nonexistent-card-path-xyz")
        .arg(dst.path())
        .assert()
        .code(3);
}

#[cfg(unix)]
#[test]
fn unreadable_source_is_skipped_not_fatal() {
    use std::os::unix::fs::PermissionsExt;
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "secret.bin", b"data");
    let path = src.path().join("secret.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    // root 下读取仍会成功，此时整次运行正常结束；普通用户下不可读文件被跳过，
    // 运行以退出码 1 结束（v5 起不再因个别不可读文件而整体前置失败）。
    if output.status.code() != Some(0) {
        assert_eq!(output.status.code(), Some(1));
    }

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
}

#[cfg(unix)]
#[test]
fn unreadable_files_are_skipped_and_the_rest_copied() {
    use std::os::unix::fs::PermissionsExt;
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "ok.bin", b"good");
    write_file(src.path(), "secret.bin", b"data");
    let path = src.path().join("secret.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    if output.status.code() != Some(0) {
        assert_eq!(
            output.status.code(),
            Some(1),
            "only individual files may fail"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        // 一个文件只算一个问题：不可读文件由 preflight 的记录统一计数。
        let listed: Vec<&str> = stdout
            .lines()
            .filter(|line| line.starts_with("    - "))
            .filter(|line| line.contains("secret.bin"))
            .collect();
        assert_eq!(listed.len(), 1, "one problem per skipped file: {stdout}");
    }
    assert!(dst.path().join("ok.bin").exists());
}

#[cfg(unix)]
#[test]
fn a_symlinked_target_is_replaced_not_followed() {
    // 目标位置是一个指向别处的符号链接：拷贝模块必须换掉链接本身，不能顺着它写进被指向的文件。
    // （verify 模块对符号链接目标的拒绝由单元测试 `verify::tests::a_symlinked_target_is_not_verified` 覆盖。）
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let source_file = src.path().join("f.bin");
    fs::write(&source_file, b"AAAAA").unwrap();
    let victim = outside.path().join("victim.bin");
    fs::write(&victim, b"ORIGINAL").unwrap();
    let link = dst.path().join("f.bin");
    std::os::unix::fs::symlink(&victim, &link).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    assert!(
        output.status.success(),
        "a symlink in the target is replaced by a regular file: {output:?}"
    );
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
fn a_nested_unreadable_file_is_reported_once() {
    use std::os::unix::fs::PermissionsExt;

    // 多段相对路径：去重靠 `target_root.join(rel)`，嵌套路径也必须与拷贝模块的目标路径对上。
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "100MEDIA/ok.bin", b"good");
    write_file(src.path(), "100MEDIA/secret.bin", b"data");
    let path = src.path().join("100MEDIA/secret.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    if output.status.code() != Some(0) {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(1), "output: {stdout}");
        let listed = stdout
            .lines()
            .filter(|line| line.starts_with("    - "))
            .filter(|line| line.contains("100MEDIA/secret.bin"))
            .count();
        assert_eq!(listed, 1, "a nested skip is reported once: {stdout}");
    }
    assert!(dst.path().join("100MEDIA/ok.bin").exists());
}

#[cfg(unix)]
#[test]
fn a_copy_error_prints_no_summary() {
    use std::os::unix::fs::PermissionsExt;

    // 拷贝出错时整体中止；这里只检查失败信息与“不打印汇总”的约定。
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    for name in ["a.bin", "b.bin", "c.bin"] {
        write_file(src.path(), &format!("sub/{name}"), b"payload");
    }
    let locked = dst.path().join("sub");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    // root 下写只读目录仍会成功，此时没有错误，断言跳过。
    if output.status.code() != Some(0) {
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("copy failed") && stderr.contains("Permission denied"),
            "the copy aborts on the first error: {stderr}"
        );
        assert!(
            output.stdout.is_empty(),
            "an aborted copy prints no summary: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[cfg(unix)]
#[test]
fn copy_permission_error_aborts_with_exit_one() {
    use std::os::unix::fs::PermissionsExt;

    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "sub/a.bin", b"payload");
    let locked = dst.path().join("sub");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    if output.status.code() != Some(0) {
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("copy failed") && stderr.contains("Permission denied"),
            "stderr: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_fifo_in_the_source_fails_preflight() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "real.bin", b"data");
    let fifo = src.path().join("pipe.fifo");
    let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // 管道节点交给拷贝模块会被当作普通文件读取并永久阻塞，因此必须在 preflight 拒绝。
    let created = unsafe { libc::mkfifo(path.as_ptr(), 0o644) };
    assert_eq!(created, 0, "could not create the fifo");

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(3),
        "a special file is a preflight failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("special file"), "stderr: {stderr}");
    assert!(stderr.contains("pipe.fifo"), "name the file: {stderr}");
    assert!(
        !dst.path().join("real.bin").exists(),
        "nothing may be copied when the source is refused"
    );
}

#[cfg(unix)]
#[test]
fn a_socket_in_the_source_fails_preflight() {
    use std::os::unix::net::UnixListener;

    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "real.bin", b"data");
    // `UnixListener` 在文件系统里留下一个套接字节点；绑定成功即创建。
    let _socket = UnixListener::bind(src.path().join("ipc.sock")).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(3),
        "a socket is a preflight failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn path_with_tmp_suffix_is_rejected() {
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), ".sy-0badc0de.tmp", b"x");

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("path rule conflicts"), "stderr: {stderr}");
}

#[test]
fn nested_source_inside_target_is_usage_error() {
    let parent = TempDir::new().unwrap();
    let src = parent.path().join("card");
    fs::create_dir_all(&src).unwrap();
    write_file(&src, "a.bin", b"x");

    rcca().arg(&src).arg(parent.path()).assert().code(2);
}

#[cfg(unix)]
#[test]
fn sigint_never_leaves_a_partial_final_file() {
    const SIZE: usize = 256 * 1024 * 1024;
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    let big = src.path().join("big.bin");
    {
        let mut file = fs::File::create(&big).unwrap();
        use std::io::Write;
        let chunk = vec![0xABu8; 1024 * 1024];
        for _ in 0..SIZE / chunk.len() {
            file.write_all(&chunk).unwrap();
        }
        file.sync_all().unwrap();
    }

    let child = StdCommand::new(assert_cmd::cargo::cargo_bin("rcca"))
        .arg(src.path())
        .arg(dst.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    std::thread::sleep(Duration::from_millis(60));
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let status = child.wait_with_output().unwrap().status;

    let final_path = dst.path().join("big.bin");
    if final_path.exists() {
        // The final file name may only appear after a complete copy.
        assert_eq!(
            fs::metadata(&final_path).unwrap().len(),
            SIZE as u64,
            "no incomplete final file may survive an interrupt"
        );
    } else {
        assert!(
            status.code().is_none() || status.code() == Some(130),
            "an interrupt exits with 130 or is killed by the signal: {:?}",
            status.code()
        );
    }
}

/// 校验阶段的中断语义：第一次 SIGINT 只请求优雅停止，校验在文件之间停下，
/// 汇总照常写到 stdout 并标记中断，退出码 130。复制阶段的中断由上一个测试覆盖。
#[cfg(unix)]
#[test]
fn sigint_during_verification_reports_an_interrupted_summary() {
    const FILES: usize = 4000;
    const SIZE: usize = 8 * 1024;

    // 足够多的文件让校验阶段持续到进度行至少刷新一次，测试才有稳定的观测点。
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    let blob = vec![0x5Au8; SIZE];
    for index in 0..FILES {
        write_file(src.path(), &format!("f{index:05}.bin"), &blob);
    }
    // 先把目标填满；之后每次运行只剩快检与校验，不搬运任何数据，
    // 因此中断不会改变目标内容。
    rcca().arg(src.path()).arg(dst.path()).assert().success();

    // 进度行出现 `VERIFY` 时复制已经结束、`copying` 已清零，此后的信号必然走
    // "优雅停止"分支。用阶段文本而不是按耗时比例等待，测试结果与机器快慢无关。
    let mut command = StdCommand::new(assert_cmd::cargo::cargo_bin("rcca"));
    command.arg(src.path()).arg(dst.path());
    let session = pty::Session::spawn(command);
    assert!(
        session.wait_for("VERIFY", Duration::from_secs(300)),
        "the progress line never reached the verification phase"
    );
    let signalled = unsafe { libc::kill(session.id() as i32, libc::SIGINT) };
    assert_eq!(
        signalled,
        0,
        "SIGINT arrived after rcca exited: {}",
        std::io::Error::last_os_error()
    );

    let output = session.finish();
    assert_eq!(
        output.status.code(),
        Some(130),
        "a gracefully interrupted verification exits with 130"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("! Interrupted"),
        "the interrupted run marks the summary: {stdout}"
    );
    // 中断也要留下完整结果块：进度行在 stderr，汇总只在 stdout。
    assert!(
        stdout.contains("Verify"),
        "the interrupted run still prints the summary: {stdout}"
    );
}

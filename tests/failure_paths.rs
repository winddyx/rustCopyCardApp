//! Failure paths: preflight failures, copy conflicts, interrupts, per-file errors.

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
fn unreadable_source_fails_preflight() {
    use std::os::unix::fs::PermissionsExt;
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "secret.bin", b"data");
    let path = src.path().join("secret.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let output = rcca().arg(src.path()).arg(dst.path()).output().unwrap();
    // Reading still succeeds as root; the run then completes normally.
    if output.status.code() != Some(0) {
        assert_eq!(output.status.code(), Some(3));
    }

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
}

#[cfg(unix)]
#[test]
fn skip_unreadable_copies_the_rest() {
    use std::os::unix::fs::PermissionsExt;
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "ok.bin", b"good");
    write_file(src.path(), "secret.bin", b"data");
    let path = src.path().join("secret.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let output = rcca()
        .arg(src.path())
        .arg(dst.path())
        .arg("--skip-unreadable")
        .output()
        .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    if output.status.code() != Some(0) {
        assert_eq!(
            output.status.code(),
            Some(1),
            "with --skip-unreadable only individual files may fail"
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
    // 目标位置是一个指向别处的符号链接：引擎必须换掉链接本身，不能顺着它写进被指向的文件。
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
fn skip_unreadable_reports_a_nested_file_once() {
    use std::os::unix::fs::PermissionsExt;

    // 多段相对路径：去重靠 `target_root.join(rel)`，嵌套路径也必须与引擎的目标路径对上。
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    write_file(src.path(), "100MEDIA/ok.bin", b"good");
    write_file(src.path(), "100MEDIA/secret.bin", b"data");
    let path = src.path().join("100MEDIA/secret.bin");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let output = rcca()
        .arg(src.path())
        .arg(dst.path())
        .arg("--skip-unreadable")
        .output()
        .unwrap();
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
fn fail_fast_aborts_on_the_first_error() {
    use std::os::unix::fs::PermissionsExt;

    // 引擎报错时整体中止；这里只检查失败信息与“不打印汇总”的约定。
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    for name in ["a.bin", "b.bin", "c.bin"] {
        write_file(src.path(), &format!("sub/{name}"), b"payload");
    }
    let locked = dst.path().join("sub");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    let output = rcca()
        .arg(src.path())
        .arg(dst.path())
        .arg("--fail-fast")
        .output()
        .unwrap();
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
    // 管道节点交给拷贝引擎会被当作普通文件读取并永久阻塞，因此必须在 preflight 拒绝。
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
fn interrupting_rcca_stops_the_copy_engine() {
    use std::os::unix::fs::PermissionsExt;

    // 集成测试必须能控制“同目录的 oc-rsync”：把 rcca 复制到临时目录，
    // 并在旁边放一个只会写心跳、等待 SIGINT 的脚本，避免依赖本机安装的引擎。
    let bin = TempDir::new().unwrap();
    let program = bin.path().join("rcca");
    fs::copy(assert_cmd::cargo::cargo_bin("rcca"), &program).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let engine = bin.path().join("oc-rsync");
    fs::write(
        &engine,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then exit 0; fi
eval target=\${$#}
echo $$ > "$target/engine.pid"
: > "$target/engine-alive"
trap 'rm -f "$target/engine-alive"; exit 130' INT TERM
: > "$target/engine-ready"
while :; do
  sleep 0.2
  echo tick >> "$target/engine-heartbeat"
done
"#,
    )
    .unwrap();
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();

    let src = TempDir::new().unwrap();
    write_file(src.path(), "a.bin", b"payload");
    let dst = TempDir::new().unwrap();

    // 只把 SIGINT 发给 rcca 本身（`kill`、服务管理、IDE 的停止按钮都是这种投递方式），
    // 而不是终端里的整个前台进程组。
    let mut child = StdCommand::new(&program)
        .arg(src.path())
        .arg(dst.path())
        .arg("--quiet")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let pid_file = dst.path().join("engine.pid");
    let ready_file = dst.path().join("engine-ready");
    let mut engine_pid = None;
    for _ in 0..100 {
        // 等引擎装好信号处理器再发信号，否则脚本会在 trap 生效前被默认动作杀掉。
        if ready_file.exists() {
            if let Ok(text) = fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    engine_pid = Some(pid);
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let engine_pid = engine_pid.expect("the fake engine must start");

    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let status = child.wait().unwrap();
    assert_eq!(
        status.code(),
        Some(130),
        "an interrupted copy exits with 130: {status:?}"
    );

    // 引擎必须已经收到转发的信号、删除存活标记，并被 rcca 回收；
    // 否则中断后它仍会继续写目标。
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !dst.path().join("engine-alive").exists(),
        "the copy engine must not be left running after rcca exits"
    );
    let still_exists = unsafe { libc::kill(engine_pid, 0) } == 0;
    assert!(!still_exists, "the copy engine must be reaped");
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

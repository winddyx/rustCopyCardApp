//! 命令行参数解析。
//!
//! 这里用 clap 的 derive 方式：给结构体派生 `Parser`，每个字段就是一个选项。
//! v5 起 rcca 只有一个用途——把相机卡目录镜像到硬盘目录并双向校验——
//! 因此命令行只保留两个位置参数，所有开关都已移除。
//!
//! 需要注意 clap 的一条隐式规则：字段上的 `///` 文档注释会被 clap 当作
//! `--help` 里该参数的帮助文字，因此保持英文；中文讲解放在普通 `//` 注释里。

// 路径类型统一用 `PathBuf`（拥有所有权的版本），因为解析结果要在整个运行期间保存；
// 相比之下 `&Path` 是借用版本，装不进结构体字段。
use std::path::PathBuf;

// 只引入 `Parser`：它提供 `parse()` / `try_parse_from()`。
use clap::Parser;

/// Camera card mirror tool: built-in serial copy plus bidirectional XXH64 verification.
///
/// 结构体上派生了 `Parser`，由此获得 `Cli::parse()`（失败时打印帮助并退出）
/// 和 `Cli::try_parse_from(...)`（返回 `Result`，给测试用）。
///
/// `#[command(...)]` 里的字段：`name` 是程序名，`version` 取 `Cargo.toml` 的版本号，
/// `about` 是一行简介，`long_about = None` 表示不额外提供长简介，
/// `after_help` 会在 `--help` 末尾追加退出码说明。
#[derive(Debug, Parser)]
#[command(
    name = "rcca",
    version,
    about = "Camera card mirror tool: built-in serial copy plus bidirectional XXH64 verification",
    long_about = None,
    after_help = "Exit codes: 0 success; 1 copy or verify failure; 2 usage error; 3 preflight failure; 130 interrupted."
)]
pub struct Cli {
    // 字段声明顺序就是解析顺序。没有 `#[arg]` 属性的字段成为位置参数，
    // 因此 source 是第一个必填参数、target 是第二个，顺序不能随意调换。
    /// Source directory (card root)
    pub source: PathBuf,
    /// Target directory (created when missing)
    pub target: PathBuf,
}

// `#[cfg(test)]` 表示这个模块只在 `cargo test` 时编译，正式构建里完全不存在，
// 因此测试代码不会增大二进制体积。
#[cfg(test)]
mod tests {
    // 单元测试写在同文件的 `mod tests` 里，能访问父模块的私有条目。
    // `use super::*` 把父模块（也就是本文件）的所有条目引入作用域。

    use super::*;

    // `#[test]` 标记的函数由测试运行器逐个调用；函数无参数、无返回值，
    // 靠 panic 表示失败（`assert!` 系列就是"不成立就 panic"）。
    #[test]
    fn cli_parses_two_positional_args() {
        let cli = Cli::try_parse_from(["rcca", "src", "dst"]).unwrap();
        assert_eq!(cli.source, PathBuf::from("src"));
        assert_eq!(cli.target, PathBuf::from("dst"));
    }

    #[test]
    fn missing_args_are_rejected() {
        // 少一个参数就是用法错误。
        assert!(Cli::try_parse_from(["rcca"]).is_err());
        assert!(Cli::try_parse_from(["rcca", "src"]).is_err());
    }

    #[test]
    fn removed_flags_are_rejected() {
        // v5 移除的开关一律报用法错误，而不是被悄悄忽略。
        for flag in [
            "--keep-source-name",
            "--skip-unreadable",
            "--force",
            "--fail-fast",
            "--quiet",
            "--verbose",
            "--keep-bad",
            "--verify-no-cache",
            "--clean-stale",
            "--color",
            "never",
        ] {
            assert!(
                Cli::try_parse_from(["rcca", "src", "dst", flag]).is_err(),
                "{flag} should no longer be accepted"
            );
        }
    }
}

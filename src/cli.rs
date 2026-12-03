//! 命令行参数解析。
//!
//! 这里用 clap 的 derive 方式：给结构体派生 `Parser`，每个字段就是一个选项，
//! 字段上的 `#[arg(...)]` 属性描述选项的行为。
//!
//! 需要注意 clap 的两条隐式规则，否则容易把注释写错地方：
//!
//! 1. 字段上的 `///` 文档注释会被 clap 当作 `--help` 里该选项的帮助文字；
//! 2. `#[derive(ValueEnum)]` 的枚举变体上，文档注释会变成该选项可取值的说明。
//!
//! 因此下面这些对 clap 可见的文档注释保持英文（改动它们等于改动命令行输出），
//! 中文讲解放在普通 `//` 注释里。clap 不读普通注释，普通注释也不会进入 `--help`。

// 路径类型统一用 `PathBuf`（拥有所有权的版本），因为解析结果要在整个运行期间保存；
// 相比之下 `&Path` 是借用版本，装不进结构体字段。
use std::path::PathBuf;

// 只引入用到的两个 trait：`Parser` 提供 `parse()` / `try_parse_from()`，
// `ValueEnum` 让枚举可以被 `--color` 这样的选项直接解析。
use clap::{Parser, ValueEnum};

/// Colour policy for the live progress line.
///
/// 变体顺序决定 `--color` 帮助里列出的顺序。派生的 trait 各有用途：
/// `Clone`/`Copy` 让这个很小的枚举可以按值复制（`Copy` 要求所有字段都能按位复制，
/// 无形段枚举天然满足）；`PartialEq`/`Eq` 让测试可以直接用 `assert_eq!` 比较；
/// `Debug` 用于测试失败时的打印；`ValueEnum` 则让 clap 负责解析 `--color never`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ColorChoice {
    // 没有任何字段的枚举变体叫"无形段变体"（unit variant），大小为零字节。
    // 每个 `///` 都在 `--help` 里显示为该取值的说明，所以保持英文。
    /// Decide from the environment (NO_COLOR, TERM, TTY)
    Auto,
    /// Always use colour
    Always,
    /// Never use colour
    Never,
}

/// Camera card verification and copy tool: external oc-rsync/rsync engine plus XXH64 verification.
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
    about = "Camera card verification and copy tool: external oc-rsync/rsync engine plus XXH64 verification",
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

    // 每个布尔字段派生出的选项默认关闭；出现即视为 true，不需要跟值。
    // `#[arg(long)]` 把字段名按 kebab-case 转成选项名：keep_source_name 对应
    // `--keep-source-name`（下划线在命令行里写成短横线）。
    /// Keep the source directory name in the target layout (target/<source name>/...)
    #[arg(long)]
    pub keep_source_name: bool,

    /// Skip unreadable source files instead of failing the preflight
    #[arg(long)]
    pub skip_unreadable: bool,

    /// Continue even when the target looks too small
    #[arg(long)]
    pub force: bool,

    /// Abort on the first failure
    #[arg(long)]
    pub fail_fast: bool,

    // `conflicts_with` 让 clap 在同时出现两个互斥选项时报用法错误，
    // 这样互斥规则由解析器保证，业务代码里不需要再判断一次。
    // 两处属性互相指向，任一侧都可以触发冲突检查。
    /// Do not draw the progress line, print the summary only
    #[arg(long, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Keep and print the complete failure list instead of the first few
    #[arg(long, conflicts_with = "quiet")]
    pub verbose: bool,

    /// Keep mismatching target files as .badhash instead of deleting them
    #[arg(long)]
    pub keep_bad: bool,

    /// Bypass the page cache while hashing so hashes come from the device
    #[arg(long)]
    pub verify_no_cache: bool,

    /// Remove leftover temp files from the target before starting
    #[arg(long)]
    pub clean_stale: bool,

    // `value_enum` 声明取值范围来自 `ValueEnum` 的派生实现；
    // `default_value_t = ColorChoice::Auto` 用类型自身的值作默认值。
    /// Colour policy for the progress line (defaults to NO_COLOR, TERM and TTY)
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
    pub color: ColorChoice,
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
    fn cli_parses_defaults() {
        let cli = Cli::try_parse_from(["rcca", "src", "dst"]).unwrap();
        assert_eq!(cli.color, ColorChoice::Auto);
        assert!(!cli.keep_source_name);
        assert!(!cli.skip_unreadable);
        assert!(!cli.fail_fast);
        assert!(!cli.quiet);
        assert!(!cli.verbose);
    }

    #[test]
    fn color_flag_parses() {
        let cli = Cli::try_parse_from(["rcca", "src", "dst", "--color", "never"]).unwrap();
        assert_eq!(cli.color, ColorChoice::Never);
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "--color", "sometimes"]).is_err());
    }

    #[test]
    fn conflicting_flags_rejected() {
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "--quiet", "--verbose"]).is_err());
    }

    #[test]
    fn removed_flags_are_rejected() {
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "-j", "4"]).is_err());
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "--jobs", "2"]).is_err());
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "--chunk", "4M"]).is_err());
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "--serial-io"]).is_err());
        assert!(Cli::try_parse_from(["rcca", "src", "dst", "--no-fsync"]).is_err());
    }
}

//! 解析外部引擎的输出。
//!
//! 引擎按 `--out-format=%i %l %n` 输出每条已处理条目，按 `--progress` 输出传输进度。
//! 两者都写到 stdout，因此这里逐行（同时按 `\n` 与 `\r` 切分）解析：
//!
//! - 条目行：11 列 itemize 标志、源文件长度、名字；用来统计新建、更新与删除。
//! - 进度行：当前文件已完成的字节数；用来驱动界面的实时进度。
//! - 其余行：引擎的提示语或当前文件名；提示语丢弃，文件名留作下一条进度行的标题。
//!
//! 不向 rcca 的 stderr 转发引擎自己的输出，进度行始终只有 rcca 画的那一行。

use std::path::Path;

use super::{CopyStats, Observers};

/// 引擎输出解析器。
#[derive(Debug, Default)]
pub struct Parser {
    stats: CopyStats,
    /// 当前文件上一条进度行报告的字节数，用于把绝对计数换算成增量。
    last_progress: u64,
    /// 当前正在传输的文件名，已经通过 `on_file` 上报过。
    current_name: Option<String>,
    /// 引擎刚打印、还没等到进度行的文件名。
    pending_name: Option<String>,
}

impl Parser {
    /// 构造一个空的解析器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 解析一行输出，并把进度事件转发给 `observers`。
    pub fn feed(&mut self, line: &str, observers: &Observers) {
        if line.is_empty() {
            return;
        }
        if let Some(item) = Itemized::parse(line) {
            self.handle_itemized(item, observers);
            return;
        }
        if let Some(bytes) = parse_progress_bytes(line) {
            self.handle_progress(bytes, observers);
            return;
        }
        if !is_engine_chatter(line) {
            // 引擎在进度行之前单独打印文件名。名字可能含空格，所以整行都保留。
            self.pending_name = Some(line.to_string());
            self.current_name = None;
            self.last_progress = 0;
        }
    }

    /// 取出累计的统计结果。
    pub fn finish(self) -> CopyStats {
        self.stats
    }

    fn handle_itemized(&mut self, item: Itemized<'_>, observers: &Observers) {
        if item.flags.starts_with("*deleting") {
            self.stats.files_deleted += 1;
            return;
        }

        let first = item.flags.as_bytes()[0];
        let kind = item.flags.as_bytes()[1];
        // itemize 的新建标志是 9 个 `+`；目录与符号链接也走同一个判断。
        let created = item.flags.as_bytes()[2..].iter().all(|b| *b == b'+');
        if created {
            self.stats.files_created += 1;
        }

        // 只有常规文件才计入传输；`.` 开头表示仅元数据变化，没有搬运内容。
        let is_regular = kind == b'f';
        let moved = matches!(first, b'>' | b'<' | b'c' | b'h');
        if is_regular && moved {
            if !created {
                self.stats.files_updated += 1;
            }
            self.stats.bytes_transferred += item.size;
            (observers.on_file)(Path::new(item.name));
            // 字节数由进度行增量累加；这里只登记“完成了一个常规文件”。
            (observers.on_bytes)(0, true);
        }
    }

    fn handle_progress(&mut self, bytes: u64, observers: &Observers) {
        if self.current_name.is_none() {
            // 没有文件名时仍要统计字节，只是不报空标题。
            let name = self.pending_name.take().unwrap_or_default();
            if !name.is_empty() {
                (observers.on_file)(Path::new(&name));
            }
            self.current_name = Some(name);
            self.last_progress = 0;
        }

        // 进度行的计数是当前文件的绝对字节数；变小说明换了一个文件，此时从 0 起算。
        let delta = if bytes >= self.last_progress {
            bytes - self.last_progress
        } else {
            bytes
        };
        if delta > 0 {
            (observers.on_bytes)(delta, false);
        }
        self.last_progress = bytes;
    }
}

/// 一条 `--out-format=%i %l %n` 条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Itemized<'a> {
    /// 11 列 itemize 标志，例如 `>f+++++++++` 或 `*deleting  `。
    flags: &'a str,
    /// `%l`：源条目的字节数，目录为目录项大小。
    size: u64,
    /// `%n`：相对传输根的名字。
    name: &'a str,
}

impl<'a> Itemized<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        // 11 列标志 + 一个空格 + 长度 + 一个空格 + 名字。
        if line.len() < 14 || line.as_bytes().get(11) != Some(&b' ') {
            return None;
        }
        let flags = line.get(..11)?;
        let first = *flags.as_bytes().first()?;
        let kind = *flags.as_bytes().get(1)?;
        if !matches!(first, b'<' | b'>' | b'c' | b'h' | b'.' | b'*') {
            return None;
        }
        if !matches!(kind, b'f' | b'd' | b'L' | b'D' | b'S') {
            return None;
        }
        let rest = line.get(12..)?;
        let (size, name) = rest.split_once(' ')?;
        if name.is_empty() {
            return None;
        }
        Some(Self {
            flags,
            size: size.parse().ok()?,
            name,
        })
    }
}

/// 从 `--progress` 行里取出当前文件的绝对字节数。
///
/// 兼容两种常见形态：`      8,388,608 100% ...`（oc-rsync）与
/// `         32,768B   0% ...`（rsync 3.x 的千位分隔与单位后缀）。
fn parse_progress_bytes(line: &str) -> Option<u64> {
    let trimmed = line.trim_start();
    let number_end = trimmed.find(char::is_whitespace)?;
    let number = &trimmed[..number_end];
    let rest = trimmed[number_end..].trim_start();
    let percent_end = rest.find('%')?;
    // 百分比最多三位数；再长就说明这行不是进度行。
    if percent_end == 0 || percent_end > 3 {
        return None;
    }
    let percent = &rest[..percent_end];
    if !percent.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    parse_byte_count(number)
}

/// 解析带千位分隔与可选单位的字节数。
fn parse_byte_count(token: &str) -> Option<u64> {
    let digits_end = token
        .find(|c: char| !(c.is_ascii_digit() || c == ','))
        .unwrap_or(token.len());
    let digits = &token[..digits_end];
    if digits.is_empty() {
        return None;
    }
    let value: u64 = digits.replace(',', "").parse().ok()?;
    let suffix = token[digits_end..].to_ascii_lowercase();
    let multiplier = match suffix.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };
    value.checked_mul(multiplier)
}

/// 引擎的提示语，不是文件名。
fn is_engine_chatter(line: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "sending incremental file list",
        "building file list",
        "created directory ",
        "deleting ",
        "sent ",
        "total size",
        "total:",
        "speedup is",
        "Number of ",
        "Literal data",
        "Matched data",
        "File list size",
        "File list generation",
        "File list transfer",
        "Total bytes sent",
        "Total bytes received",
    ];
    line.ends_with("files to consider") || PREFIXES.iter().any(|prefix| line.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct Seen {
        files: Arc<Mutex<Vec<String>>>,
        bytes: Arc<AtomicU64>,
        transferred: Arc<AtomicU64>,
    }

    fn observers(seen: &Seen) -> Observers {
        let files = Arc::clone(&seen.files);
        let bytes = Arc::clone(&seen.bytes);
        let transferred = Arc::clone(&seen.transferred);
        Observers {
            on_file: Box::new(move |path| {
                files.lock().unwrap().push(path.display().to_string());
            }),
            on_bytes: Box::new(move |n, done| {
                bytes.fetch_add(n, Ordering::Relaxed);
                if done {
                    transferred.fetch_add(1, Ordering::Relaxed);
                }
            }),
        }
    }

    #[test]
    fn counts_created_updated_and_deleted_entries() {
        let seen = Seen::default();
        let obs = observers(&seen);
        let mut parser = Parser::new();

        parser.feed("*deleting   0 stale.bin", &obs);
        parser.feed("cd+++++++++ 96 sub/", &obs);
        parser.feed(">f+++++++++ 3 sub/a.bin", &obs);
        parser.feed(">f.s....... 4 sub/a.bin", &obs);
        parser.feed("cL+++++++++ 7 link", &obs);
        parser.feed(".f..t...... 5 same.bin", &obs);

        let stats = parser.finish();
        assert_eq!(stats.files_deleted, 1);
        // 一个目录、一个常规文件、一个符号链接。
        assert_eq!(stats.files_created, 3);
        assert_eq!(stats.files_updated, 1);
        // 只有两次常规文件内容传输计入字节。
        assert_eq!(stats.bytes_transferred, 3 + 4);
        assert_eq!(seen.transferred.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn progress_is_reported_as_increments() {
        let seen = Seen::default();
        let obs = observers(&seen);
        let mut parser = Parser::new();

        parser.feed("a/MOV_0001.MP4", &obs);
        parser.feed("         32,768B   0%       0B/s    0:00:00", &obs);
        parser.feed("      8,388,608B  50%       0B/s    0:00:01", &obs);
        parser.feed("      8,388,608B 100%       0B/s    0:00:02", &obs);
        parser.feed(">f+++++++++ 8388608 a/MOV_0001.MP4", &obs);

        assert_eq!(seen.bytes.load(Ordering::Relaxed), 8_388_608);
        assert_eq!(
            seen.files.lock().unwrap().as_slice(),
            ["a/MOV_0001.MP4", "a/MOV_0001.MP4"]
        );
        assert_eq!(parser.finish().bytes_transferred, 8_388_608);
    }

    #[test]
    fn a_new_file_restarts_the_progress_baseline() {
        let seen = Seen::default();
        let obs = observers(&seen);
        let mut parser = Parser::new();

        parser.feed("first.bin", &obs);
        parser.feed("  4,096 100% 1MB/s 0:00:00", &obs);
        parser.feed("second.bin", &obs);
        parser.feed("  1,024  50% 1MB/s 0:00:00", &obs);

        assert_eq!(seen.bytes.load(Ordering::Relaxed), 4_096 + 1_024);
    }

    #[test]
    fn engine_chatter_is_not_mistaken_for_a_file_name() {
        let seen = Seen::default();
        let obs = observers(&seen);
        let mut parser = Parser::new();

        for line in [
            "sending incremental file list",
            "building file list ...",
            "4 files to consider",
            "created directory /tmp/out",
            "sent 6 bytes  received 0 bytes  11.98 bytes/sec",
            "total size is 6  speedup is 1.00",
        ] {
            parser.feed(line, &obs);
        }
        parser.feed("         32,768B   0%       0B/s    0:00:00", &obs);
        assert!(seen.files.lock().unwrap().is_empty());
    }

    #[test]
    fn byte_counts_accept_units_and_separators() {
        assert_eq!(parse_byte_count("8,388,608"), Some(8_388_608));
        assert_eq!(parse_byte_count("32,768B"), Some(32_768));
        assert_eq!(parse_byte_count("1.5M"), None);
        assert_eq!(
            parse_progress_bytes("      8,388,608 100% 1MB/s"),
            Some(8_388_608)
        );
        assert_eq!(parse_progress_bytes("  0 files..."), None);
    }
}

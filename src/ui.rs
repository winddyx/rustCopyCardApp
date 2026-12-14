//! 运行期间绘制的那一行进度：阶段、整体百分比、已完成/总量字节和文件计数。
//!
//! 没有进度条、没有速度、没有剩余时间估计。这一行在 stderr 上原地重绘。
//! 当 stderr 不是终端时完全不绘制，此时 stdout 只有结果汇总。

// 绘制工作放在独立线程里定时进行，业务线程只负责更新几个原子变量。
// 这样复制和校验的热路径上不必做任何 IO，也不会被终端写入速度拖慢。

// `IsTerminal` 提供 `is_terminal()`；`Write` 让 `write!` 能写入 stderr 句柄。
use std::io::{self, IsTerminal, Write};
// 三个原子整数类型分别承载阶段码、总字节和已扫描数；`Ordering` 是内存序。
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
// `Arc` 让同一个原子变量能被业务线程与绘制线程共享。
use std::sync::Arc;
// 绘制线程的句柄，用于在收尾时 join。
use std::thread::JoinHandle;
// 绘制线程的刷新间隔用 `Duration` 表示。
use std::time::Duration;

// 按"显示宽度"而不是字符个数计算列宽，中日韩等全角字符算两列。
// 字符串整体用 `UnicodeWidthStr`，单个字符用 `UnicodeWidthChar`（避免为每个字符分配临时字符串）。
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// 统计状态与单位表来自 stats 模块，保证进度行与汇总使用同一套单位。
use crate::stats::{Stats, BYTE_UNITS};

/// 标签列显示的阶段。
///
/// 派生 `Copy` 让这个枚举可以按值传来传去，`PartialEq`/`Eq` 让 `phase == Phase::Scan`
/// 这样的比较成立；没有载荷的枚举实现这些 trait 成本为零。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    // 扫描源目录：此时还不知道总字节数，只显示文件数。
    Scan,
    // 复制：进度的一半。
    Copy,
    // 校验：另外一半。
    Verify,
}

// 阶段与显示文本、存储编码之间的转换。
impl Phase {
    /// 返回 `&'static str`：标签来自字符串字面量，无需分配内存。
    pub fn label(self) -> &'static str {
        // 这里 `self` 是按值接收，因为 `Phase` 实现了 `Copy`。
        match self {
            Phase::Scan => "SCAN",
            Phase::Copy => "COPY",
            // 三个标签都补齐到 6 列宽（`VERIFY` 本身就是 6 个字符）。
            Phase::Verify => "VERIFY",
        }
    }

    /// 编码成 `u8`，因为原子类型里只有 `AtomicU8` 能装下它（跨线程共享的字段）。
    fn code(self) -> u8 {
        match self {
            Phase::Scan => 0,
            Phase::Copy => 1,
            Phase::Verify => 2,
        }
    }

    /// 由编码还原阶段。`_` 分支兜住所有未知值，默认回到 `Scan`。
    fn from_code(code: u8) -> Self {
        match code {
            1 => Phase::Copy,
            2 => Phase::Verify,
            _ => Phase::Scan,
        }
    }
}

/// 标签列宽度：`VERIFY` 最长，固定成 6 列后文件列的位置才不会跳动。
const LABEL_W: usize = 6;
/// 百分比列宽度，含 `%`。
const PCT_W: usize = 4;
/// 固定列之间的空隙。
const GAP: usize = 2;

/// 这一行的绘制方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    // 只有一个开关：是否输出颜色转义序列。
    pub color: bool,
}

impl Style {
    /// 纯文本样式，测试与管道输出使用。
    pub const PLAIN: Self = Self { color: false };
}

/// 变暗的 SGR 参数。ANSI 转义 `\x1b[2m ... \x1b[0m` 表示"暗色显示、随后复位"。
const SGR_DIM: &str = "2";

/// 写入侧：只更新几个数字，真正绘制交给定时线程。
///
/// 内部字段用 `Arc`（原子引用计数指针）包裹，才能被绘制线程和业务线程同时持有。
/// 这个结构体本身可以克隆，克隆只是把 `Arc` 的引用计数加一，代价很小。
#[derive(Clone)]
pub struct LiveHandle {
    // 当前阶段，存 `u8` 编码。
    phase: Arc<AtomicU8>,
    // 源文件总字节数，扫描结束后写入一次。
    total: Arc<AtomicU64>,
    // 扫描阶段已发现的文件数。
    scanned: Arc<AtomicUsize>,
    // 清单里的常规文件总数，扫描结束后写入一次。
    files: Arc<AtomicUsize>,
}

// 业务线程通过这三个 setter 更新状态，全部是 `Relaxed`：
// 进度显示对时序没有要求，读到一个稍旧的值无妨。
impl LiveHandle {
    /// 扫描阶段目前已看到的文件数。
    pub fn set_scanned(&self, files: usize) {
        self.scanned.store(files, Ordering::Relaxed);
    }

    /// 源文件总字节数。百分比的分母是它的两倍，字节列的分母就是它本身。
    /// 扫描结束后调用一次。
    pub fn set_total(&self, bytes: u64) {
        self.total.store(bytes, Ordering::Relaxed);
    }

    /// 清单里的常规文件总数，扫描结束后调用一次。
    pub fn set_files(&self, files: usize) {
        self.files.store(files, Ordering::Relaxed);
    }

    /// 切换阶段。文件进度来自 `Stats`，所以不用在这里重复设置。
    pub fn set_phase(&self, phase: Phase) {
        // 先转成 `u8` 编码再存入原子变量。
        self.phase.store(phase.code(), Ordering::Relaxed);
    }
}

/// 绘制侧：它运行期间是 stderr 上唯一的写入者。
///
/// 持有停止标志和绘制线程的句柄。句柄用 `Option<JoinHandle<()>>` 包装，
/// 是为了让 `finish` 能通过 `take()` 把线程"取走"并只 join 一次：
/// `finish` 可能被显式调用，也可能由 `Drop` 调用，重复 join 会出错。
pub struct Live {
    // 置为 true 后绘制线程在下一轮循环退出。
    stop: Arc<AtomicBool>,
    // `None` 表示从未启动过线程，或已经被 `finish` 取走。
    handle: Option<JoinHandle<()>>,
}

impl Live {
    /// 当 `enabled` 为假（stderr 不是终端）时不绘制，也不启动线程。
    ///
    /// 返回一个二元组：`Live` 负责停止与清理，`LiveHandle` 交给业务代码更新数值。
    pub fn start(stats: Arc<Stats>, enabled: bool, style: Style) -> (Self, LiveHandle) {
        // 初始状态：阶段是扫描，总数与已扫描数都是 0。
        let state = LiveHandle {
            phase: Arc::new(AtomicU8::new(Phase::Scan.code())),
            total: Arc::new(AtomicU64::new(0)),
            scanned: Arc::new(AtomicUsize::new(0)),
            files: Arc::new(AtomicUsize::new(0)),
        };
        // 停止标志先建成 `Arc`，稍后克隆一份给线程。
        let stop = Arc::new(AtomicBool::new(false));
        let handle = if enabled {
            // 线程闭包必须满足 `'static`：它可能比当前栈帧活得更久，
            // 因此不能借用局部变量。做法是先把需要的 `Arc` 克隆进闭包，
            // 由闭包自己持有一份引用计数。`move` 关键字正是让闭包夺取这些变量。
            let stop_flag = Arc::clone(&stop);
            let ticker_state = state.clone();
            // `spawn` 返回 `JoinHandle`，线程立刻开始运行闭包体。
            Some(std::thread::spawn(move || {
                // `drawn` 记录是否画过内容，退出时只在画过的情况下才清除这一行。
                let mut drawn = false;
                // 缓存上一帧的文本，内容没变就不重写，减少终端闪烁和 IO。
                let mut last = String::new();
                loop {
                    // 取不到终端宽度时按 80 列处理；`unwrap_or` 让 `Option` 变成具体值。
                    // 每轮都重新取，用户在运行中调整窗口大小时能跟上。
                    let width = terminal_width().unwrap_or(80);
                    // `render` 是纯函数：同样的输入必然得到同样的行，便于测试。
                    let line = render(&ticker_state, &stats, width, style);
                    // 只有内容变化才写终端，静止时不做无意义的写入。
                    if line != last {
                        // 锁住 stderr 拿到一个可写句柄；`\r` 回到行首，`\x1b[2K` 清除整行。
                        let mut out = io::stderr().lock();
                        let _ = write!(out, "\r\x1b[2K{line}");
                        // 终端写入通常是行缓冲，必须显式 flush 才能立刻看到。
                        let _ = out.flush();
                        drawn = true;
                        // 移动语义：`line` 的所有权交给 `last`，下一轮重新构造新的行。
                        last = line;
                    }
                    // 收到停止信号就退出循环，不再刷新。
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    // 每 100 毫秒刷新一次；比起事件驱动，这样实现最简单，也不会忙等。
                    std::thread::sleep(Duration::from_millis(100));
                }
                if drawn {
                    // 收尾时把这一行清空，避免和随后打印的汇总混在一起。
                    let mut out = io::stderr().lock();
                    let _ = write!(out, "\r\x1b[2K");
                    let _ = out.flush();
                }
            }))
        } else {
            // 不需要绘制：不启动线程，句柄保持 `None`。
            None
        };
        // 返回绘制侧与写入侧，两者共享同一批原子变量。
        (Self { stop, handle }, state)
    }

    /// 在进度行存活期间向 stderr 输出一条独立提示：先清空当前原地进度行再换行写入，
    /// 避免提示文本与未换行的进度行交错。
    pub fn println(&self, message: &str) {
        let mut out = io::stderr().lock();
        if self.handle.is_some() {
            let _ = write!(out, "\r\x1b[2K");
        }
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }

    /// 停止刷新并在打印汇总之前清除这一行。
    pub fn finish(&mut self) {
        // 先置停止标志，让线程在下一轮检查时退出。
        self.stop.store(true, Ordering::Relaxed);
        // `take()` 把 `Option` 里的句柄取出，原位置变成 `None`，因此重复调用不会重复 join。
        // `join()` 返回 `Result`：线程 panic 时是 `Err`，这里忽略即可。
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 实现 `Drop` 让清理自动发生（RAII）：即使调用方忘了写 `finish()`，
/// 离开作用域时也会停止线程，不会留下 100 毫秒周期的空转线程。
///
/// 注意 `Drop` 里的 `finish` 需要 `&mut self`，而 `drop(&mut self)` 正好提供它。
impl Drop for Live {
    fn drop(&mut self) {
        self.finish();
    }
}

/// 到目前为止已完成的字节数：复制阶段处理的字节，加上已校验覆盖的字节
/// （校验时两侧都要读，所以计数要减半）。这是百分比用的累计量，会一直增长到
/// 源总字节数的两倍；字节列不用它，见 `phase_bytes`。
pub fn done_bytes(stats: &Stats) -> u64 {
    // 两处 `load` 都是 `Relaxed`：这里只需要"大致当前"的数值。
    stats.copied_bytes.load(Ordering::Relaxed) + stats.hashed_bytes.load(Ordering::Relaxed) / 2
}

/// 当前阶段自己已处理的源字节数，字节列的分子。
///
/// 复制阶段是已复制的字节，校验阶段是已校验覆盖的字节（两侧都读，所以减半），
/// 因此校验一开始分子重新从 0 起算。字节列只表达一个阶段的工作量，
/// 分母始终是源总字节数，不出现两倍的合计。
pub fn phase_bytes(phase: Phase, stats: &Stats) -> u64 {
    match phase {
        Phase::Verify => stats.hashed_bytes.load(Ordering::Relaxed) / 2,
        // 扫描阶段还没有自己的字节计数，不该借用复制阶段的数字。
        Phase::Scan => 0,
        Phase::Copy => stats.copied_bytes.load(Ordering::Relaxed),
    }
}

/// 把当前状态渲染成一整行文本。这个函数是纯函数，便于单元测试。
fn render(state: &LiveHandle, stats: &Stats, width: usize, style: Style) -> String {
    // 读阶段码并还原成枚举，再取出标签并补到固定宽度。
    let phase = Phase::from_code(state.phase.load(Ordering::Relaxed));
    // `paint` 在需要颜色时给标签加上 SGR 序列；纯文本样式下原样返回。
    let label = paint(&pad_label(phase.label()), SGR_DIM, style);
    if phase == Phase::Scan {
        // 扫描阶段还不知道总字节数，因此只显示文件数，也没有百分比可言。
        let scanned = state.scanned.load(Ordering::Relaxed);
        // 与其他阶段同一契约：按终端宽度截断，窄终端上也不超宽换行，
        // 保住"单行原地重绘"。宽度足够时 `truncate_end` 原样返回。
        return truncate_end(&format!("{label} {scanned} files"), width);
    }

    // 总字节数在扫描结束时写入；两倍作为百分比的整个运行分母。
    let total = state.total.load(Ordering::Relaxed);
    // 百分比的分母是总字节数的两倍（复制一半、校验一半）；`saturating_mul` 溢出时饱和到最大值而不是 panic。
    let denom = total.saturating_mul(2);
    // 完成的字节不能超过分母，否则百分比会出现大于 100 的怪值。
    let done = done_bytes(stats).min(denom);
    // 分母为 0（源里全是 0 字节文件）时百分比没有定义，用短横线占住这一列，
    // 既不谎报 100%，也不会让后面的列左右跳动。
    let pct = match done.saturating_mul(100).checked_div(denom) {
        // `{:>3}` 表示右对齐、最少三位，这样 5% 和 95% 的百分号仍然对齐。
        Some(percent) => format!("{percent:>3}%"),
        // 宽度与 `{:>3}%` 一致（3 位数字 + `%`）。
        None => format!("{:>PCT_W$}", "-"),
    };
    // 字节列只显示当前阶段自己的工作量，分母是源总字节数本身：显示两倍的合计
    // 会让人以为要处理的数据量比实际大一倍。分子同样夹到总量，避免越界。
    let bytes = bytes_columns(phase_bytes(phase, stats).min(total), total);
    // 文件列显示“已完成/总数”：复制阶段只算真正搬运的常规文件，
    // 校验阶段按处理完的文件计数（通过、失败与缺失都算处理过）。
    let total_files = state.files.load(Ordering::Relaxed);
    let done_files = match phase {
        Phase::Copy => stats.copied_files.load(Ordering::Relaxed),
        Phase::Verify => stats.verified_files.load(Ordering::Relaxed),
        Phase::Scan => 0,
    }
    .min(total_files);
    let files = format!("{done_files}/{total_files}");

    // 依次尝试三种布局：完整、省略文件计数、只留百分比。
    // `fixed` 是除文件计数之外所有列的宽度之和。
    let fixed = LABEL_W + 1 + PCT_W + GAP + bytes.width() + GAP;
    if width >= fixed + files.width() {
        // 空间够放文件计数：超过部分不再显示其他内容。
        format!("{label} {pct}{}{bytes}  {files}", " ".repeat(GAP))
    } else if width >= fixed {
        // 放不下文件计数时去掉它，并去掉行尾多余的空格。
        format!("{label} {pct}{}{bytes}", " ".repeat(GAP))
            .trim_end()
            .to_string()
    } else if width >= LABEL_W + 1 + PCT_W {
        // 再窄就连字节列都放不下，只保留标签与百分比。
        format!("{label} {pct}")
    } else {
        // 终端窄到连标签都放不下时，直接按列宽截断。
        truncate_end(&format!("{label} {pct}"), width)
    }
}

/// 分子和分母使用同一个单位，这样重绘时数字不会左右跳动。
///
/// `format!` 里的 `{num:>width$}` 用命名参数 `width` 作为最小宽度，
/// 这是运行时才知道宽度时的写法（`{:>8}` 只能写死常量）。
fn bytes_columns(done: u64, denom: u64) -> String {
    // 单位只由分母决定，分子沿用同一个单位。
    let index = unit_index(denom);
    let unit = BYTE_UNITS[index];
    // 分母决定宽度，分子按同样的宽度右对齐。
    let den = format_value(denom, index);
    let num = format_value(done.min(denom), index);
    // `width = den.width()` 是命名参数，供上面 `>width$` 使用。
    format!("{num:>width$}/{den} {unit}", width = den.width())
}

/// 挑单位的分档规则与 `human_bytes` 一致，保证这一行和汇总里的单位相同。
fn unit_index(bytes: u64) -> usize {
    let mut value = bytes as f64;
    let mut index = 0;
    // 超过 1024 就换下一级单位；`index + 1 < len` 防止越界。
    while value >= 1024.0 && index + 1 < BYTE_UNITS.len() {
        value /= 1024.0;
        index += 1;
    }
    index
}

/// 按单位下标格式化数值：字节本身是整数，更大的单位保留一位小数。
fn format_value(bytes: u64, index: usize) -> String {
    if index == 0 {
        // 单位是 B 时直接用整数，避免出现 "512.0"。
        bytes.to_string()
    } else {
        // `1024f64.powi(index as i32)` 计算 1024 的 index 次方；
        // `as i32` 是显式转换，`powi` 的指数要求是有符号整数。
        format!("{:.1}", bytes as f64 / 1024f64.powi(index as i32))
    }
}

/// 把标签补齐到 `LABEL_W` 列。
///
/// `{label:<LABEL_W$}` 里的 `LABEL_W$` 表示"宽度取名为 LABEL_W 的常量或变量"，
/// 这样宽度只在常量定义处维护一次。
fn pad_label(label: &str) -> String {
    format!("{label:<LABEL_W$}")
}

/// 给文本加上 SGR 颜色，返回普通 `String`。
fn paint(text: &str, code: &str, style: Style) -> String {
    if !style.color || text.trim().is_empty() {
        // 不需要着色，或者内容全是空白（没有可着色的字符）。
        return text.to_string();
    }
    // 尾部的空格不能被转义序列包住，否则某些终端会把宽度算错，
    // 所以先切出有效内容，再单独把填充拼回末尾。
    let trimmed = text.trim_end();
    // 用有效内容的长度切出尾部填充：这里的字节偏移恰好落在填充的起点。
    let padding = &text[trimmed.len()..];
    // `\x1b[{code}m` 开始着色，`\x1b[0m` 复位；填充留在复位之后。
    format!("\x1b[{code}m{trimmed}\x1b[0m{padding}")
}

/// 从尾部截断，保留开头。
fn truncate_end(s: &str, max_width: usize) -> String {
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width <= 1 {
        // 只有一列时只能放下省略号本身。
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    // 正向收集，直到再加一个字符就会超出 `max_width - 1`（留位给省略号）。
    for ch in s.chars() {
        // 单字符宽度按 `UnicodeWidthChar` 取，不分配临时字符串。
        let w = ch.width().unwrap_or(0);
        if used + w > max_width - 1 {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

/// 当前终端的列数。
///
/// `terminal_size()` 返回 `Option<(Width, Height)>`，这里用 `map` 取出宽度并转成 `usize`。
fn terminal_width() -> Option<usize> {
    // `|(w, _)|` 解构元组，忽略高度；`w.0` 取出 `Width` 内部的 `u16`。
    terminal_size::terminal_size().map(|(w, _)| w.0 as usize)
}

/// 判断是否需要绘制：stderr 是终端，并且终端能解释转义序列。
///
/// `IsTerminal` 是标准库的 trait，`is_terminal()` 用来区分交互终端与重定向、
/// 管道的情况；重定向时不绘制，日志文件里就不会留下转义序列。
pub fn interactive() -> bool {
    // 两个条件缺一不可：重定向时不画，终端不支持 ANSI 时也不画。
    io::stderr().is_terminal() && ansi_supported()
}

/// Windows 控制台必须显式打开 ANSI 转义序列处理，其他平台恒为真。
///
/// 进度行靠 `\r`、`\x1b[2K` 和颜色序列原地重绘，这些序列只有在终端开启
/// `ENABLE_VIRTUAL_TERMINAL_PROCESSING` 时才会被解释。Windows Terminal 默认开启，
/// 老的 conhost 默认关闭，此时序列会原样打印成 `←[2m` 一类的乱码。这里尝试打开它，
/// 打不开就当作"这个终端不能绘制"，退回到只打印汇总（与 stderr 被重定向时一致），
/// 而不是把转义序列写进用户的眼睛。
///
/// 只声明用到的三个函数，不为此引入 `windows-sys` 依赖。
#[cfg(windows)]
fn ansi_supported() -> bool {
    // 手写声明：链接 kernel32，用 `link_name` 保留原名，避免非 snake_case 的警告。
    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "GetStdHandle"]
        fn get_std_handle(which: u32) -> isize;
        #[link_name = "GetConsoleMode"]
        fn get_console_mode(handle: isize, mode: *mut u32) -> i32;
        #[link_name = "SetConsoleMode"]
        fn set_console_mode(handle: isize, mode: u32) -> i32;
    }
    // `STD_ERROR_HANDLE` 是 -12，按无符号位模式写成常量；`INVALID_HANDLE_VALUE` 是 -1。
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const INVALID_HANDLE_VALUE: isize = -1;
    // `ENABLE_VIRTUAL_TERMINAL_PROCESSING` 让控制台解释 ANSI 转义序列。
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    // 安全性：三个函数只接收句柄与整数/指针参数，`mode` 指向本栈帧里可写的 `u32`，
    // 失败时返回 0，没有需要释放的资源。
    unsafe {
        let handle = get_std_handle(STD_ERROR_HANDLE);
        // 句柄 0 与 -1 都不是可用的控制台句柄（例如 stderr 被重定向到文件）。
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode: u32 = 0;
        if get_console_mode(handle, &mut mode) == 0 {
            return false;
        }
        // 已经开启就直接返回成功，不必重复设置。
        if mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0 {
            return true;
        }
        // 设置失败说明这个控制台不支持（例如被重定向到 ConPTY 之外的设备）。
        set_console_mode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

/// 非 Windows 平台的终端一律支持 ANSI 转义序列。
#[cfg(not(windows))]
fn ansi_supported() -> bool {
    true
}

/// 颜色策略：看 NO_COLOR、TERM=dumb 和 stderr 是否为终端。
pub fn color_enabled() -> bool {
    // `var_os` 不要求值必须是 UTF-8，只要变量存在就算设置了 NO_COLOR。
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    // `as_deref()` 把 `Result<String, _>` 变成 `Result<&str, _>`，
    // 这样 `matches!` 就能和字符串字面量比较，不必分配新的 `String`。
    if matches!(std::env::var("TERM").as_deref(), Ok("dumb")) {
        return false;
    }
    // 最后看 stderr 是不是终端：重定向时不着色。
    io::stderr().is_terminal()
}

// 测试模块只在 `cargo test` 时编译。
#[cfg(test)]
mod tests {
    use super::*;

    /// 直接构造一个绘制状态，绕开 `start`，测试里就不需要真的启动线程。
    fn view(phase: Phase, total: u64) -> LiveHandle {
        // 字段是私有的，但测试模块在本文件内，可以直接构造。
        LiveHandle {
            phase: Arc::new(AtomicU8::new(phase.code())),
            total: Arc::new(AtomicU64::new(total)),
            scanned: Arc::new(AtomicUsize::new(0)),
            files: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[test]
    fn scan_phase_counts_files() {
        let handle = view(Phase::Scan, 0);
        // 扫描阶段只关心文件数。
        handle.set_scanned(128);
        let line = render(&handle, &Stats::new(), 80, Style::PLAIN);
        // 标签补到 6 列后再跟一个空格，所以 "SCAN" 后面是三个空格。
        assert_eq!(line, "SCAN   128 files");
    }

    #[test]
    fn scan_phase_fits_narrow_terminals() {
        let handle = view(Phase::Scan, 0);
        handle.set_scanned(123456);
        // 扫描行与其他阶段同一契约：任何终端宽度下都不能超宽（单行原地重绘）。
        // 覆盖到 1 列：`truncate_end` 在极窄时退化为省略号。
        for width in [1usize, 2, 3, 5, 10, 16, 20, 40, 120] {
            let line = render(&handle, &Stats::new(), width, Style::PLAIN);
            assert!(line.width() <= width, "too wide at {width}: {line}");
        }
    }

    #[test]
    fn line_shows_percent_bytes_and_file_count() {
        let stats = Stats::new();
        // 直接写原子计数，模拟"复制阶段已经处理完全部源字节"；3 GiB 正好显示成 3.0。
        let three_gib = 3 * 1024 * 1024 * 1024;
        stats.copied_bytes.store(three_gib, Ordering::Relaxed);
        stats.copied_files.store(12, Ordering::Relaxed);
        let handle = view(Phase::Copy, three_gib);
        handle.set_files(1900);
        let line = render(&handle, &stats, 100, Style::PLAIN);
        assert!(line.starts_with("COPY  "), "{line}");
        // 复制完成等于整体进度的一半。
        assert!(line.contains("50%"), "the copy half is 50%: {line}");
        // 字节列的分母是源总字节数本身，不是百分比用的两倍。
        assert!(line.contains("3.0/3.0 GiB"), "{line}");
        assert!(!line.contains("6.0"), "no doubled byte column: {line}");
        // 文件列是“已完成/总数”，不再显示文件名。
        assert!(line.ends_with("12/1900"), "{line}");
        assert!(!line.contains("MOV"), "no file name: {line}");
        // 任何情况下都不能超出终端宽度。
        assert!(line.width() <= 100, "{line}");
    }

    #[test]
    fn verify_restarts_the_byte_column_and_counts_checked_files() {
        let stats = Stats::new();
        // 复制已完成，校验刚刚开始：百分比已在一半，字节列重新从 0 起算。
        let three_gib = 3 * 1024 * 1024 * 1024;
        stats.copied_bytes.store(three_gib, Ordering::Relaxed);
        stats.copied_files.store(1900, Ordering::Relaxed);
        let handle = view(Phase::Verify, three_gib);
        handle.set_files(1900);
        let line = render(&handle, &stats, 100, Style::PLAIN);
        assert!(line.starts_with("VERIFY"), "{line}");
        assert!(line.contains("50%"), "{line}");
        assert!(line.contains("0.0/3.0 GiB"), "{line}");
        assert!(line.ends_with("0/1900"), "{line}");
        // 校验覆盖了 1 GiB 后，字节列跟着增长，文件计数也增长。
        stats
            .hashed_bytes
            .store(2 * 1024 * 1024 * 1024, Ordering::Relaxed);
        stats.verified_files.store(777, Ordering::Relaxed);
        let line = render(&handle, &stats, 100, Style::PLAIN);
        assert!(line.contains("1.0/3.0 GiB"), "{line}");
        assert!(line.ends_with("777/1900"), "{line}");
    }

    #[test]
    fn each_phase_reports_only_its_own_bytes() {
        let stats = Stats::new();
        stats.copied_bytes.store(4_096, Ordering::Relaxed);
        // 校验两侧都读，合计 12 KiB，减半后是 6 KiB。
        stats.hashed_bytes.store(12_288, Ordering::Relaxed);
        // 扫描阶段没有自己的字节计数，不能借用复制阶段的数字。
        assert_eq!(phase_bytes(Phase::Scan, &stats), 0);
        // 两个画字节列的阶段各报各的，互不包含。
        assert_eq!(phase_bytes(Phase::Copy, &stats), 4_096);
        assert_eq!(phase_bytes(Phase::Verify, &stats), 6_144);
    }

    #[test]
    fn verify_counts_both_reads_as_one_pass() {
        let stats = Stats::new();
        stats.copied_bytes.store(1000, Ordering::Relaxed);
        // 源和目标各读 2000 字节，合计 4000，减半后只算 2000。
        stats.hashed_bytes.store(4000, Ordering::Relaxed);
        // 1000（复制）+ 4000/2（校验）= 3000。
        assert_eq!(done_bytes(&stats), 3000);
    }

    #[test]
    fn complete_run_reaches_one_hundred_percent() {
        let stats = Stats::new();
        // 复制 5 KiB，校验两侧合计 10 KiB，恰好等于分母的两倍。
        stats.copied_bytes.store(5 * 1024, Ordering::Relaxed);
        stats.hashed_bytes.store(10 * 1024, Ordering::Relaxed);
        stats.verified_files.store(3, Ordering::Relaxed);
        let handle = view(Phase::Verify, 5 * 1024);
        handle.set_files(3);
        let line = render(&handle, &stats, 80, Style::PLAIN);
        assert!(line.contains("100%"), "{line}");
        // 校验阶段两侧各读 5 KiB，字节列按一侧计算正好是源总字节数。
        assert!(line.contains("5.0/5.0 KiB"), "{line}");
        assert!(line.ends_with("3/3"), "{line}");
    }

    #[test]
    fn numbers_never_exceed_one_hundred_percent() {
        let stats = Stats::new();
        // 计数异常偏高时，`min(denom)` 保证不会显示超过 100%。
        stats.copied_bytes.store(9_999, Ordering::Relaxed);
        stats.hashed_bytes.store(99_999, Ordering::Relaxed);
        let handle = view(Phase::Verify, 5 * 1024);
        handle.set_files(4);
        stats.verified_files.store(99, Ordering::Relaxed);
        let line = render(&handle, &stats, 80, Style::PLAIN);
        assert!(line.contains("100%"), "{line}");
        // 计数虚高时字节列的分子也只到源总字节数为止，文件计数也不会超过总数。
        assert!(line.contains("5.0/5.0 KiB"), "{line}");
        assert!(line.ends_with("4/4"), "{line}");
    }

    #[test]
    fn a_zero_byte_total_shows_no_percentage() {
        // 源里全是 0 字节文件时分母为 0：百分比没有定义，不能报 100%。
        let stats = Stats::new();
        let handle = view(Phase::Copy, 0);
        handle.set_files(1);
        let line = render(&handle, &stats, 80, Style::PLAIN);
        assert!(!line.contains('%'), "no percentage without bytes: {line}");
        // 短横线占的宽度与 `100%` 相同（4 列），固定列因此不会挪位。
        assert_eq!(line, "COPY      -  0/0 B  0/1");
    }

    #[test]
    fn both_phases_align_the_file_count() {
        let stats = Stats::new();
        stats.copied_files.store(12, Ordering::Relaxed);
        stats.verified_files.store(12, Ordering::Relaxed);
        let handle = view(Phase::Copy, 0);
        handle.set_files(1900);
        // 同一份计数在 COPY 与 VERIFY 两个阶段各渲染一次。
        let copy = render(&handle, &stats, 80, Style::PLAIN);
        let verify_handle = view(Phase::Verify, 0);
        verify_handle.set_files(1900);
        let verify = render(&verify_handle, &stats, 80, Style::PLAIN);
        assert!(copy.ends_with("12/1900"), "{copy}");
        assert!(verify.ends_with("12/1900"), "{verify}");
        // 文件列起点对齐：取计数之前的显示宽度。
        let column = |line: &str| line[..line.find("12/1900").unwrap()].width();
        assert_eq!(column(&copy), column(&verify), "the file column must align");
    }

    #[test]
    fn narrow_terminals_drop_fields_in_order() {
        let stats = Stats::new();
        stats.copied_files.store(12, Ordering::Relaxed);
        let handle = view(Phase::Copy, 1_000_000);
        handle.set_files(1900);
        // 扫一遍不同宽度，任何宽度下渲染结果都不能超宽。
        for width in [10usize, 12, 16, 20, 24, 30, 40, 60, 120] {
            let line = render(&handle, &stats, width, Style::PLAIN);
            assert!(line.width() <= width, "too wide at {width}: {line}");
        }
        // 宽度刚好放不下文件计数时，先丢掉计数，标签和字节列保留。
        let line = render(&handle, &stats, 31, Style::PLAIN);
        assert!(!line.contains("12/1900"), "drop the count first: {line}");
        assert!(line.starts_with("COPY"), "{line}");
    }

    #[test]
    fn color_style_only_paints_the_label() {
        let stats = Stats::new();
        stats.copied_files.store(12, Ordering::Relaxed);
        let handle = view(Phase::Copy, 1_000);
        handle.set_files(1900);
        let plain = render(&handle, &stats, 80, Style::PLAIN);
        // `\x1b` 是转义符：纯文本输出里不应出现任何 SGR 序列。
        assert!(!plain.contains('\x1b'), "plain text must not carry SGR");

        // 结构体字面量只覆盖一个字段，`Style` 只有这一个字段，所以不必写 `..`。
        let colored = render(&handle, &stats, 80, Style { color: true });
        // 只有标签被着色，文件计数保持原样。
        assert!(colored.starts_with("\x1b[2mCOPY\x1b[0m"), "{colored}");
        assert!(colored.ends_with("12/1900"), "{colored}");
    }

    #[test]
    fn byte_columns_share_one_unit() {
        // 分母是 11.0 GiB：分子沿用同一单位和宽度，所以前面补了空格。
        assert_eq!(
            bytes_columns(0, 11 * 1024 * 1024 * 1024),
            " 0.0/11.0 GiB".to_string()
        );
        assert_eq!(
            bytes_columns(7 * 1024 * 1024 * 1024, 11 * 1024 * 1024 * 1024),
            " 7.0/11.0 GiB".to_string()
        );
    }

    #[test]
    fn small_totals_use_their_own_unit() {
        // 分档规则与 human_bytes 一致：1500 字节显示为 1.5 KiB。
        assert_eq!(bytes_columns(0, 1500), "0.0/1.5 KiB".to_string());
        // 900 字节仍在 B 档，整数显示，宽度按分母对齐后前面补了两个空格。
        assert_eq!(bytes_columns(0, 900), "  0/900 B".to_string());
    }
}

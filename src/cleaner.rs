//! 终端输出清洗工具：ANSI 剥离、ConPTY 光标换行还原、同行覆写折叠与首尾保留截断。

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use unicode_width::UnicodeWidthChar;

/// 匹配 OSC、DCS/APC/PM/SOS、CSI、字符集选择及单字符 ESC 控制序列的模式串。
const ANSI_ESCAPE_PATTERN: &str = concat!(
    r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)",
    r"|\x1b[PX^_][^\x1b]*\x1b\\",
    r"|\x1b\[[0-?]*[ -/]*[@-~]",
    r"|\x1b[()#%][0-9A-Za-z]",
    r"|\x1b[@-Z\\-_]",
);

/// 允许跨块保留的不完整 ESC 尾片最大字符数。
const MAX_PENDING_ESC_CHARS: usize = 64;

/// 未指定终端物理行数时，单次 CSI 垂直定位与换行折算的安全行数上限。
const MAX_DEFAULT_CSI_ROWS: usize = 1000;

/// 整串匹配单个完整 ANSI 转义序列的正则。
static ANSI_ESCAPE_FULL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\A(?:{ANSI_ESCAPE_PATTERN})\z")).expect("ANSI 完整转义序列正则应始终有效")
});

/// 联合扫描换行与 ANSI 转义序列的正则，单趟追踪光标并折算垂直定位。
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\n|{ANSI_ESCAPE_PATTERN}")).expect("终端流令牌扫描正则应始终有效")
});

/// 检测字符串末尾是否存在跨块截断的不完整 ESC 控制序列的正则。
static INCOMPLETE_ESC_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\]|\[[0-?]*[ -/]*|[PX^_][^\x1b]*|[()#%]?|\][^\x07\x1b]*)\z")
        .expect("不完整 ESC 尾片检测正则应始终有效")
});

/// 终端逻辑光标状态（1-based 行列与 VT100 xenl 延迟折行标记）。
#[derive(Debug, Clone, Copy)]
struct Cursor {
    row: Option<usize>,
    col: usize,
    pending_wrap: bool,
}

impl Cursor {
    /// 创建位于第 1 列且未处于延迟折行状态的逻辑光标。
    fn new(row: Option<usize>) -> Self {
        Self {
            row,
            col: 1,
            pending_wrap: false,
        }
    }
}

/// 解析单个 CSI 数值参数，缺失或为 0 时按 VT100 规范回退为默认值，整数溢出时饱和为 `usize::MAX`。
fn parse_csi_param(raw: &str, default: usize) -> usize {
    let first = raw.split(';').next().unwrap_or("");
    if first.is_empty() {
        return default;
    }
    match first.parse::<usize>() {
        Ok(0) => default,
        Ok(value) => value,
        Err(err) if *err.kind() == std::num::IntErrorKind::PosOverflow => usize::MAX,
        Err(_) => default,
    }
}

/// 解析 CUP / HVP 序列的 `(row, col)` 参数。
fn parse_cup_params(params: &str) -> (usize, usize) {
    if params.is_empty() {
        return (1, 1);
    }
    let mut parts = params.split(';');
    let row = parse_csi_param(parts.next().unwrap_or(""), 1);
    let col = parse_csi_param(parts.next().unwrap_or(""), 1);
    (row, col)
}

/// 解析不含私有前缀的标准数字参数 CSI 光标控制序列，返回 `(参数串, 终结字符)`。
fn parse_cursor_csi(token: &str) -> Option<(&str, char)> {
    let body = token.strip_prefix("\x1b[")?;
    let (&final_byte, param_bytes) = body.as_bytes().split_last()?;
    if !matches!(
        final_byte,
        b'H' | b'f' | b'B' | b'E' | b'd' | b'A' | b'F' | b'G' | b'S' | b'C' | b'D'
    ) {
        return None;
    }
    if !param_bytes.iter().all(|b| b.is_ascii_digit() || *b == b';') {
        return None;
    }
    let params = &body[..param_bytes.len()];
    Some((params, char::from(final_byte)))
}

/// 按终端物理行数上限约束行号。
fn clamp_row(row: usize, rows: Option<usize>) -> usize {
    match rows {
        Some(max_rows) if max_rows > 0 => row.min(max_rows),
        _ => row,
    }
}

/// 计算 CSI 垂直定位与单次换行折算的安全行数上限。
fn csi_vertical_limit(rows: Option<usize>) -> usize {
    match rows {
        Some(max_rows) if max_rows > 0 => max_rows,
        _ => MAX_DEFAULT_CSI_ROWS,
    }
}

/// 按终端物理列宽约束列号。
fn clamp_col(col: usize, cols: Option<usize>) -> usize {
    match cols {
        Some(max_cols) if max_cols > 0 => col.min(max_cols),
        _ => col,
    }
}

/// 判断已累积的输出是否处于非空行中（不为空且不以换行结尾）。
fn has_open_line(output: &str) -> bool {
    !output.is_empty() && !output.ends_with('\n')
}

/// 向输出缓冲区追加指定数量的换行符。
fn push_newlines(output: &mut String, count: usize) {
    output.extend(std::iter::repeat_n('\n', count));
}

/// 判断字符是否属于需剥离的不可见控制字符（保留 `\n`、`\t` 与 `\r`）。
fn is_stripped_control_char(ch: char) -> bool {
    matches!(ch, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f')
}

/// 估算单个 Unicode 字符在等宽终端中的显示列宽。
fn char_display_width(ch: char) -> usize {
    if ch.is_ascii() {
        return usize::from((0x20..0x7f).contains(&(ch as u32)));
    }
    ch.width().unwrap_or(0)
}

/// 按终端 delayed-wrap（xenl）语义就地推进纯文本片段的光标行列。
fn advance_text_cursor(
    segment: &str,
    cursor: &mut Cursor,
    rows: Option<usize>,
    cols: Option<usize>,
) {
    let Some(max_cols) = cols.filter(|&c| c > 0) else {
        return;
    };
    if segment.is_empty() {
        return;
    }
    let Some(row) = cursor.row.as_mut() else {
        return;
    };

    // 纯可打印 ASCII 且未触达行尾折行的 O(1) 快速路径。
    if !cursor.pending_wrap
        && segment.bytes().all(|b| (0x20..0x7f).contains(&b))
        && cursor.col.saturating_add(segment.len()).saturating_sub(1) < max_cols
    {
        cursor.col = cursor.col.saturating_add(segment.len());
        return;
    }

    for ch in segment.chars() {
        match ch {
            '\r' => {
                cursor.col = 1;
                cursor.pending_wrap = false;
            }
            '\x08' => {
                cursor.col = cursor.col.saturating_sub(1).max(1);
                cursor.pending_wrap = false;
            }
            '\t' => {
                cursor.pending_wrap = false;
                let next_tab = (cursor.col.saturating_sub(1) / 8)
                    .saturating_add(1)
                    .saturating_mul(8)
                    .saturating_add(1);
                cursor.col = next_tab.min(max_cols);
            }
            _ => {
                let width = char_display_width(ch);
                if width == 0 {
                    continue;
                }
                if cursor.pending_wrap
                    || cursor.col.saturating_add(width).saturating_sub(1) > max_cols
                {
                    *row = clamp_row(row.saturating_add(1), rows);
                    cursor.col = 1;
                    cursor.pending_wrap = false;
                }
                if cursor.col.saturating_add(width).saturating_sub(1) >= max_cols {
                    cursor.col = max_cols;
                    cursor.pending_wrap = true;
                } else {
                    cursor.col = cursor.col.saturating_add(width);
                }
            }
        }
    }
}

/// 统一扫描终端字节流：推进光标行列，并按需剥离 ANSI、折算垂直光标定位为换行。
fn scan_terminal_stream(
    text: &str,
    initial_row: Option<usize>,
    rows: Option<usize>,
    cols: Option<usize>,
    emit_output: bool,
) -> (String, Option<usize>) {
    let mut cursor = Cursor::new(initial_row);
    let mut output = if emit_output {
        String::with_capacity(text.len())
    } else {
        String::new()
    };
    let mut last_idx = 0;

    for matched in TOKEN_RE.find_iter(text) {
        let start = matched.start();
        let end = matched.end();
        if start > last_idx {
            let segment = &text[last_idx..start];
            if emit_output {
                output.push_str(segment);
            }
            advance_text_cursor(segment, &mut cursor, rows, cols);
        }
        last_idx = end;

        let token = matched.as_str();
        if token == "\n" || token == "\x1bE" {
            if emit_output {
                output.push('\n');
            }
            if let Some(row) = cursor.row.as_mut() {
                *row = clamp_row(row.saturating_add(1), rows);
            }
            cursor.col = 1;
            cursor.pending_wrap = false;
            continue;
        }

        let Some((params, final_char)) = parse_cursor_csi(token) else {
            continue;
        };

        let vertical_limit = csi_vertical_limit(rows);
        match final_char {
            'H' | 'f' => {
                let (raw_row, target_col) = parse_cup_params(params);
                let target_row = clamp_row(raw_row, Some(vertical_limit));
                if emit_output {
                    match cursor.row {
                        Some(cur_row) => {
                            if target_row > cur_row {
                                push_newlines(&mut output, target_row - cur_row);
                            } else if target_row == cur_row {
                                if target_col == 1 && has_open_line(&output) {
                                    output.push('\r');
                                }
                            } else if has_open_line(&output) {
                                output.push('\n');
                            }
                        }
                        None => {
                            if target_col == 1 && has_open_line(&output) {
                                output.push('\n');
                            }
                        }
                    }
                }
                cursor.row = Some(target_row);
                cursor.col = clamp_col(target_col, cols);
                cursor.pending_wrap = false;
            }
            'd' => {
                let target_row = clamp_row(parse_csi_param(params, 1), Some(vertical_limit));
                if emit_output {
                    match cursor.row {
                        Some(cur_row) => {
                            if target_row > cur_row {
                                push_newlines(&mut output, target_row - cur_row);
                            } else if target_row < cur_row && has_open_line(&output) {
                                output.push('\n');
                            }
                        }
                        None => {
                            if has_open_line(&output) {
                                output.push('\n');
                            }
                        }
                    }
                }
                cursor.row = Some(target_row);
                cursor.pending_wrap = false;
            }
            'B' | 'E' => {
                let count = parse_csi_param(params, 1).min(vertical_limit);
                if emit_output {
                    push_newlines(&mut output, count);
                }
                if let Some(row) = cursor.row.as_mut() {
                    *row = clamp_row(row.saturating_add(count), rows);
                }
                if final_char == 'E' {
                    cursor.col = 1;
                }
                cursor.pending_wrap = false;
            }
            'A' | 'F' => {
                let count = parse_csi_param(params, 1);
                if let Some(row) = cursor.row.as_mut() {
                    *row = row.saturating_sub(count).max(1);
                }
                if final_char == 'F' {
                    cursor.col = 1;
                }
                cursor.pending_wrap = false;
            }
            'G' => {
                let target_col = parse_csi_param(params, 1);
                if emit_output && target_col == 1 && has_open_line(&output) {
                    output.push('\r');
                }
                cursor.col = clamp_col(target_col, cols);
                cursor.pending_wrap = false;
            }
            'C' => {
                let count = parse_csi_param(params, 1);
                cursor.col = clamp_col(cursor.col.saturating_add(count), cols);
                cursor.pending_wrap = false;
            }
            'D' => {
                let count = parse_csi_param(params, 1);
                cursor.col = cursor.col.saturating_sub(count).max(1);
                cursor.pending_wrap = false;
            }
            'S' => {
                if emit_output {
                    let count = parse_csi_param(params, 1).min(vertical_limit);
                    push_newlines(&mut output, count);
                }
            }
            _ => unreachable!("parse_cursor_csi 仅返回已匹配的光标终结字符"),
        }
    }

    if last_idx < text.len() {
        let tail = &text[last_idx..];
        if emit_output {
            output.push_str(tail);
        }
        advance_text_cursor(tail, &mut cursor, rows, cols);
    }

    (output, cursor.row)
}

/// 根据增量原始 PTY 文本推进当前逻辑光标行号，并保留跨块截断的 ESC 尾片。
pub fn advance_cursor_row(
    text: &str,
    current_row: Option<usize>,
    rows: Option<usize>,
    cols: Option<usize>,
    pending_esc: &str,
) -> (Option<usize>, String) {
    let combined: Cow<'_, str> = if pending_esc.is_empty() {
        Cow::Borrowed(text)
    } else {
        let mut buf = String::with_capacity(pending_esc.len() + text.len());
        buf.push_str(pending_esc);
        buf.push_str(text);
        Cow::Owned(buf)
    };
    if combined.is_empty() {
        return (current_row, String::new());
    }

    if !combined.contains('\x1b') {
        let Some(row) = current_row else {
            return (None, String::new());
        };
        let nl_count = combined.bytes().filter(|&b| b == b'\n').count();
        if let Some(max_rows) = rows.filter(|&r| r > 0)
            && row.saturating_add(nl_count) >= max_rows
        {
            return (Some(max_rows), String::new());
        }
        // 纯短行快速路径：无转义且整段短于列宽时直接数换行，避免逐段扫描。
        let is_short_line = match cols {
            None | Some(0) => true,
            Some(max_cols) => combined.is_ascii() && combined.len() < max_cols,
        };
        if is_short_line {
            let next_row = if nl_count > 0 {
                clamp_row(row.saturating_add(nl_count), rows)
            } else {
                row
            };
            return (Some(next_row), String::new());
        }
    }

    let normalized: Cow<'_, str> = if combined.contains("\r\n") {
        Cow::Owned(combined.replace("\r\n", "\n"))
    } else {
        combined
    };

    let (scan_text, new_pending) = match INCOMPLETE_ESC_TAIL_RE.find(&normalized) {
        Some(tail_match)
            if tail_match.as_str().chars().count() <= MAX_PENDING_ESC_CHARS
                && !ANSI_ESCAPE_FULL_RE.is_match(tail_match.as_str()) =>
        {
            (
                &normalized[..tail_match.start()],
                tail_match.as_str().to_owned(),
            )
        }
        _ => (normalized.as_ref(), String::new()),
    };

    let (_, next_row) = scan_terminal_stream(scan_text, current_row, rows, cols, false);
    (next_row, new_pending)
}

/// 按终端语义折叠行内的退格字符。
fn apply_backspaces(line: &str) -> Cow<'_, str> {
    if !line.contains('\x08') {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        if ch == '\x08' {
            out.pop();
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// 折叠单行中的回车原地覆写（如动态进度条）和退格。
fn fold_line_cr(line: &str) -> Cow<'_, str> {
    if !line.contains('\r') {
        return apply_backspaces(line);
    }

    let mut segments = line.rsplit('\r');
    let last = segments.next().unwrap_or("");
    if !last.is_empty() {
        // 部分进度条通过回车加纯空格清空当前行，此时折叠为空行。
        return if last.trim().is_empty() {
            Cow::Borrowed("")
        } else {
            apply_backspaces(last)
        };
    }

    // 行尾为孤立的 \r（光标回到行首但尚未覆写新内容），回退保留最近一帧非空内容。
    for segment in segments {
        if !segment.trim().is_empty() {
            return apply_backspaces(segment);
        }
    }
    Cow::Borrowed("")
}

/// 清洗 PTY 输出文本。
///
/// 处理顺序为：归一化 CRLF、剥离 ANSI 转义序列并还原垂直光标换行为换行符、折叠同行回车覆写进度条、清理残留控制字符。
pub fn clean_terminal_output(
    text: &str,
    strip_ansi: bool,
    fold_cr: bool,
    initial_row: Option<usize>,
    rows: Option<usize>,
    cols: Option<usize>,
) -> String {
    if text.is_empty() {
        return String::new();
    }

    let mut result = text.replace("\r\n", "\n");
    if strip_ansi && result.contains('\x1b') {
        let (scanned, _) = scan_terminal_stream(&result, initial_row, rows, cols, true);
        result = scanned.replace("\r\n", "\n");
    }

    if fold_cr {
        let mut folded = String::with_capacity(result.len());
        for (idx, line) in result.split('\n').enumerate() {
            if idx > 0 {
                folded.push('\n');
            }
            folded.push_str(&fold_line_cr(line));
        }
        result = folded;
    }

    if strip_ansi {
        result.retain(|ch| !(is_stripped_control_char(ch) || (fold_cr && ch == '\r')));
    }

    result
}

/// 当输出超过长度上限时执行首尾保留截断（按 Unicode 字符数计数，保留头 20% 与尾 80%）。
pub fn truncate_output(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (text.to_owned(), false);
    }

    let char_count = text.chars().count();
    if char_count <= max_chars {
        return (text.to_owned(), false);
    }

    if max_chars < 64 {
        let tail_start = text
            .char_indices()
            .rev()
            .nth(max_chars - 1)
            .map_or(text.len(), |(idx, _)| idx);
        return (text[tail_start..].to_owned(), true);
    }

    let head_len = ((max_chars as f64) * 0.2) as usize;
    let head_len = head_len.max(16);
    let tail_len = max_chars.saturating_sub(head_len).max(16);
    let omitted = char_count.saturating_sub(head_len.saturating_add(tail_len));

    let head_end = text
        .char_indices()
        .nth(head_len)
        .map_or(text.len(), |(idx, _)| idx);
    let tail_start = text
        .char_indices()
        .rev()
        .nth(tail_len - 1)
        .map_or(text.len(), |(idx, _)| idx);

    let marker = format!("\n... [输出过长，已省略中间 {omitted} 个字符] ...\n");
    let mut output = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    output.push_str(&text[..head_end]);
    output.push_str(&marker);
    output.push_str(&text[tail_start..]);
    (output, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 应剥离颜色、光标控制、OSC 标题与 bracketed paste 序列。
    #[test]
    fn test_strip_ansi_csi_osc_and_controls() {
        let raw = "\x1b]0;my-title\x07\x1b[?2004h\x1b[32mhello\x1b[0m \x1b[1;34mworld\x1b[0m\x1b[?2004l\x07";
        assert_eq!(
            clean_terminal_output(raw, true, true, None, None, None),
            "hello world"
        );
    }

    /// 正常的 CRLF 换行不应被误判为同行覆写。
    #[test]
    fn test_preserve_crlf_newlines() {
        let raw = "line1\r\nline2\r\n\r\nline4\r\n";
        assert_eq!(
            clean_terminal_output(raw, true, true, None, None, None),
            "line1\nline2\n\nline4\n"
        );
    }

    /// 动态进度条的多帧回车覆写应折叠为最终一帧。
    #[test]
    fn test_fold_progress_bar_carriage_returns() {
        let mut frames = String::new();
        for i in 1..100 {
            frames.push_str(&format!("Scanning processes... [{i:3}%]\r"));
        }
        let raw = format!("Start\r\n{frames}Scanning processes... [100%]\x1b[K\r\nDone\r\n");
        assert_eq!(
            clean_terminal_output(&raw, true, true, None, None, None),
            "Start\nScanning processes... [100%]\nDone\n"
        );
    }

    /// 行尾孤立回车应保留最近非空帧，纯空格擦除应折叠为空行。
    #[test]
    fn test_fold_trailing_cr_and_blank_erase() {
        assert_eq!(
            clean_terminal_output("Progress 80%\r", true, true, None, None, None),
            "Progress 80%"
        );
        assert_eq!(
            clean_terminal_output(
                "Loading...\r          \nReady\n",
                true,
                true,
                None,
                None,
                None
            ),
            "\nReady\n"
        );
    }

    /// 行内退格符应按终端语义折叠。
    #[test]
    fn test_apply_backspaces() {
        assert_eq!(
            clean_terminal_output("abx\x08c\n", true, true, None, None, None),
            "abc\n"
        );
    }

    /// 超长输出应保留头尾并插入中文省略标记。
    #[test]
    fn test_truncate_output_keeps_head_and_tail() {
        let text = format!("{}{}{}", "H".repeat(100), "M".repeat(500), "T".repeat(200));
        let (truncated, was_truncated) = truncate_output(&text, 200);
        assert!(was_truncated);
        assert!(truncated.starts_with(&"H".repeat(40)));
        assert!(truncated.ends_with(&"T".repeat(160)));
        assert!(truncated.contains("已省略中间 600 个字符"));
    }

    /// 未超过长度上限时保持原样。
    #[test]
    fn test_truncate_output_no_op_when_within_limit() {
        let text = "short output";
        let (truncated, was_truncated) = truncate_output(text, 100);
        assert!(!was_truncated);
        assert_eq!(truncated, text);
    }

    /// ConPTY 垂直光标定位与滚屏序列应折算为对应换行，防止吞空行与哨兵粘行。
    #[test]
    fn test_conpty_cup_cud_vpa_and_scroll_restore_newlines() {
        assert_eq!(
            clean_terminal_output("a\x1b[15;1Hb", true, true, Some(13), Some(48), None),
            "a\n\nb"
        );
        assert_eq!(
            clean_terminal_output(
                "\x1b[13;1Ha\x1b[15;1Hb\x1b[16;1H__GTMCP_E_tok__:0__",
                true,
                true,
                None,
                Some(48),
                None,
            ),
            "a\n\nb\n__GTMCP_E_tok__:0__"
        );
        assert_eq!(
            clean_terminal_output(
                "WSMan\x1b[25;1H__GTMCP_E_tok__:0__",
                true,
                true,
                None,
                Some(48),
                None,
            ),
            "WSMan\n__GTMCP_E_tok__:0__"
        );
        assert_eq!(
            clean_terminal_output("row1\x1b[2Brow3\x1b[1Erow4", true, true, None, None, None),
            "row1\n\nrow3\nrow4"
        );
        assert_eq!(
            clean_terminal_output("\x1b[5;1Htop\x1b[7dbottom", true, true, None, None, None),
            "top\n\nbottom"
        );
        assert_eq!(
            clean_terminal_output("a\x1b[2S\x1b[48;1Hb", true, true, Some(48), Some(48), None),
            "a\n\nb"
        );
        assert_eq!(
            clean_terminal_output(
                "Loading 50%\x1b[10;1HLoading 100%",
                true,
                true,
                Some(10),
                Some(48),
                None,
            ),
            "Loading 100%"
        );
        assert_eq!(
            clean_terminal_output("Step 1\x1b[1GStep 2", true, true, None, None, None),
            "Step 2"
        );
        // 私有模式 CSI（带 ? 前缀）不应误当成光标移动。
        assert_eq!(
            clean_terminal_output("\x1b[?25lhello\x1b[?25h", true, true, None, None, None),
            "hello"
        );
    }

    /// 增量追踪光标行号应处理跨块截断的 ESC 序列与滚屏行号上限。
    #[test]
    fn test_advance_cursor_row_handles_split_escape_and_row_limit() {
        let (row, pending) = advance_cursor_row("hello\x1b[14;", None, Some(48), None, "");
        assert_eq!(row, None);
        assert_eq!(pending, "\x1b[14;");

        let (row, pending) = advance_cursor_row("1Hline1\r\nline2", row, Some(48), None, &pending);
        assert_eq!(row, Some(15));
        assert_eq!(pending, "");

        let (row, pending) = advance_cursor_row(&"\n".repeat(60), row, Some(48), None, &pending);
        assert_eq!(row, Some(48));
        assert_eq!(pending, "");
    }

    /// 超过终端列宽的命令行回显自动折行后，后续 CUP 行差不应多算空行。
    #[test]
    fn test_conpty_autowrap_before_cup_keeps_exact_blank_line_count() {
        // 模拟 180 列终端：从第 12 行第 3 列开始回显 212 字符命令（自动折到第 13 行），
        // 换行后第 14 行输出哨兵、第 15 行输出 a，ConPTY 跳过第 16 行直跳第 17 行输出 b。
        let echo = "x".repeat(212);
        let raw = format!(
            "\x1b[12;3H{echo}\r\n__GTMCP_S_tok__\r\na\x1b[17;1Hb\r\n__GTMCP_E_tok__:0__\r\n"
        );
        let cleaned = clean_terminal_output(&raw, true, true, Some(12), Some(48), Some(180));
        assert!(cleaned.contains("a\n\nb\n__GTMCP_E_tok__:0__"));
        assert!(!cleaned.contains("a\n\n\nb"));
    }

    /// 多字节中文字符截断应按 Unicode 字符数计数并避免 UTF-8 字节切片越界。
    #[test]
    fn test_truncate_output_handles_multibyte_chinese_chars() {
        let text = format!(
            "{}{}{}",
            "头".repeat(30),
            "中".repeat(120),
            "尾".repeat(100)
        );

        // max_chars == 0 表示不截断。
        let (unchanged, was_truncated) = truncate_output(&text, 0);
        assert!(!was_truncated);
        assert_eq!(unchanged, text);

        // 字符数未超限时（尽管 UTF-8 字节数远超 max_chars）不应截断。
        let (unchanged, was_truncated) = truncate_output(&text, 250);
        assert!(!was_truncated);
        assert_eq!(unchanged, text);

        // max_chars < 64 时仅保留最后 max_chars 个 Unicode 字符。
        let (short_tail, was_truncated) = truncate_output(&text, 10);
        assert!(was_truncated);
        assert_eq!(short_tail, "尾".repeat(10));

        // max_chars >= 64 时按头 20% 与尾 80% 的 Unicode 字符数切片。
        let (truncated, was_truncated) = truncate_output(&text, 100);
        assert!(was_truncated);
        assert!(truncated.starts_with(&"头".repeat(20)));
        assert!(truncated.ends_with(&"尾".repeat(80)));
        assert!(truncated.contains("已省略中间 150 个字符"));
    }

    /// CJK 宽字符与零宽组合字符在自动折行与增量行号追踪中应按显示列宽精确计算。
    #[test]
    fn test_wide_char_autowrap_and_combining_marks() {
        // 10 列宽终端：5 个中文宽字符（10 列）触发 xenl 延迟折行，第 6 个宽字符落到第 2 行，
        // 之后直跳第 4 行应补 2 个换行（保留 1 个空行）而非 3 个换行。
        let raw = "\x1b[1;1H中文测试自动\x1b[4;1H结束";
        assert_eq!(
            clean_terminal_output(raw, true, true, Some(1), Some(24), Some(10)),
            "中文测试自动\n\n结束"
        );

        // 5 列宽终端：第 2 个宽字符后位于第 5 列，第 3 个宽字符剩余 1 列放不下应提前折到第 2 行。
        let raw_odd = "\x1b[1;1H甲乙丙\x1b[3;1H丁";
        assert_eq!(
            clean_terminal_output(raw_odd, true, true, Some(1), Some(24), Some(5)),
            "甲乙丙\n丁"
        );

        // 零宽组合字符不占列宽，不应造成误折行。
        let raw_combining = "\x1b[1;1He\u{0301}e\u{0301}e\u{0301}e\u{0301}\x1b[3;1Hok";
        assert_eq!(
            clean_terminal_output(raw_combining, true, true, Some(1), Some(24), Some(4)),
            "e\u{0301}e\u{0301}e\u{0301}e\u{0301}\n\nok"
        );

        // 无 ESC 的纯中文超宽文本不应误走纯 ASCII 短行快速路径，增量行号应正确感知折行。
        let (next_row, pending) =
            advance_cursor_row("中文测试自动", Some(1), Some(24), Some(10), "");
        assert_eq!(next_row, Some(2));
        assert_eq!(pending, "");
    }

    /// 应正确处理 NEL、DCS/字符集序列、保留开关与超长无效 ESC 尾片。
    #[test]
    fn test_misc_escape_sequences_and_flags() {
        // NEL (\x1bE)、DCS (\x1bP...\x1b\\)、字符集选择 (\x1b(B) 与夹在 \r 和 \n 间的转义序列。
        let raw = "\x1bPignored\x1b\\\x1b(Bline1\x1bEline2\r\x1b[0m\nline3";
        assert_eq!(
            clean_terminal_output(raw, true, true, Some(1), Some(24), Some(80)),
            "line1\nline2\nline3"
        );

        // strip_ansi = false 时保留转义序列，fold_cr = false 时保留回车符。
        assert_eq!(
            clean_terminal_output("\x1b[31mhi\x1b[0m\r", false, false, None, None, None),
            "\x1b[31mhi\x1b[0m\r"
        );

        // 超过 64 字符的不完整 OSC 尾片不应继续挂起。
        let long_osc = format!("\x1b]0;{}", "a".repeat(80));
        let (row, pending) = advance_cursor_row(&long_osc, Some(5), Some(48), None, "");
        assert_eq!(row, Some(5));
        assert_eq!(pending, "");
    }

    /// 超大与多参数 CSI 垂直定位/滚屏序列应被安全钳位，防止 OOM 或容量溢出崩溃。
    #[test]
    fn test_oversized_and_multi_param_csi_are_clamped_safely() {
        // 指定物理行数 rows=48 时，CUP/VPA/CUD/CNL/SU 均按 48 行上限钳位。
        assert_eq!(
            clean_terminal_output("a\x1b[999999999;1Hb", true, true, Some(1), Some(48), None),
            format!("a{}b", "\n".repeat(47))
        );
        assert_eq!(
            clean_terminal_output("a\x1b[999999999db", true, true, Some(1), Some(48), None),
            format!("a{}b", "\n".repeat(47))
        );
        assert_eq!(
            clean_terminal_output(
                "a\x1b[18446744073709551615Bb",
                true,
                true,
                Some(1),
                Some(48),
                None,
            ),
            format!("a{}b", "\n".repeat(48))
        );
        assert_eq!(
            clean_terminal_output(
                "a\x1b[999999999999999999999999999999Eb",
                true,
                true,
                Some(1),
                Some(48),
                None,
            ),
            format!("a{}b", "\n".repeat(48))
        );
        assert_eq!(
            clean_terminal_output(
                "a\x1b[18446744073709551615Sb",
                true,
                true,
                Some(1),
                Some(48),
                None,
            ),
            format!("a{}b", "\n".repeat(48))
        );
        assert_eq!(
            advance_cursor_row("a\x1b[999999999;1H", Some(1), Some(48), Some(80), ""),
            (Some(48), String::new())
        );

        // 未指定物理行数 rows=None 时，回退到 MAX_DEFAULT_CSI_ROWS（1000）安全上限。
        assert_eq!(
            clean_terminal_output("a\x1b[999999999;1Hb", true, true, Some(1), None, None),
            format!("a{}b", "\n".repeat(MAX_DEFAULT_CSI_ROWS - 1))
        );
        assert_eq!(
            clean_terminal_output("a\x1b[18446744073709551615Bb", true, true, None, None, None),
            format!("a{}b", "\n".repeat(MAX_DEFAULT_CSI_ROWS))
        );
        assert_eq!(
            advance_cursor_row("a\x1b[999999999;1H", None, None, None, ""),
            (Some(MAX_DEFAULT_CSI_ROWS), String::new())
        );

        // 多参数与缺省参数 CSI 应平稳解析且不触发 panic。
        assert_eq!(
            clean_terminal_output("\x1b[1;1Ha\x1b[3;1;99Hb", true, true, None, Some(48), None),
            "a\n\nb"
        );
        assert_eq!(
            clean_terminal_output("\x1b[2;5;9fa\x1b[4;1fb", true, true, None, Some(48), None),
            "a\n\nb"
        );
        assert_eq!(
            clean_terminal_output("a\x1b[2;99Bb\x1b[;5Ec", true, true, None, Some(48), None),
            "a\n\nb\nc"
        );
        assert_eq!(
            clean_terminal_output(
                "\x1b[5;1Htop\x1b[999999999A\x1b[3;1Hmid",
                true,
                true,
                None,
                Some(48),
                None,
            ),
            "top\n\nmid"
        );
        assert_eq!(
            clean_terminal_output("\x1b[0;0Ha\x1b[;1Hb", true, true, None, Some(48), None),
            "b"
        );
    }

    /// `strip_ansi` 与 `fold_cr` 四个开关组合应分别准确控制 ANSI 剥离、回车折叠与控制符清理。
    #[test]
    fn test_strip_ansi_and_fold_cr_flag_combinations() {
        let raw = "\x1b[32mold\rnew\x08!\x07\r\nnext\r\n";

        // strip_ansi=true, fold_cr=true：剥离 ANSI 与控制符，并折叠回车与退格。
        assert_eq!(
            clean_terminal_output(raw, true, true, None, None, None),
            "ne!\nnext\n"
        );

        // strip_ansi=true, fold_cr=false：剥离 ANSI 与控制符（含 \x08/\x07），但保留孤立 \r。
        assert_eq!(
            clean_terminal_output(raw, true, false, None, None, None),
            "old\rnew!\nnext\n"
        );

        // strip_ansi=false, fold_cr=true：保留 ANSI 与其他控制符，但仍折叠回车覆写与退格。
        assert_eq!(
            clean_terminal_output(raw, false, true, None, None, None),
            "ne!\x07\nnext\n"
        );
        assert_eq!(
            clean_terminal_output("old\r\x1b[32mok\x1b[0m", false, true, None, None, None),
            "\x1b[32mok\x1b[0m"
        );

        // strip_ansi=false, fold_cr=false：仅做 CRLF 归一化，保留 ANSI、孤立 \r 与控制符。
        assert_eq!(
            clean_terminal_output(raw, false, false, None, None, None),
            "\x1b[32mold\rnew\x08!\x07\nnext\n"
        );
    }
}

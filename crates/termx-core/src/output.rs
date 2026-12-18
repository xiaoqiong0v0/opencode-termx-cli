//! 命令输出文本的尾部截取与 ANSI 转义剥离。
//!
//! 这里的「行」指**命令输出行**，不是终端显示行。`strip_ansi` 供会话树与
//! 受管命令记录复用；`tail_lines` 取最后 N 行，供 `session.read` 使用。

/// 取最后 `limit` 行（保留原始换行符，历史不足时返回全部文本）。
///
/// 末尾换行不额外算作一行，因此 `"a\nb\n"` 的最后一行是 `"b\n"`。
/// `limit == 0` 返回空串。
pub fn tail_lines(text: &str, limit: usize) -> String {
    if limit == 0 || text.is_empty() {
        return String::new();
    }

    let bytes = text.as_bytes();
    let mut seen = 0;
    let mut start = 0;
    let mut index = bytes.len();
    while index > 0 {
        index -= 1;
        if bytes[index] != b'\n' {
            continue;
        }
        // 文本末尾的换行是上一行的结束符，不开启新行。
        if index + 1 == bytes.len() {
            continue;
        }
        seen += 1;
        if seen == limit {
            start = index + 1;
            break;
        }
    }
    text[start..].to_string()
}

/// 去除 ANSI 转义序列（CSI / OSC / 其它单字符 ESC 序列）。
///
/// PowerShell 表格常用 `ESC[row;colH` 绝对定位代替换行，这里转成换行，避免
/// 删除转义后把两行粘在一起。
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            // CSI：ESC [ ... 终止字节 0x40..=0x7e。
            Some('[') => {
                chars.next();
                let mut final_byte = None;
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        final_byte = Some(next);
                        break;
                    }
                }
                if matches!(final_byte, Some('H' | 'f')) && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            // OSC：ESC ] ... BEL 或 ST(ESC \)
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // 其它两字符 ESC 序列。
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_lines_handles_trailing_newline_and_short_history() {
        assert_eq!(tail_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(tail_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(tail_lines("a\nb\nc\n", 1), "c\n");
        assert_eq!(tail_lines("only", 5), "only");
        assert_eq!(tail_lines("", 2), "");
        assert_eq!(tail_lines("a\nb\n", 0), "");
    }

    #[test]
    fn tail_lines_counts_empty_final_line_correctly() {
        assert_eq!(tail_lines("a\nb\n", 1), "b\n");
        assert_eq!(tail_lines("a\n\n", 1), "\n");
        assert_eq!(tail_lines("\n", 1), "\n");
    }

    #[test]
    fn strip_ansi_removes_csi_and_osc() {
        let raw = "\u{1b}[?25l\u{1b}]0;window title\u{7}\u{1b}[32mgreen\u{1b}[0m\r\n";
        let cleaned = strip_ansi(raw);
        assert_eq!(cleaned, "green\r\n");
        assert!(!cleaned.contains("[?25l"));
        assert!(!cleaned.contains('\u{1b}'));
    }

    #[test]
    fn strip_ansi_turns_cursor_positioning_into_newline() {
        assert_eq!(strip_ansi("a\u{1b}[2;1Hb"), "a\nb");
    }
}

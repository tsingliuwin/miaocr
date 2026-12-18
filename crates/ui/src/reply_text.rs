//! 模型回复的文字在交给排版之前的整理。只动两类写法，其余原样保留：
//!
//! - **公式**：很多模型用 `\[…\]`、`\(…\)` 写公式，Markdown 解析器只认美元符，换成 `$$…$$`、`$…$`。
//!   独占一行的 `$$…$$` 前后没有空行时会被并进上一段文字里（显示成一行夹在句子中间），
//!   给它前后补上空行，让它成为独立的一块；只写着 `$$` 的行（多行公式的开头和结尾）也一样处理。
//!   代码块和行内代码里的内容不动。
//! - **加粗的序号**：段落以 `**1. 极限计算**：…` 开头时，文本系统会把这一段误当成列表项，
//!   加粗的星号叠在字上。把序号移到加粗外面（`1. **极限计算**：…`），就是一个正常的列表项。

/// 整理一条回复的文字，结果交给排版显示。
pub(crate) fn for_display(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    // 代码块的开头记号；在代码块里时是 `Some`
    let mut fence: Option<&'static str> = None;
    // 正处在只写着 `$$` 的两行围起来的公式里
    let mut in_math = false;
    // 公式块刚结束，后面再来文字之前要隔一个空行
    let mut after_formula = false;
    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if let Some(marker) = fence {
            out.push(line.to_string());
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            out.push(line.to_string());
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            out.push(line.to_string());
            continue;
        }

        let line = dollar_delimiters(line);
        let trimmed = line.trim();
        if in_math {
            let closes = trimmed == "$$";
            out.push(line);
            if closes {
                in_math = false;
                after_formula = true;
            }
            continue;
        }
        if after_formula {
            after_formula = false;
            if !trimmed.is_empty() {
                out.push(String::new());
            }
        }
        if trimmed == "$$" {
            in_math = true;
            blank_line(&mut out);
            out.push(line);
            continue;
        }
        if let Some(body) = one_line_formula(trimmed) {
            blank_line(&mut out);
            out.push("$$".to_string());
            out.push(body.to_string());
            out.push("$$".to_string());
            after_formula = true;
            continue;
        }
        let starts_paragraph = out.last().is_none_or(|last| last.trim().is_empty());
        out.push(number_out_of_bold(&line, starts_paragraph));
    }
    out.join("\n")
}

/// 上一行不是空行时补一个空行。
fn blank_line(out: &mut Vec<String>) {
    if out.last().is_some_and(|last| !last.trim().is_empty()) {
        out.push(String::new());
    }
}

/// 一整行只有一条 `$$…$$` 时，返回美元符中间的内容。
fn one_line_formula(trimmed: &str) -> Option<&str> {
    let body = trimmed
        .strip_prefix("$$")?
        .strip_suffix("$$")?;
    (!body.is_empty() && !body.contains("$$")).then_some(body)
}

/// 把 `\[…\]` 换成 `$$…$$`、`\(…\)` 换成 `$…$`。反引号之间的内容（行内代码）不动。
fn dollar_delimiters(line: &str) -> String {
    if !line.contains('\\') {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + 4);
    let mut in_code = false;
    // 前一个字符是还没处理的反斜杠
    let mut escaped = false;
    for c in line.chars() {
        if in_code {
            out.push(c);
            in_code = c != '`';
            continue;
        }
        if escaped {
            escaped = false;
            match c {
                '[' | ']' => out.push_str("$$"),
                '(' | ')' => out.push('$'),
                _ => {
                    out.push('\\');
                    out.push(c);
                }
            }
        } else if c == '\\' {
            escaped = true;
        } else {
            in_code = c == '`';
            out.push(c);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

/// 段落的第一行以加粗的序号开头（`**1. 极限计算**：…`）时，把序号移到加粗外面；
/// 其余情况原样返回。
fn number_out_of_bold(line: &str, starts_paragraph: bool) -> String {
    if !starts_paragraph {
        return line.to_string();
    }
    let indent = line.len() - line.trim_start().len();
    let rest = &line[indent..];
    let Some(rest) = rest.strip_prefix("**") else {
        return line.to_string();
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let Some(number) = rest.get(..digits) else {
        return line.to_string();
    };
    let after_number = &rest[digits..];
    let Some(separator) = after_number.chars().next().filter(|c| *c == '.' || *c == ')') else {
        return line.to_string();
    };
    let Some(rest) = after_number[1..].strip_prefix(char::is_whitespace) else {
        return line.to_string();
    };
    let Some(close) = rest.find("**") else {
        return line.to_string();
    };
    let title = &rest[..close];
    if title.trim().is_empty() {
        return line.to_string();
    }
    format!(
        "{}{number}{separator} **{title}**{}",
        &line[..indent],
        &rest[close + 2..]
    )
}

#[cfg(test)]
mod tests {
    use super::for_display;

    /// 截图里那条回复的写法：序号在加粗里，公式独占一行但前后没有空行
    #[test]
    fn formulas_on_their_own_line_become_their_own_block() {
        let raw = "**1. 极限计算**：必考，如\n$$\\lim_{x\\to 0} x$$\n用泰勒展开。";
        assert_eq!(
            for_display(raw),
            "1. **极限计算**：必考，如\n\n$$\n\\lim_{x\\to 0} x\n$$\n\n用泰勒展开。"
        );
    }

    /// `$$` 各占一行的多行公式：开头、结尾的 `$$` 前后补空行，中间的内容不动
    #[test]
    fn fenced_formulas_are_separated_from_the_text() {
        let raw = "解得：\n$$\nx = \\frac{1}{2}\n$$\n代入上式。";
        assert_eq!(for_display(raw), "解得：\n\n$$\nx = \\frac{1}{2}\n$$\n\n代入上式。");
        // 前后本来就有空行的不再多加
        let spaced = "解得：\n\n$$\nx\n$$\n\n完。";
        assert_eq!(for_display(spaced), spaced);
        let adjacent = "文字\n$$\nx\n$$\n$$\ny\n$$\n文字";
        assert_eq!(for_display(adjacent), "文字\n\n$$\nx\n$$\n\n$$\ny\n$$\n\n文字");
    }

    /// `\[…\]`、`\(…\)` 换成美元符；行内代码里的不动；`\\` 后面的方括号不是公式
    #[test]
    fn bracket_delimiters_become_dollars() {
        let raw = "如 \\[x^2\\] 和 \\(y_1\\) 所示，代码 `\\[z\\]` 不动，路径 C:\\\\[data]。";
        let want = "如 $$x^2$$ 和 $y_1$ 所示，代码 `\\[z\\]` 不动，路径 C:\\\\[data]。";
        assert_eq!(for_display(raw), want);
    }

    /// 代码块里的内容一个字都不动
    #[test]
    fn code_blocks_are_left_alone() {
        let raw = "文字\n```tex\n\\[x\\]\n**1. a**：b\n$$\n$$\n```\n\\(y\\)";
        assert_eq!(for_display(raw), "文字\n```tex\n\\[x\\]\n**1. a**：b\n$$\n$$\n```\n$y$");
    }

    /// 加粗的序号只在段落的第一个位置才移出去；不是序号的加粗不动
    #[test]
    fn only_a_leading_bold_number_is_moved() {
        assert_eq!(for_display("**2) 导数与微分**：常出"), "2) **导数与微分**：常出");
        assert_eq!(for_display("**12. 极限**：常出"), "12. **极限**：常出");
        assert_eq!(for_display("前面有字 **1. a**：b"), "前面有字 **1. a**：b");
        assert_eq!(for_display("**注意**：这里"), "**注意**：这里");
        assert_eq!(for_display("第一行\n**1. a**：b"), "第一行\n**1. a**：b");
    }

    /// 没有这几种写法的文字只把 Windows 换行符统一成 `\n`，其余不变（末尾的换行也保留）
    #[test]
    fn other_text_passes_through_unchanged() {
        let raw = "## 标题\r\n\r\n- 一\n- 二\n\n```rust\nfn main() {}\n```\n\n行内 `code` 和 $x$。\n";
        assert_eq!(for_display(raw), raw.replace("\r\n", "\n"));
        assert_eq!(for_display(""), "");
    }
}

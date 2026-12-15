// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 零外部依赖、线性时间 Thompson NFA 正则引擎（供 `search` 工具可选正则模式使用）。
//!
//! 特性：
//! - 严格 $O(N \cdot M)$ 锁步状态机模拟，天然免疫 ReDoS 灾难性回溯；
//! - UTF-8 字符级匹配（中文与 Unicode 文本原生可用）；
//! - 支持常用检索语法：字面量、`.`、`^`、`$`、`\b`/`\B`、`\d`/`\D`/`\w`/`\W`/`\s`/`\S`、
//!   字符类 `[a-z0-9_]`/`[^...]`、分组 `(...)`/`(?:...)`、内联标志 `(?i)`/`(?-i)`、
//!   分支 `a|b`、量词 `*`/`+`/`?`/`{n}`/`{n,}`/`{n,m}`（含非贪婪后缀）；
//! - 内置模式长度、量词重复次数与 NFA 状态数硬上限，防止异常模式耗尽内存。

const MAX_PATTERN_CHARS: usize = 1024;
const MAX_NFA_STATES: usize = 4096;
const MAX_QUANTIFIER_REPEAT: usize = 128;

#[derive(Debug, Clone)]
pub(crate) struct Regex {
    insts: Vec<Inst>,
}

#[derive(Debug, Clone)]
enum Inst {
    Char(CharMatcher),
    Assert(Anchor),
    Split(usize, usize),
    Jump(usize),
    Match,
}

#[derive(Debug, Clone, Copy)]
enum Anchor {
    Start,
    End,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Debug, Clone)]
enum CharMatcher {
    Literal {
        ch: char,
        ci: bool,
    },
    Any,
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    Class {
        negated: bool,
        ci: bool,
        items: Vec<ClassItem>,
    },
}

#[derive(Debug, Clone)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

impl CharMatcher {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Literal { ch: target, ci } => chars_eq(ch, *target, *ci),
            Self::Any => ch != '\n',
            Self::Digit => ch.is_ascii_digit(),
            Self::NotDigit => !ch.is_ascii_digit(),
            Self::Word => is_word_char(ch),
            Self::NotWord => !is_word_char(ch),
            Self::Space => ch.is_whitespace(),
            Self::NotSpace => !ch.is_whitespace(),
            Self::Class { negated, ci, items } => {
                let hit = items.iter().any(|item| match item {
                    ClassItem::Single(c) => chars_eq(ch, *c, *ci),
                    ClassItem::Range(a, b) => {
                        if *ci {
                            let lc = to_lower_single(ch);
                            let la = to_lower_single(*a);
                            let lb = to_lower_single(*b);
                            (ch >= *a && ch <= *b) || (lc >= la && lc <= lb)
                        } else {
                            ch >= *a && ch <= *b
                        }
                    }
                    ClassItem::Digit => ch.is_ascii_digit(),
                    ClassItem::NotDigit => !ch.is_ascii_digit(),
                    ClassItem::Word => is_word_char(ch),
                    ClassItem::NotWord => !is_word_char(ch),
                    ClassItem::Space => ch.is_whitespace(),
                    ClassItem::NotSpace => !ch.is_whitespace(),
                });
                if *negated { !hit } else { hit }
            }
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn to_lower_single(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

fn chars_eq(a: char, b: char, ci: bool) -> bool {
    if !ci {
        return a == b;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(&b);
    }
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

#[derive(Debug, Clone)]
enum Expr {
    Empty,
    Matcher(CharMatcher),
    Assert(Anchor),
    Concat(Vec<Expr>),
    Alt(Vec<Expr>),
    Repeat {
        inner: Box<Expr>,
        min: usize,
        max: Option<usize>,
    },
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    ci: bool,
}

impl Parser {
    fn new(pattern: &str, ci: bool) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
            ci,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_all(&mut self) -> Result<Expr, String> {
        let expr = self.parse_alt()?;
        if let Some(ch) = self.peek() {
            return Err(format!("意外字符 '{ch}'（位置 {}）", self.pos));
        }
        Ok(expr)
    }

    fn parse_alt(&mut self) -> Result<Expr, String> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Expr::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Expr, String> {
        let mut seq = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ')' || ch == '|' {
                break;
            }
            if let Some(atom) = self.parse_quantified()? {
                seq.push(atom);
            }
        }
        match seq.len() {
            0 => Ok(Expr::Empty),
            1 => Ok(seq.pop().unwrap()),
            _ => Ok(Expr::Concat(seq)),
        }
    }

    fn parse_quantified(&mut self) -> Result<Option<Expr>, String> {
        let Some(atom) = self.parse_atom()? else {
            return Ok(None);
        };
        let mut expr = atom;
        loop {
            match self.peek() {
                Some('*') => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    expr = Expr::Repeat {
                        inner: Box::new(expr),
                        min: 0,
                        max: None,
                    };
                }
                Some('+') => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    expr = Expr::Repeat {
                        inner: Box::new(expr),
                        min: 1,
                        max: None,
                    };
                }
                Some('?') => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    expr = Expr::Repeat {
                        inner: Box::new(expr),
                        min: 0,
                        max: Some(1),
                    };
                }
                Some('{') => {
                    let (min, max) = self.parse_brace_quantifier()?;
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    expr = Expr::Repeat {
                        inner: Box::new(expr),
                        min,
                        max,
                    };
                }
                _ => break,
            }
        }
        Ok(Some(expr))
    }

    fn parse_brace_quantifier(&mut self) -> Result<(usize, Option<usize>), String> {
        let start = self.pos;
        self.next(); // consume '{'
        let min = self
            .parse_number()
            .ok_or_else(|| format!("非法量词 '{{...}}'（位置 {start}）"))?;
        if min > MAX_QUANTIFIER_REPEAT {
            return Err(format!(
                "量词重复次数 {min} 超过上限 {MAX_QUANTIFIER_REPEAT}"
            ));
        }
        match self.peek() {
            Some('}') => {
                self.next();
                Ok((min, Some(min)))
            }
            Some(',') => {
                self.next();
                if self.peek() == Some('}') {
                    self.next();
                    Ok((min, None))
                } else {
                    let max = self
                        .parse_number()
                        .ok_or_else(|| format!("非法量词上限（位置 {}）", self.pos))?;
                    if max > MAX_QUANTIFIER_REPEAT {
                        return Err(format!(
                            "量词重复次数 {max} 超过上限 {MAX_QUANTIFIER_REPEAT}"
                        ));
                    }
                    if max < min {
                        return Err(format!("量词下限 {min} 大于上限 {max}"));
                    }
                    if self.next() != Some('}') {
                        return Err(format!("量词缺少闭合 '}}'（位置 {start}）"));
                    }
                    Ok((min, Some(max)))
                }
            }
            _ => Err(format!("量词缺少闭合 '}}'（位置 {start}）")),
        }
    }

    fn parse_number(&mut self) -> Option<usize> {
        let mut digits = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                self.next();
            } else {
                break;
            }
        }
        if digits.is_empty() {
            None
        } else {
            digits.parse::<usize>().ok()
        }
    }

    fn parse_atom(&mut self) -> Result<Option<Expr>, String> {
        let ch = match self.next() {
            Some(c) => c,
            None => return Ok(None),
        };
        match ch {
            '*' | '+' | '?' | '{' => Err(format!("量词 '{ch}' 缺少作用对象（位置 {}）", self.pos)),
            '.' => Ok(Some(Expr::Matcher(CharMatcher::Any))),
            '^' => Ok(Some(Expr::Assert(Anchor::Start))),
            '$' => Ok(Some(Expr::Assert(Anchor::End))),
            '(' => self.parse_group(),
            '[' => Ok(Some(Expr::Matcher(self.parse_class()?))),
            '\\' => self.parse_escape(),
            other => Ok(Some(Expr::Matcher(CharMatcher::Literal {
                ch: other,
                ci: self.ci,
            }))),
        }
    }

    fn parse_group(&mut self) -> Result<Option<Expr>, String> {
        let open_pos = self.pos.saturating_sub(1);
        let saved_ci = self.ci;
        if self.peek() == Some('?') {
            self.next();
            match self.peek() {
                Some(':') => {
                    self.next();
                }
                Some('i') => {
                    self.next();
                    if self.peek() == Some(')') {
                        self.next();
                        self.ci = true;
                        return Ok(None);
                    } else if self.peek() == Some(':') {
                        self.next();
                        self.ci = true;
                    } else {
                        return Err(format!("不支持的分组标志（位置 {open_pos}）"));
                    }
                }
                Some('-') => {
                    self.next();
                    if self.next() != Some('i') {
                        return Err(format!("仅支持 (?i) 与 (?-i) 标志（位置 {open_pos}）"));
                    }
                    if self.peek() == Some(')') {
                        self.next();
                        self.ci = false;
                        return Ok(None);
                    } else if self.peek() == Some(':') {
                        self.next();
                        self.ci = false;
                    } else {
                        return Err(format!("不支持的分组标志（位置 {open_pos}）"));
                    }
                }
                _ => return Err(format!("不支持的 (?...) 分组语法（位置 {open_pos}）")),
            }
        }
        let inner = self.parse_alt()?;
        if self.next() != Some(')') {
            return Err(format!("未闭合的分组 '('（位置 {open_pos}）"));
        }
        self.ci = saved_ci;
        Ok(Some(inner))
    }

    fn parse_class(&mut self) -> Result<CharMatcher, String> {
        let open_pos = self.pos.saturating_sub(1);
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(ch) = self.next() else {
                return Err(format!("未闭合的字符类 '['（位置 {open_pos}）"));
            };
            if ch == ']' && !first {
                break;
            }
            first = false;

            if ch == '\\' {
                items.push(self.parse_class_escape()?);
                continue;
            }

            if self.peek() == Some('-') {
                // 检查是否是范围 a-z（若 '-' 后紧跟 ']' 则 '-' 是字面量）
                if self.chars.get(self.pos + 1).copied() != Some(']') {
                    self.next(); // consume '-'
                    let end = match self.next() {
                        Some('\\') => self.parse_class_escaped_char()?,
                        Some(c) => c,
                        None => return Err(format!("未闭合的字符类 '['（位置 {open_pos}）")),
                    };
                    if end < ch {
                        return Err(format!("字符类范围倒置 '{ch}-{end}'"));
                    }
                    items.push(ClassItem::Range(ch, end));
                    continue;
                }
            }
            items.push(ClassItem::Single(ch));
        }
        if items.is_empty() {
            return Err(format!("空字符类 '[]'（位置 {open_pos}）"));
        }
        Ok(CharMatcher::Class {
            negated,
            ci: self.ci,
            items,
        })
    }

    fn parse_class_escape(&mut self) -> Result<ClassItem, String> {
        let Some(c) = self.next() else {
            return Err("字符类末尾出现孤立转义 '\\'".into());
        };
        Ok(match c {
            'd' => ClassItem::Digit,
            'D' => ClassItem::NotDigit,
            'w' => ClassItem::Word,
            'W' => ClassItem::NotWord,
            's' => ClassItem::Space,
            'S' => ClassItem::NotSpace,
            'n' => ClassItem::Single('\n'),
            'r' => ClassItem::Single('\r'),
            't' => ClassItem::Single('\t'),
            other => ClassItem::Single(other),
        })
    }

    fn parse_class_escaped_char(&mut self) -> Result<char, String> {
        let Some(c) = self.next() else {
            return Err("字符类范围末尾出现孤立转义 '\\'".into());
        };
        Ok(match c {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            other => other,
        })
    }

    fn parse_escape(&mut self) -> Result<Option<Expr>, String> {
        let Some(c) = self.next() else {
            return Err("正则末尾出现孤立转义 '\\'".into());
        };
        let expr = match c {
            'd' => Expr::Matcher(CharMatcher::Digit),
            'D' => Expr::Matcher(CharMatcher::NotDigit),
            'w' => Expr::Matcher(CharMatcher::Word),
            'W' => Expr::Matcher(CharMatcher::NotWord),
            's' => Expr::Matcher(CharMatcher::Space),
            'S' => Expr::Matcher(CharMatcher::NotSpace),
            'b' => Expr::Assert(Anchor::WordBoundary),
            'B' => Expr::Assert(Anchor::NotWordBoundary),
            'n' => Expr::Matcher(CharMatcher::Literal {
                ch: '\n',
                ci: self.ci,
            }),
            'r' => Expr::Matcher(CharMatcher::Literal {
                ch: '\r',
                ci: self.ci,
            }),
            't' => Expr::Matcher(CharMatcher::Literal {
                ch: '\t',
                ci: self.ci,
            }),
            other => Expr::Matcher(CharMatcher::Literal {
                ch: other,
                ci: self.ci,
            }),
        };
        Ok(Some(expr))
    }
}

struct Compiler {
    insts: Vec<Inst>,
}

impl Compiler {
    fn new() -> Self {
        Self { insts: Vec::new() }
    }

    fn emit(&mut self, inst: Inst) -> Result<usize, String> {
        if self.insts.len() >= MAX_NFA_STATES {
            return Err(format!("正则编译状态数超过安全上限 {MAX_NFA_STATES}"));
        }
        let idx = self.insts.len();
        self.insts.push(inst);
        Ok(idx)
    }

    fn compile(&mut self, expr: &Expr) -> Result<(), String> {
        match expr {
            Expr::Empty => Ok(()),
            Expr::Matcher(m) => {
                self.emit(Inst::Char(m.clone()))?;
                Ok(())
            }
            Expr::Assert(a) => {
                self.emit(Inst::Assert(*a))?;
                Ok(())
            }
            Expr::Concat(seq) => {
                for e in seq {
                    self.compile(e)?;
                }
                Ok(())
            }
            Expr::Alt(branches) => {
                if branches.is_empty() {
                    return Ok(());
                }
                let mut jumps_to_end = Vec::new();
                for (idx, branch) in branches.iter().enumerate() {
                    let is_last = idx + 1 == branches.len();
                    if is_last {
                        self.compile(branch)?;
                    } else {
                        let split_idx = self.emit(Inst::Split(0, 0))?;
                        let left_start = self.insts.len();
                        self.compile(branch)?;
                        let jmp_idx = self.emit(Inst::Jump(0))?;
                        let right_start = self.insts.len();
                        self.insts[split_idx] = Inst::Split(left_start, right_start);
                        jumps_to_end.push(jmp_idx);
                    }
                }
                let end = self.insts.len();
                for jmp_idx in jumps_to_end {
                    self.insts[jmp_idx] = Inst::Jump(end);
                }
                Ok(())
            }
            Expr::Repeat { inner, min, max } => {
                for _ in 0..*min {
                    self.compile(inner)?;
                }
                match max {
                    None => {
                        let split_idx = self.emit(Inst::Split(0, 0))?;
                        let body_start = self.insts.len();
                        self.compile(inner)?;
                        self.emit(Inst::Jump(split_idx))?;
                        let after = self.insts.len();
                        self.insts[split_idx] = Inst::Split(body_start, after);
                    }
                    Some(max_n) => {
                        let optional = max_n.saturating_sub(*min);
                        for _ in 0..optional {
                            let split_idx = self.emit(Inst::Split(0, 0))?;
                            let body_start = self.insts.len();
                            self.compile(inner)?;
                            let after = self.insts.len();
                            self.insts[split_idx] = Inst::Split(body_start, after);
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

impl Regex {
    pub(crate) fn compile(pattern: &str, case_insensitive: bool) -> Result<Self, String> {
        if pattern.chars().count() > MAX_PATTERN_CHARS {
            return Err(format!("正则长度超过上限 {MAX_PATTERN_CHARS} 字符"));
        }
        let mut parser = Parser::new(pattern, case_insensitive);
        let ast = parser.parse_all()?;
        let mut compiler = Compiler::new();
        compiler.compile(&ast)?;
        compiler.emit(Inst::Match)?;
        Ok(Self {
            insts: compiler.insts,
        })
    }

    pub(crate) fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let n = self.insts.len();
        let mut curr: Vec<usize> = Vec::with_capacity(32);
        let mut next: Vec<usize> = Vec::with_capacity(32);
        let mut seen = vec![0u64; n];
        let mut epoch: u64 = 1;

        for pos in 0..=chars.len() {
            // 非锚定起点注入：每个位置都尝试从 NFA 起点 0 启动，
            // `^` 仅在 pos == 0 通过，`$` 仅在 pos == chars.len() 通过。
            self.add_state(0, pos, &chars, &mut curr, &mut seen, epoch);
            if curr.iter().any(|&pc| matches!(self.insts[pc], Inst::Match)) {
                return true;
            }
            if pos == chars.len() {
                break;
            }
            let ch = chars[pos];
            epoch += 1;
            next.clear();
            for &pc in &curr {
                if let Inst::Char(ref matcher) = self.insts[pc] {
                    if matcher.matches(ch) {
                        self.add_state(pc + 1, pos + 1, &chars, &mut next, &mut seen, epoch);
                    }
                }
            }
            std::mem::swap(&mut curr, &mut next);
            // 下一轮继续沿用同一 epoch 注入 state 0，不覆盖已到达的 curr 状态。
        }
        false
    }

    fn add_state(
        &self,
        start_pc: usize,
        pos: usize,
        chars: &[char],
        list: &mut Vec<usize>,
        seen: &mut [u64],
        epoch: u64,
    ) {
        let mut stack = vec![start_pc];
        while let Some(pc) = stack.pop() {
            if pc >= self.insts.len() || seen[pc] == epoch {
                continue;
            }
            seen[pc] = epoch;
            match self.insts[pc] {
                Inst::Jump(target) => stack.push(target),
                Inst::Split(a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                Inst::Assert(anchor) => {
                    let ok = match anchor {
                        Anchor::Start => pos == 0,
                        Anchor::End => pos == chars.len(),
                        Anchor::WordBoundary => is_word_boundary(chars, pos),
                        Anchor::NotWordBoundary => !is_word_boundary(chars, pos),
                    };
                    if ok {
                        stack.push(pc + 1);
                    }
                }
                Inst::Char(_) | Inst::Match => list.push(pc),
            }
        }
    }
}

fn is_word_boundary(chars: &[char], pos: usize) -> bool {
    let prev = pos
        .checked_sub(1)
        .and_then(|i| chars.get(i))
        .copied()
        .map(is_word_char)
        .unwrap_or(false);
    let curr = chars.get(pos).copied().map(is_word_char).unwrap_or(false);
    prev != curr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_anchors_classes_groups_alternation_and_quantifiers() {
        let re = Regex::compile(r"^pub\s+(async\s+)?fn\s+(foo|bar)_[0-9]{2,3}\b", false).unwrap();
        assert!(re.is_match("pub async fn foo_42(x: i32)"));
        assert!(re.is_match("pub fn bar_123()"));
        assert!(!re.is_match("  pub fn foo_42()"));
        assert!(!re.is_match("pub fn foo_1()"));
        assert!(!re.is_match("pub fn baz_42()"));
    }

    #[test]
    fn supports_case_insensitive_and_inline_flag() {
        let re_ci = Regex::compile(r"error_\d+", true).unwrap();
        assert!(re_ci.is_match("FATAL ERROR_404 occurred"));

        let re_cs = Regex::compile(r"Error_\d+", false).unwrap();
        assert!(re_cs.is_match("Error_404"));
        assert!(!re_cs.is_match("error_404"));

        let re_inline = Regex::compile(r"(?i)hello\s+world", false).unwrap();
        assert!(re_inline.is_match("HeLLo   WORLD"));
    }

    #[test]
    fn rejects_invalid_syntax_and_is_redos_safe() {
        assert!(Regex::compile("(unclosed", false).is_err());
        assert!(Regex::compile("[a-z", false).is_err());
        assert!(Regex::compile("[z-a]", false).is_err());
        assert!(Regex::compile("*invalid", false).is_err());
        assert!(Regex::compile("a{5,2}", false).is_err());
        assert!(Regex::compile("a{999}", false).is_err());
        assert!(Regex::compile("trailing\\", false).is_err());

        // 经典灾难回溯用例：Thompson NFA 必须在毫秒级线性结束
        let evil = Regex::compile(r"(a+)+b", false).unwrap();
        let input = "a".repeat(80);
        let started = std::time::Instant::now();
        assert!(!evil.is_match(&input));
        assert!(
            started.elapsed().as_millis() < 100,
            "Thompson NFA 必须在线性时间内完成"
        );
    }
}

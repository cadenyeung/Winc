//! Rust 测试代码块的行范围：测试属性（`#[test]` 等）标注的函数，以及精确的
//! `#[cfg(test)]` 标注的函数和模块。
//!
//! 按行返回测试代码所在的范围（行号从 0 起，升序且互不相接）。只处理 Rust 文档，跳过字符串、
//! 字符、注释和原始字符串中的文本；普通模块等块内的项也会扫描。`#[cfg(any(…, test))]` 这类
//! 仅在条件中提及 `test` 的属性，以及标注在结构体、`use` 等非函数/模块项上的 `#[cfg(test)]`
//! 都不会被当作测试代码块。
//!
//! 项从属性开始，直到 `;` 或配对的 `{…}` 结束。`#[cfg(test)] mod tests { … }` 会覆盖整个模块，
//! 不再逐个标记其中嵌套的测试项。

use std::ops::Range;

use super::Document;

/// 扫描的文档大小上限（字节）：更长的文档不显示测试底色。
///
/// 扫描需要整份文本的副本，过长的文档按编辑逐次重扫不划算。
const SCAN_LIMIT: usize = 2 << 20;

/// 块嵌套的最大扫描深度：更深的嵌套不再进入，避免异常文件导致栈溢出。
const MAX_DEPTH: usize = 128;

/// 视为测试属性的末段名称。
///
/// `tokio::test` 这类带路径的属性按末段匹配；`rstest` 等常用测试框架的属性也包含在内。
const TEST_ATTRIBUTES: [&str; 4] = ["test", "rstest", "test_case", "wasm_bindgen_test"];

/// 测试代码块的范围缓存。
#[derive(Debug, Default)]
pub(crate) struct RustTests {
    /// 扫描时的文档版本号。
    revision: u64,
    /// 扫描时的语言标识；从未扫描或已清除时为 `None`。
    language: Option<&'static str>,
    /// 测试代码块的行范围，升序且互不相接。
    ranges: Vec<Range<usize>>,
    /// 是否已经按当前主题设置插入过自动折叠；由读取/替换全文清空折叠时复位。
    pub(crate) folds_applied: bool,
}

impl Document {
    /// 按配置开关更新 Rust 测试代码块的行范围并管理自动折叠。
    ///
    /// `tint` 为测试代码块底色与文字淡化开关，`fold` 为自动折叠开关；两者都关闭、语言不是
    /// Rust、文档过大或以大文件方式打开时清除缓存和自动折叠。自动折叠只在刚启用时应用，
    /// 之后用户展开的块不会被重新折起。
    pub fn update_rust_tests(&mut self, tint: bool, fold: bool) {
        let language = self.highlighter.language().id;
        let valid = (tint || fold) && language == "rust" && !self.is_large();
        let within_limit = self
            .text
            .rope()
            .is_some_and(|rope| rope.len_bytes() <= SCAN_LIMIT);
        if !valid || !within_limit {
            self.clear_auto_folds();
            self.clear_rust_tests();
            return;
        }
        if !fold {
            self.clear_auto_folds();
        }
        let stale =
            self.rust_tests.language != Some(language) || self.rust_tests.revision != self.revision;
        if stale {
            let Some(rope) = self.text.rope() else {
                self.clear_auto_folds();
                self.clear_rust_tests();
                return;
            };
            let ranges = test_lines(&rope.to_string());
            self.rust_tests.revision = self.revision;
            self.rust_tests.language = Some(language);
            self.rust_tests.ranges = ranges;
        }
        if fold && !self.rust_tests.folds_applied {
            let ranges = self.rust_tests.ranges.clone();
            self.install_rust_test_folds(&ranges);
            self.rust_tests.folds_applied = true;
        }
    }

    /// 返回 Rust 测试代码块的行范围（行号从 0 起，升序且互不相接）。
    pub fn rust_test_lines(&self) -> &[Range<usize>] {
        &self.rust_tests.ranges
    }

    /// 返回第 `line` 行（从 0 起）是否属于 Rust 测试代码块。
    pub fn is_rust_test_line(&self, line: usize) -> bool {
        let ranges = &self.rust_tests.ranges;
        let index = ranges.partition_point(|range| range.end <= line);
        ranges
            .get(index)
            .is_some_and(|range| range.start <= line && line < range.end)
    }

    fn clear_rust_tests(&mut self) {
        if !self.rust_tests.ranges.is_empty()
            || self.rust_tests.language.is_some()
            || self.rust_tests.folds_applied
        {
            self.rust_tests = RustTests::default();
        }
    }

    /// 关闭自动折叠时移除由测试代码块自动插入的折叠块。
    fn clear_auto_folds(&mut self) {
        if self.rust_tests.folds_applied {
            self.remove_rust_test_folds();
            self.rust_tests.folds_applied = false;
        }
    }
}

/// 返回 Rust 源代码 `source` 中测试代码块的行范围，行号从 0 起，升序且互不相接。
fn test_lines(source: &str) -> Vec<Range<usize>> {
    let tokens = tokenize(source);
    let matching = matching_brackets(&tokens);
    let mut ranges = Vec::new();
    let mut scan = Scan {
        source,
        tokens: &tokens,
        matching: &matching,
        ranges: &mut ranges,
    };
    scan.range(0, tokens.len(), 0);
    merge_lines(ranges)
}

/// 一个词法单元。
#[derive(Debug, Clone, Copy)]
struct Token {
    /// 词法单元的种类。
    kind: Kind,
    /// 起止字节偏移。
    start: usize,
    /// 结束字节偏移。
    end: usize,
    /// 所在的行号（从 0 起）。
    line: usize,
}

/// 词法单元的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// 标识符或关键字。
    Ident,
    /// 单个标点符号。
    Punct(char),
    /// 字面量（字符串、字符、数字）。
    Literal,
}

/// 逐行扫描词法单元的状态。
struct Scan<'a> {
    /// 源文本，用于读取标识符。
    source: &'a str,
    /// 词法单元。
    tokens: &'a [Token],
    /// 每个括号与配对括号的下标。
    matching: &'a [usize],
    /// 收集到的行范围。
    ranges: &'a mut Vec<Range<usize>>,
}

/// 一个项的类别，用来决定属性是否会把它标成测试代码块。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    /// 函数（`fn`，可带 `pub`、`async`、`const` 等修饰）。
    Function,
    /// 模块（`mod`）。
    Module,
    /// 其他项（结构体、`use`、常量等）。
    Other,
}

/// 一个属性携带的测试含义。
#[derive(Debug, Clone, Copy, Default)]
struct AttributeFlags {
    /// 是否为 `#[test]`、`#[rstest]` 等测试属性（只对函数生效）。
    test: bool,
    /// 是否为精确的 `#[cfg(test)]`（对函数和模块生效）。
    cfg_test: bool,
}

/// 悬挂在一个项前面的属性。
#[derive(Debug, Clone, Copy)]
struct Attributes {
    /// 第一个属性所在的行。
    start_line: usize,
    /// 属性携带的测试含义。
    flags: AttributeFlags,
}

impl Attributes {
    /// 这组属性是否应把类别为 `kind` 的项标成测试代码块。
    fn marks(self, kind: ItemKind) -> bool {
        (self.flags.test && kind == ItemKind::Function)
            || (self.flags.cfg_test && matches!(kind, ItemKind::Function | ItemKind::Module))
    }
}

impl Scan<'_> {
    /// 扫描词法单元下标范围 `[start, end)`；`depth` 是当前块嵌套深度。
    fn range(&mut self, start: usize, end: usize, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut i = start;
        let mut pending: Option<Attributes> = None;
        while i < end {
            let token = self.tokens[i];
            if token.kind == Kind::Punct('#') {
                // 外层属性 `#[…]`：记下是否测试属性，留给紧随的项。
                if self.punct(i + 1, '[') {
                    let Some(close) = self.close_of(i + 1).filter(|&close| close < end) else {
                        break;
                    };
                    let flags = self.attribute_flags(i + 1, close);
                    match &mut pending {
                        Some(attrs) => {
                            attrs.flags.test |= flags.test;
                            attrs.flags.cfg_test |= flags.cfg_test;
                        }
                        None => {
                            pending = Some(Attributes {
                                start_line: token.line,
                                flags,
                            });
                        }
                    }
                    i = close + 1;
                    continue;
                }
                // 内层属性 `#![…]` 不属于后面的项，跳过。
                if self.punct(i + 1, '!')
                    && self.punct(i + 2, '[')
                    && let Some(close) = self.close_of(i + 2).filter(|&close| close < end)
                {
                    i = close + 1;
                    continue;
                }
            }
            if let Some(attrs) = pending.take() {
                let kind = self.item_kind(i, end);
                let (next, end_line, block) = self.item(i, end);
                let mark = attrs.marks(kind);
                if mark {
                    self.ranges.push(attrs.start_line..end_line + 1);
                }
                // 测试项已经覆盖整个块，不再深入；其他带属性的项（如普通模块）继续扫描内部。
                if !mark && let Some((open, close)) = block {
                    self.range(open + 1, close, depth + 1);
                }
                i = next;
                continue;
            }
            if token.kind == Kind::Punct('{')
                && let Some(close) = self.close_of(i).filter(|&close| close < end)
            {
                self.range(i + 1, close, depth + 1);
                i = close + 1;
                continue;
            }
            i += 1;
        }
    }

    /// `index` 处的词法单元是否为标点 `'c'`。
    fn punct(&self, index: usize, c: char) -> bool {
        self.tokens
            .get(index)
            .is_some_and(|token| token.kind == Kind::Punct(c))
    }

    /// 返回括号下标 `index` 的配对括号下标。
    fn close_of(&self, index: usize) -> Option<usize> {
        self.matching
            .get(index)
            .copied()
            .filter(|&close| close != usize::MAX)
    }

    /// 返回词法单元 `token` 的标识符文字。
    fn ident(&self, token: &Token) -> &str {
        &self.source[token.start..token.end]
    }

    /// 识别从 `start` 开始的一个项的类别：跳过 `pub`、`pub(…)` 和常见修饰后，看第一个
    /// 关键字是 `fn` 还是 `mod`；其余都按其他项处理。
    fn item_kind(&self, start: usize, end: usize) -> ItemKind {
        let mut j = start;
        if self
            .tokens
            .get(j)
            .is_some_and(|token| token.kind == Kind::Ident && self.ident(token) == "pub")
        {
            j += 1;
            if self.punct(j, '(')
                && let Some(close) = self.close_of(j).filter(|&close| close < end)
            {
                j = close + 1;
            }
        }
        while j < end {
            let token = self.tokens[j];
            if token.kind != Kind::Ident {
                return ItemKind::Other;
            }
            match self.ident(&token) {
                "fn" => return ItemKind::Function,
                "mod" => return ItemKind::Module,
                "async" | "unsafe" | "const" | "default" | "auto" => j += 1,
                "extern" => {
                    j += 1;
                    if j < end && self.tokens[j].kind == Kind::Literal {
                        j += 1;
                    }
                }
                _ => return ItemKind::Other,
            }
        }
        ItemKind::Other
    }

    /// 解析从 `start` 开始的一个项，返回下一个词法单元的下标、结束行，以及项体的花括号范围。
    fn item(&self, start: usize, end: usize) -> (usize, usize, Option<(usize, usize)>) {
        let mut j = start;
        while j < end {
            match self.tokens[j].kind {
                Kind::Punct(';') => return (j + 1, self.tokens[j].line, None),
                Kind::Punct('{') => {
                    let Some(close) = self.close_of(j).filter(|&close| close < end) else {
                        return (end, self.tokens[end - 1].line, None);
                    };
                    // `use a::{b, c};` 这类花括号后紧跟分号的不是项体，继续到分号为止。
                    if self.followed_by_semicolon(close, end) {
                        j = close + 1;
                        continue;
                    }
                    return (close + 1, self.tokens[close].line, Some((j, close)));
                }
                Kind::Punct('(') | Kind::Punct('[') => {
                    if let Some(close) = self.close_of(j).filter(|&close| close < end) {
                        j = close + 1;
                    } else {
                        j += 1;
                    }
                }
                Kind::Punct('}') => {
                    let end_line = if j > start {
                        self.tokens[j - 1].line
                    } else {
                        self.tokens[start].line
                    };
                    return (j, end_line, None);
                }
                _ => j += 1,
            }
        }
        let end_line = self.tokens[end.saturating_sub(1)].line;
        (end, end_line, None)
    }

    /// 括号对结束位置 `close` 后是否紧跟分号（`use` 树等分组）。
    fn followed_by_semicolon(&self, close: usize, end: usize) -> bool {
        close + 1 < end && self.tokens[close + 1].kind == Kind::Punct(';')
    }

    /// 解析属性 `#[…]`（方括号下标 `open..=close`）的测试含义。
    ///
    /// 测试属性按路径末段匹配；`cfg` 只有完整写作 `#[cfg(test)]` 才算，`#[cfg(any(…, test))]`
    /// 这种条件中出现 `test` 的属性不算。
    fn attribute_flags(&self, open: usize, close: usize) -> AttributeFlags {
        let inner = &self.tokens[open + 1..close];
        let Some(first) = inner.first() else {
            return AttributeFlags::default();
        };
        if first.kind != Kind::Ident {
            return AttributeFlags::default();
        }
        let mut path = vec![self.ident(first)];
        let mut i = 1;
        while i + 2 < inner.len()
            && inner[i].kind == Kind::Punct(':')
            && inner[i + 1].kind == Kind::Punct(':')
            && inner[i + 2].kind == Kind::Ident
        {
            path.push(self.ident(&inner[i + 2]));
            i += 3;
        }
        if let Some(&last) = path.last()
            && TEST_ATTRIBUTES.contains(&last)
        {
            return AttributeFlags {
                test: true,
                cfg_test: false,
            };
        }
        if path.as_slice() == ["cfg"] {
            let cfg_test = inner.len() == i + 3
                && inner[i].kind == Kind::Punct('(')
                && inner[i + 1].kind == Kind::Ident
                && self.ident(&inner[i + 1]) == "test"
                && inner[i + 2].kind == Kind::Punct(')');
            return AttributeFlags {
                test: false,
                cfg_test,
            };
        }
        AttributeFlags::default()
    }
}

/// 合并相交或相邻的行范围。
fn merge_lines(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

/// 返回与括号配对的括号下标；没有配对的括号为 `usize::MAX`。
fn matching_brackets(tokens: &[Token]) -> Vec<usize> {
    let mut matching = vec![usize::MAX; tokens.len()];
    let mut stack: Vec<(char, usize)> = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let Kind::Punct(open) = token.kind else {
            continue;
        };
        let close = match open {
            '(' => ')',
            '[' => ']',
            '{' => '}',
            ')' | ']' | '}' => {
                if let Some((expected, at)) = stack.last().copied()
                    && expected == open
                {
                    stack.pop();
                    matching[at] = i;
                    matching[i] = at;
                }
                continue;
            }
            _ => continue,
        };
        stack.push((close, i));
    }
    matching
}

/// 把 Rust 源代码切分成标识符、标点和字面量；跳过空白和注释。
fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let (mut i, mut line) = (0usize, 0usize);
    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                i += 1;
                line += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 1usize;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => {
                let start = i;
                let start_line = line;
                if let Some(end) = literal_end(source, i, &mut line) {
                    tokens.push(Token {
                        kind: Kind::Literal,
                        start,
                        end,
                        line: start_line,
                    });
                    i = end;
                } else if is_ident_start(byte) {
                    i += 1;
                    while i < bytes.len() && is_ident_continue(bytes[i]) {
                        i += 1;
                    }
                    tokens.push(Token {
                        kind: Kind::Ident,
                        start,
                        end: i,
                        line,
                    });
                } else if byte.is_ascii_digit() {
                    i += 1;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    tokens.push(Token {
                        kind: Kind::Literal,
                        start,
                        end: i,
                        line,
                    });
                } else {
                    let ch = source[start..].chars().next().unwrap_or('\0');
                    i += ch.len_utf8().max(1);
                    tokens.push(Token {
                        kind: Kind::Punct(ch),
                        start,
                        end: i,
                        line,
                    });
                }
            }
        }
    }
    tokens
}

/// 若 `source[i..]` 以字符串、字符或原始字符串字面量开头，返回其结束字节下标并推进行号；
/// 否则返回 `None`。
fn literal_end(source: &str, i: usize, line: &mut usize) -> Option<usize> {
    let bytes = source.as_bytes();
    // 原始字符串：`r"…"`、`r#"…"#`、`br#"…"#`、`cr#"…"#`。
    let raw_prefix = match bytes[i] {
        b'r' => 1,
        b'b' | b'c' if bytes.get(i + 1) == Some(&b'r') => 2,
        _ => 0,
    };
    if raw_prefix != 0 {
        let mut at = i + raw_prefix;
        let mut hashes = 0usize;
        while bytes.get(at) == Some(&b'#') {
            hashes += 1;
            at += 1;
        }
        if bytes.get(at) == Some(&b'"') {
            let start = at + 1;
            let mut j = start;
            while j < bytes.len() {
                if bytes[j] == b'"'
                    && bytes
                        .get(j + 1..j + 1 + hashes)
                        .is_some_and(|rest| rest.iter().all(|&b| b == b'#'))
                {
                    *line += bytes[start..j].iter().filter(|&&b| b == b'\n').count();
                    return Some(j + 1 + hashes);
                }
                j += 1;
            }
            *line += bytes[start..].iter().filter(|&&b| b == b'\n').count();
            return Some(bytes.len());
        }
    }
    // 普通字符串（含 `b"…"`、`c"…"`）。
    let quote = match bytes[i] {
        b'"' => Some(i),
        b'b' | b'c' if bytes.get(i + 1) == Some(&b'"') => Some(i + 1),
        _ => None,
    };
    if let Some(start) = quote {
        let mut j = start + 1;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => {
                    if bytes.get(j + 1) == Some(&b'\n') {
                        *line += 1;
                    }
                    j += 2;
                }
                b'"' => return Some(j + 1),
                b'\n' => {
                    *line += 1;
                    j += 1;
                }
                _ => j += 1,
            }
        }
        return Some(bytes.len());
    }
    // 字符字面量；`'a` 这样的生命周期按字面量跳过，避免其中的名字被识别为标识符。
    if bytes[i] == b'\'' {
        if bytes.get(i + 1) == Some(&b'\\') {
            let mut j = i + 2;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                } else if bytes[j] == b'\'' {
                    return Some(j + 1);
                } else if bytes[j] == b'\n' {
                    *line += 1;
                    j += 1;
                } else {
                    j += 1;
                }
            }
            return Some(bytes.len());
        }
        let next = source.get(i + 1..)?.chars().next()?;
        let after = i + 1 + next.len_utf8();
        if bytes.get(after) == Some(&b'\'') {
            return Some(after + 1);
        }
        let mut j = i + 1;
        while j < bytes.len() && is_ident_continue(bytes[j]) {
            j += 1;
        }
        return Some(j);
    }
    None
}

/// 是否为标识符的起始字节（非 ASCII 字节一并视为标识符的一部分）。
fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

/// 是否为标识符的后续字节。
fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(source: &str) -> Vec<Range<usize>> {
        test_lines(source)
    }

    #[test]
    fn test_attribute_marks_the_function_block() {
        let source = "\
fn helper() {
    work();
}

#[test]
fn adds_numbers() {
    assert_eq!(1 + 1, 2);
}

fn after() {}
";
        assert_eq!(lines(source), vec![4..8]);
    }

    #[test]
    fn cfg_test_module_marks_the_whole_block() {
        let source = "\
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(1, 1), 2);
    }
}
";
        assert_eq!(lines(source), vec![4..13]);
    }

    #[test]
    fn nested_tests_in_a_regular_module_are_found() {
        let source = "\
mod outer {
    pub fn f() {}

    #[test]
    fn works() {
        f();
    }
}
";
        assert_eq!(lines(source), vec![3..7]);
    }

    #[test]
    fn qualified_and_extra_test_attributes_are_recognized() {
        let source = "\
#[tokio::test]
async fn async_test() {}

#[rstest]
fn parameterized() {}

#[should_panic]
fn not_a_test() {}
";
        assert_eq!(lines(source), vec![0..2, 3..5]);
    }

    #[test]
    fn cfg_test_marks_only_functions_and_modules() {
        let source = "\
#[cfg(test)]
use super::*;

#[cfg(test)]
fn helper() {}

#[cfg(test)]
mod tests {
    use super::*;
}
";
        assert_eq!(lines(source), vec![3..5, 6..10]);
    }

    #[test]
    fn test_words_in_comments_and_strings_are_ignored() {
        let source = r###"
// #[test]
// fn commented() {}
/* #[cfg(test)] mod commented { } */
const TEXT: &str = "#[test] fn in_string() {}";
const RAW: &str = r##"#[test]
fn in_raw_string() {}"##;
const CH: char = '#';
"###;
        assert_eq!(lines(source), Vec::<Range<usize>>::new());
    }

    #[test]
    fn multiple_attributes_start_at_the_first_one() {
        let source = "\
#[allow(dead_code)]
#[test]
#[ignore]
fn skipped() {}
";
        assert_eq!(lines(source), vec![0..4]);
    }

    #[test]
    fn cfg_any_with_test_and_cfg_test_on_structs_are_ignored() {
        let source = "\
#[derive(Clone, Copy)]
pub struct EditorState {
    scene: Stored<SceneHandle>,
    #[cfg(any(not(feature = \"myth-viewport\"), test))]
    viewport_state: Stored<Option<(u64, u64)>>,
    myth_viewport: Stored<Option<MythViewportCache>>,
    #[cfg(test)]
    focused_scope: Signal<Option<Scope>>,
}

#[cfg(test)]
use super::*;

#[cfg(test)]
struct TestOnly {
    field: u8,
}

#[cfg(test)]
fn helper_only_in_tests() {}

#[test]
fn normal() {}
";
        assert_eq!(lines(source), vec![18..20, 21..23]);
    }

    #[test]
    fn multiline_use_tree_does_not_hide_following_tests() {
        let source = "\
mod outer {
    #[cfg(test)]
    use std::{
        collections::HashMap,
        sync::Arc,
    };

    #[test]
    fn works() {}
}
";
        assert_eq!(lines(source), vec![7..9]);
    }
}

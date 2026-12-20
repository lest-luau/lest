//! Minimal Luau lexer for extracting static `require("...")` string literals.
//!
//! Skips line comments (`--`), block comments (`--[=*[...]=*]`), string
//! literals (quoted, escaped, long, and backtick), and member accesses
//! (`obj.require("x")` / `obj:require("x")`, including across whitespace or
//! comments). Only matches `require` calls whose argument is a single static
//! string literal followed immediately by `)` (or a bare string literal call
//! like `require "./foo"` / `require [[./foo]]`).

use super::ScannedRequire;

/// Scans Luau `source` for statically resolvable `require` string literals,
/// returning each decoded specifier along with its 1-based line number.
pub fn scan_requires_spanned(source: &str) -> Vec<ScannedRequire> {
    let mut lexer = Lexer::new(source);
    let mut out = Vec::new();
    let mut prev_was_member = false;
    let mut prev_was_require = false;
    let mut require_line = 1;

    while let Some(tok) = lexer.next_token() {
        match tok {
            Token::Dot | Token::Colon => {
                prev_was_member = true;
                prev_was_require = false;
            }
            Token::Ident { text, line } => {
                if text == "require" && !prev_was_member {
                    prev_was_require = true;
                    require_line = line;
                } else {
                    prev_was_require = false;
                }
                prev_was_member = false;
            }
            Token::String { value, .. } if prev_was_require => {
                // Bare string call: `require "./foo"` or `require [[./foo]]`.
                out.push(ScannedRequire {
                    spec: value,
                    line: require_line,
                });
                prev_was_member = false;
                prev_was_require = false;
            }
            Token::LParen if prev_was_require => {
                // Parenthesized call: must be `(` <static string literal> `)`.
                // Anything else (`require("./a" .. b)`) is dynamic and skipped.
                let next = lexer.next_token();
                match next {
                    Some(Token::String { value, .. }) => {
                        if matches!(lexer.peek_token(), Some(Token::RParen)) {
                            let _ = lexer.next_token();
                            out.push(ScannedRequire {
                                spec: value,
                                line: require_line,
                            });
                        }
                        prev_was_member = false;
                        prev_was_require = false;
                    }
                    Some(other) => {
                        prev_was_member = matches!(other, Token::Dot | Token::Colon);
                        prev_was_require = matches!(
                            other,
                            Token::Ident {
                                text: "require",
                                ..
                            }
                        );
                        if prev_was_require {
                            require_line = match other {
                                Token::Ident { line, .. } => line,
                                _ => require_line,
                            };
                        }
                    }
                    None => break,
                }
            }
            _ => {
                prev_was_member = false;
                prev_was_require = false;
            }
        }
    }

    out
}

#[derive(Debug, Clone)]
enum Token<'a> {
    Ident { text: &'a str, line: usize },
    String { value: String },
    Dot,
    Colon,
    LParen,
    RParen,
    Other,
}

struct Lexer<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> Lexer<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn peek_token(&self) -> Option<Token<'a>> {
        let mut clone = Self {
            source: self.source,
            bytes: self.bytes,
            pos: self.pos,
            line: self.line,
        };
        clone.next_token()
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while self.pos < self.bytes.len() {
                match self.bytes[self.pos] {
                    b' ' | b'\t' | b'\x0c' | b'\x0b' => self.pos += 1,
                    b'\r' => {
                        self.pos += 1;
                        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                            self.pos += 1;
                        }
                        self.line += 1;
                    }
                    b'\n' => {
                        self.pos += 1;
                        self.line += 1;
                    }
                    _ => break,
                }
            }
            if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'-'
                && self.bytes[self.pos + 1] == b'-'
            {
                self.pos += 2;
                if let Some(level) = self.match_long_open() {
                    self.read_long_body(level);
                } else {
                    while self.pos < self.bytes.len()
                        && self.bytes[self.pos] != b'\n'
                        && self.bytes[self.pos] != b'\r'
                    {
                        self.pos += 1;
                    }
                }
                continue;
            }
            break;
        }
    }

    fn match_long_open(&mut self) -> Option<usize> {
        let start = self.pos;
        if start >= self.bytes.len() || self.bytes[start] != b'[' {
            return None;
        }
        let mut i = start + 1;
        let mut level = 0;
        while i < self.bytes.len() && self.bytes[i] == b'=' {
            level += 1;
            i += 1;
        }
        if i < self.bytes.len() && self.bytes[i] == b'[' {
            self.pos = i + 1;
            Some(level)
        } else {
            None
        }
    }

    fn read_long_body(&mut self, level: usize) -> Option<String> {
        // Luau ignores a single newline immediately after the opening `[=*[`.
        if self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'\r' {
                self.pos += 1;
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                    self.pos += 1;
                }
                self.line += 1;
            } else if self.bytes[self.pos] == b'\n' {
                self.pos += 1;
                self.line += 1;
            }
        }
        let content_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b']' {
                let close_start = self.pos;
                let mut i = self.pos + 1;
                let mut eq = 0;
                while i < self.bytes.len() && self.bytes[i] == b'=' {
                    eq += 1;
                    i += 1;
                }
                if eq == level && i < self.bytes.len() && self.bytes[i] == b']' {
                    let s = &self.source[content_start..close_start];
                    self.pos = i + 1;
                    return Some(s.to_string());
                }
            }
            if b == b'\r' {
                self.pos += 1;
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                    self.pos += 1;
                }
                self.line += 1;
            } else if b == b'\n' {
                self.pos += 1;
                self.line += 1;
            } else {
                self.pos += 1;
            }
        }
        None
    }

    fn read_quoted_string(&mut self, quote: u8) -> Option<String> {
        self.pos += 1; // opening quote
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == quote {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\n' || b == b'\r' {
                // Unterminated quoted string.
                return None;
            }
            if b == b'\\' {
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return None;
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'a' => out.push('\x07'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'v' => out.push('\x0b'),
                    b'\\' => out.push('\\'),
                    b'"' => out.push('"'),
                    b'\'' => out.push('\''),
                    b'\r' => {
                        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                            self.pos += 1;
                        }
                        self.line += 1;
                        out.push('\n');
                    }
                    b'\n' => {
                        self.line += 1;
                        out.push('\n');
                    }
                    b'z' => {
                        while self.pos < self.bytes.len() {
                            match self.bytes[self.pos] {
                                b' ' | b'\t' | b'\x0c' | b'\x0b' => self.pos += 1,
                                b'\r' => {
                                    self.pos += 1;
                                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n'
                                    {
                                        self.pos += 1;
                                    }
                                    self.line += 1;
                                }
                                b'\n' => {
                                    self.pos += 1;
                                    self.line += 1;
                                }
                                _ => break,
                            }
                        }
                    }
                    b'x' => {
                        if self.pos + 2 <= self.bytes.len()
                            && let Ok(hex) =
                                std::str::from_utf8(&self.bytes[self.pos..self.pos + 2])
                                    .map(|s| u8::from_str_radix(s, 16))
                            && let Ok(byte) = hex
                        {
                            out.push(byte as char);
                            self.pos += 2;
                        }
                    }
                    b'u' => {
                        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'{' {
                            self.pos += 1;
                            let start = self.pos;
                            while self.pos < self.bytes.len() && self.bytes[self.pos] != b'}' {
                                self.pos += 1;
                            }
                            if self.pos < self.bytes.len() {
                                if let Ok(hex) = std::str::from_utf8(&self.bytes[start..self.pos])
                                    && let Some(ch) =
                                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                                {
                                    out.push(ch);
                                }
                                self.pos += 1;
                            }
                        }
                    }
                    d if d.is_ascii_digit() => {
                        let mut val = u32::from(d - b'0');
                        let mut count = 1;
                        while count < 3
                            && self.pos < self.bytes.len()
                            && self.bytes[self.pos].is_ascii_digit()
                        {
                            val = val * 10 + u32::from(self.bytes[self.pos] - b'0');
                            self.pos += 1;
                            count += 1;
                        }
                        if val <= 255 {
                            out.push(val as u8 as char);
                        }
                    }
                    other => out.push(other as char),
                }
                continue;
            }
            let ch_len = self.source[self.pos..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            out.push_str(&self.source[self.pos..self.pos + ch_len]);
            self.pos += ch_len;
        }
        None
    }

    fn read_backtick_string(&mut self) -> Option<String> {
        self.pos += 1; // opening backtick
        let mut out = String::new();
        let mut is_dynamic = false;
        let mut brace_depth = 0usize;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if brace_depth > 0 {
                if b == b'{' {
                    brace_depth += 1;
                } else if b == b'}' {
                    brace_depth -= 1;
                } else if b == b'\n' {
                    self.line += 1;
                }
                self.pos += 1;
                continue;
            }
            if b == b'`' {
                self.pos += 1;
                return (!is_dynamic).then_some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                if self.pos < self.bytes.len() {
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'\\' => out.push('\\'),
                        b'`' => out.push('`'),
                        b'{' => out.push('{'),
                        other => out.push(other as char),
                    }
                }
                continue;
            }
            if b == b'{' {
                is_dynamic = true;
                brace_depth = 1;
                self.pos += 1;
                continue;
            }
            if b == b'\n' {
                self.line += 1;
            }
            let ch_len = self.source[self.pos..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            out.push_str(&self.source[self.pos..self.pos + ch_len]);
            self.pos += ch_len;
        }
        None
    }

    fn next_token(&mut self) -> Option<Token<'a>> {
        self.skip_ws_and_comments();
        if self.pos >= self.bytes.len() {
            return None;
        }
        let b = self.bytes[self.pos];
        let line = self.line;

        if b == b'.' {
            self.pos += 1;
            return Some(Token::Dot);
        }
        if b == b':' {
            self.pos += 1;
            return Some(Token::Colon);
        }
        if b == b'(' {
            self.pos += 1;
            return Some(Token::LParen);
        }
        if b == b')' {
            self.pos += 1;
            return Some(Token::RParen);
        }
        if b == b'"' || b == b'\'' {
            return match self.read_quoted_string(b) {
                Some(value) => Some(Token::String { value }),
                None => Some(Token::Other),
            };
        }
        if b == b'`' {
            return match self.read_backtick_string() {
                Some(value) => Some(Token::String { value }),
                None => Some(Token::Other),
            };
        }
        if b == b'[' {
            if let Some(level) = self.match_long_open() {
                return match self.read_long_body(level) {
                    Some(value) => Some(Token::String { value }),
                    None => Some(Token::Other),
                };
            }
            self.pos += 1;
            return Some(Token::Other);
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = self.pos;
            self.pos += 1;
            while self.pos < self.bytes.len()
                && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
            {
                self.pos += 1;
            }
            return Some(Token::Ident {
                text: &self.source[start..self.pos],
                line,
            });
        }

        // Advance one full UTF-8 character.
        let ch_len = self.source[self.pos..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        self.pos += ch_len;
        Some(Token::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(src: &str) -> Vec<(String, usize)> {
        scan_requires_spanned(src)
            .into_iter()
            .map(|r| (r.spec, r.line))
            .collect()
    }

    #[test]
    fn skips_comments_strings_and_member_access() {
        let src = r#"
            -- require("./commented")
            --[[
                require("./block-commented")
            ]]
            local s = 'require("./in-string")'
            local t = [[require("./in-long-string")]]
            local u = obj . require("./spaced-dot")
            local v = obj : require("./spaced-colon")
            local w = require("./dynamic" .. suffix)
            local real = require("./real")
            local long = require([=[./long]=])
            local bt = require(`./backtick`)
            local interp = require(`./{name}`)
        "#;
        assert_eq!(
            specs(src),
            vec![
                ("./real".to_string(), 11),
                ("./long".to_string(), 12),
                ("./backtick".to_string(), 13),
            ]
        );
    }

    #[test]
    fn decodes_escaped_quotes_and_unicode() {
        let src = "local a = require(\"./a\\\"b\\x2fc\")\nlocal b = require('./it\\'s')";
        assert_eq!(
            specs(src),
            vec![("./a\"b/c".to_string(), 1), ("./it's".to_string(), 2),]
        );
    }
}

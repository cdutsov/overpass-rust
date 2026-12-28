//! Tokenizer for Overpass QL.

use anyhow::{Result, bail};
use std::str::Chars;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    /// Identifier or bare word (`node`, `out`, `name`, `addr:street` parts).
    Word(String),
    /// Quoted string, escapes already decoded.
    Str(String),
    /// Number literal kept verbatim.
    Num(String),
    /// Punctuation or operator.
    P(&'static str),
    /// Any other single character (non-ASCII or unknown punctuation); only
    /// valid inside quotes, so the parser rejects it.
    Other(String),
    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub line: usize,
}

const PUNCT: &[&str] = &[
    "->", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "::", "(", ")", "[", "]", "{", "}", ";",
    ",", ".", ":", "=", "~", "!", "<", ">", "+", "-", "*", "/", "%", "?", "|",
];

/// The whitespace of C `isspace`. Other Unicode spaces are not whitespace in QL.
const SPACE: &[char] = &[' ', '\t', '\n', '\r', '\u{0b}', '\u{0c}'];

pub fn tokenize(src: &str) -> Result<Vec<Token>> {
    let mut lexer = Lexer { rest: src, line: 1 };
    let mut out = Vec::new();
    loop {
        lexer.skip_space();
        let line = lexer.line;
        let tok = lexer.token(&out)?;
        let end = tok == Tok::Eof;
        out.push(Token { tok, line });
        if end {
            return Ok(out);
        }
    }
}

struct Lexer<'a> {
    rest: &'a str,
    line: usize,
}

impl<'a> Lexer<'a> {
    /// Takes the next `len` bytes and counts their line breaks.
    fn take(&mut self, len: usize) -> &'a str {
        let (text, rest) = self.rest.split_at(len);
        self.line += text.matches('\n').count();
        self.rest = rest;
        text
    }

    /// Skips whitespace and comments. A comment without an end takes the rest, as in Overpass API.
    fn skip_space(&mut self) {
        loop {
            let s = self.rest;
            let len = if s.starts_with("//") {
                s.find('\n').unwrap_or(s.len())
            } else if let Some(comment) = s.strip_prefix("/*") {
                comment.find("*/").map_or(s.len(), |n| n + 4)
            } else {
                s.len() - s.trim_start_matches(SPACE).len()
            };
            if len == 0 {
                return;
            }
            self.take(len);
        }
    }

    fn token(&mut self, prev: &[Token]) -> Result<Tok> {
        let Some(c) = self.rest.chars().next() else {
            return Ok(Tok::Eof);
        };
        Ok(match c {
            '"' | '\'' => Tok::Str(self.string(c)?),
            '0'..='9' => Tok::Num(self.number()),
            '-' if self.rest[1..].starts_with(|d: char| d.is_ascii_digit() || d == '.')
                && number_context(prev) =>
            {
                Tok::Num(self.number())
            }
            'a'..='z' | 'A'..='Z' | '_' => Tok::Word(self.word()),
            _ => self.punct(c),
        })
    }

    fn string(&mut self, quote: char) -> Result<String> {
        let mut chars = self.rest[1..].chars();
        let mut s = String::new();
        loop {
            match chars.next() {
                Some('\\') => s.extend(escape(&mut chars)?),
                Some(c) if c == quote => break,
                Some(c) => s.push(c),
                None => bail!("line {}: unterminated string", self.line),
            }
        }
        self.take(self.rest.len() - chars.as_str().len());
        Ok(s)
    }

    /// C++ number token: [0-9]+ ("." [0-9]*)? ("e" "-"? [0-9]*)?, or a leading "-" followed by the same with
    /// optional integer digits.
    fn number(&mut self) -> String {
        let mut end = skip_digits(self.rest.strip_prefix('-').unwrap_or(self.rest));
        if let Some(s) = end.strip_prefix('.') {
            end = skip_digits(s);
        }
        if let Some(s) = end.strip_prefix('e') {
            end = skip_digits(s.strip_prefix('-').unwrap_or(s));
        }
        self.take(self.rest.len() - end.len()).to_string()
    }

    fn word(&mut self) -> String {
        let end = self
            .rest
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
        self.take(self.rest.len() - end.len()).to_string()
    }

    fn punct(&mut self, c: char) -> Tok {
        match PUNCT.iter().find(|p| self.rest.starts_with(**p)) {
            Some(p) => {
                self.take(p.len());
                Tok::P(p)
            }
            None => Tok::Other(self.take(c.len_utf8()).to_string()),
        }
    }
}

fn skip_digits(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_ascii_digit())
}

/// The character of an escape sequence, without its backslash. None at the end of the query.
fn escape(chars: &mut Chars) -> Result<Option<char>> {
    Ok(match chars.next() {
        Some('n') => Some('\n'),
        Some('t') => Some('\t'),
        Some('u') => Some(code_point(chars)?),
        other => other,
    })
}

/// One to four hex digits, greedy.
fn code_point(chars: &mut Chars) -> Result<char> {
    let s = chars.as_str();
    let len = s.bytes().take(4).take_while(u8::is_ascii_hexdigit).count();
    let v = u32::from_str_radix(&s[..len], 16).unwrap_or(0);
    if v < 0x20 {
        bail!("line 0: parse error: Invalid UTF-8 character (value below 32) in escape sequence.");
    }
    *chars = s[len..].chars();
    Ok(char::from_u32(v).unwrap_or('\u{fffd}'))
}

/// A leading minus starts a number only where an operand is expected.
fn number_context(prev: &[Token]) -> bool {
    match prev.last().map(|t| &t.tok) {
        None => true,
        Some(Tok::P(p)) => !matches!(*p, ")" | "]"),
        Some(Tok::Num(_)) | Some(Tok::Str(_)) | Some(Tok::Word(_)) | Some(Tok::Other(_)) => false,
        Some(Tok::Eof) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(src: &str) -> Vec<Tok> {
        let mut toks: Vec<Tok> = tokenize(src).unwrap().into_iter().map(|t| t.tok).collect();
        assert_eq!(toks.pop(), Some(Tok::Eof), "{src}");
        toks
    }

    #[test]
    fn numbers() {
        for n in [
            "7", "007", "1.", "1.5", "1e", "1e-", "1.5e-3", "-5", "-.5", "-.", "-.e2",
        ] {
            assert_eq!(toks(n), [Tok::Num(n.into())], "{n}");
        }
        let num = |s: &str| Tok::Num(s.into());
        assert_eq!(toks("1E5"), [num("1"), Tok::Word("E5".into())]);
        assert_eq!(toks(".5"), [Tok::P("."), num("5")]);
        assert_eq!(toks("1.2.3"), [num("1.2"), Tok::P("."), num("3")]);
        // After an operand the minus is an operator.
        assert_eq!(toks("2-1"), [num("2"), Tok::P("-"), num("1")]);
        assert_eq!(toks("(2)-1")[3..], [Tok::P("-"), num("1")]);
        assert_eq!(toks("2*-1")[1..], [Tok::P("*"), num("-1")]);
    }

    #[test]
    fn strings() {
        for (src, want) in [
            (r#""it's""#, "it's"),
            (r#"'say "hi"'"#, "say \"hi\""),
            (r#""a\nb\tc\q\"\\""#, "a\nb\tcq\"\\"),
            (r#""\u41\u00e9x\u20ac5\ud800""#, "Aéx€5\u{fffd}"),
            ("\"é\\é\"", "éé"),
        ] {
            assert_eq!(toks(src), [Tok::Str(want.into())], "{src}");
        }
        for src in ["\n\"a", "\n\"a\n\\", "\n'\\'"] {
            assert_eq!(
                tokenize(src).unwrap_err().to_string(),
                "line 2: unterminated string",
                "{src}"
            );
        }
        for src in [r#""\u1f""#, r#""\ux""#, r#""\u"#] {
            assert!(
                tokenize(src)
                    .unwrap_err()
                    .to_string()
                    .starts_with("line 0: parse error: Invalid UTF-8"),
                "{src}"
            );
        }
    }

    #[test]
    fn spaces_comments_and_punctuation() {
        let p = |l: &[&'static str]| l.iter().map(|p| Tok::P(p)).collect::<Vec<_>>();
        assert_eq!(
            toks(":::!~<<=->"),
            p(&["::", ":", "!", "~", "<<", "=", "->"])
        );
        assert_eq!(
            toks("( /* ) */ ; // )\n)/**/\r\t\x0b\x0c]/*/ ["),
            p(&["(", ";", ")", "]"])
        );
        assert_eq!(
            toks("caf\u{e9}\u{a0}&"),
            [
                Tok::Word("caf".into()),
                Tok::Other("é".into()),
                Tok::Other("\u{a0}".into()),
                Tok::Other("&".into())
            ]
        );
    }

    #[test]
    fn lines() {
        for (src, want) in [
            ("a\nb // c\n\nd", vec![1, 2, 4, 4]),
            ("/* \n */ a /* \n", vec![2, 3]),
            ("'x\ny' a", vec![1, 2, 2]),
            ("'x\\\ny' a", vec![1, 2, 2]),
        ] {
            assert_eq!(
                tokenize(src)
                    .unwrap()
                    .iter()
                    .map(|t| t.line)
                    .collect::<Vec<_>>(),
                want,
                "{src:?}"
            );
        }
    }
}

//! Tag filters.

use super::accents;
use crate::model::Tags;
use crate::ql::ast::{Filter, Flags};
use crate::store::codec::{KeyTest, Need};
use anyhow::{Result, anyhow};
use regex::{Regex, RegexBuilder};
use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};

/// The Rust class (a bracket expression) of the POSIX class `[:name:]` as
/// glibc defines it in the C.UTF-8 locale: Unicode letters and digits count,
/// so `ü` is in `[:alnum:]`. Non-ASCII decimal digits are in `alpha`, not in
/// `digit`. With REG_ICASE glibc reads `upper` and `lower` as `alpha`.
/// None for an unknown name (glibc: invalid character class).
fn posix_class(name: &str, ci: bool) -> Option<&'static str> {
    const ALPHA: &str = r"[[\p{Alphabetic}\p{Nd}]--0-9]";
    Some(match name {
        "alnum" => r"[\p{Alphabetic}\p{Nd}]",
        "alpha" => ALPHA,
        "upper" | "lower" if ci => ALPHA,
        "upper" => r"[\p{Uppercase}\p{Lt}]",
        "lower" => r"[\p{Lowercase}\x{1C5}\x{1C8}\x{1CB}\x{1F2}]",
        "digit" => "[0-9]",
        "xdigit" => "[0-9A-Fa-f]",
        "space" => {
            r"[\t-\r \x{1680}\x{2000}-\x{2006}\x{2008}-\x{200A}\x{2028}\x{2029}\x{205F}\x{3000}]"
        }
        "blank" => r"[\t \x{1680}\x{2000}-\x{2006}\x{2008}-\x{200A}\x{205F}\x{3000}]",
        "cntrl" => r"[\x00-\x1F\x7F-\x9F\x{2028}\x{2029}]",
        "print" => r"[^\p{Cn}\p{Cc}\p{Zl}\p{Zp}]",
        "graph" => r"[[^\p{Cn}\p{Cc}\p{Zs}\p{Zl}\p{Zp}]\x{A0}\x{2007}\x{202F}]",
        "punct" => {
            r"[[[^\p{Cn}\p{Cc}\p{Zs}\p{Zl}\p{Zp}]--[\p{Alphabetic}\p{Nd}]]\x{A0}\x{2007}\x{202F}]"
        }
        _ => return None,
    })
}

/// The set of a Rust class such as `[a-c\p{Nd}]` (a single character too).
fn class_of(text: &str) -> Option<ClassUnicode> {
    use regex_syntax::hir::{Class, HirKind};
    let hir = regex_syntax::Parser::new().parse(text).ok()?;
    match hir.kind() {
        HirKind::Class(Class::Unicode(c)) => Some(c.clone()),
        HirKind::Class(Class::Bytes(b)) if b.ranges().is_empty() => Some(ClassUnicode::empty()),
        HirKind::Literal(l) => {
            let mut it = std::str::from_utf8(&l.0).ok()?.chars();
            let c = it.next()?;
            it.next()
                .is_none()
                .then(|| ClassUnicode::new([ClassUnicodeRange::new(c, c)]))
        }
        _ => None,
    }
}

/// A class as Rust syntax, every character as `\x{..}`.
fn class_text(set: &ClassUnicode) -> String {
    use std::fmt::Write;
    if set.ranges().is_empty() {
        return r"[^\x{0}-\x{10FFFF}]".into();
    }
    let mut s = String::from("[");
    for r in set.ranges() {
        let _ = write!(s, "\\x{{{:X}}}", r.start() as u32);
        if r.end() != r.start() {
            let _ = write!(s, "-\\x{{{:X}}}", r.end() as u32);
        }
    }
    s.push(']');
    s
}

/// Add the other case of each letter to a class: the simple case folding of
/// Unicode. Only the letters that have another case are looked at one by one,
/// as a range can span all of Unicode.
fn fold_case(set: &mut ClassUnicode) {
    static CASED: std::sync::OnceLock<ClassUnicode> = std::sync::OnceLock::new();
    let mut cased = set.clone();
    cased.intersect(CASED.get_or_init(|| {
        class_of(r"\p{Changes_When_Casemapped}").expect("letters with another case")
    }));
    cased.case_fold_simple();
    set.union(&cased);
}

/// `[...]` as `[^...]` when `neg`.
fn negated(neg: bool, class: &str) -> String {
    if neg {
        format!("[^{}", &class[1..])
    } else {
        class.to_string()
    }
}

/// A literal character, under `ci` the class of what it matches, under
/// `accents` its plain form; with `words`, a word-difference character as its
/// substitute.
fn literal(c: char, flags: Flags, words: bool, out: &mut String) {
    if flags.accents {
        let plain = accents::plain(c.encode_utf8(&mut [0u8; 4])).into_owned();
        if !plain.chars().eq([c]) {
            let group = plain.chars().nth(1).is_some();
            out.push_str(if group { "(?:" } else { "" });
            plain.chars().for_each(|p| literal(p, flags, words, out));
            out.push_str(if group { ")" } else { "" });
            return;
        }
    }
    let mut set = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
    if flags.ci {
        set.case_fold_simple();
    }
    let set: Vec<char> = set
        .iter()
        .flat_map(|r| r.start()..=r.end())
        .map(|x| if words { word_sub(x).unwrap_or(x) } else { x })
        .collect();
    if set.len() > 1 {
        out.push('[');
        for x in set {
            out.push_str(&regex::escape(x.encode_utf8(&mut [0u8; 4])));
        }
        out.push(']');
    } else {
        out.push_str(&regex::escape(set[0].encode_utf8(&mut [0u8; 4])));
    }
}

/// Characters the regex crate counts as word characters for `\b` and glibc
/// does not: marks that are not letters (U+0301, Thai tone marks, variation
/// selectors), connector punctuation other than `_`, ZWJ and ZWNJ. glibc
/// counts `[_[:alnum:]]`, the regex crate Unicode `\w`. With the start rank
/// of each range.
fn word_diff() -> &'static (ClassUnicode, Vec<u32>) {
    static D: std::sync::OnceLock<(ClassUnicode, Vec<u32>)> = std::sync::OnceLock::new();
    D.get_or_init(|| {
        let d = class_of(r"[[\p{M}\p{Pc}\p{Join_Control}]--[\p{Alphabetic}\p{Nd}_]]")
            .expect("word difference class");
        let mut rank = Vec::with_capacity(d.ranges().len());
        let mut n = 0u32;
        for r in d.ranges() {
            rank.push(n);
            n += r.end() as u32 - r.start() as u32 + 1;
        }
        (d, rank)
    })
}

/// While a regex with word boundaries runs, each word-difference character
/// stands at an unassigned code point from U+40000 (plane 4), which the
/// regex crate counts as a non-word character.
const WORD_SUB: u32 = 0x40000;

/// The index of the range of `set` that holds `c`.
fn range_of(set: &ClassUnicode, c: char) -> Option<usize> {
    set.ranges()
        .binary_search_by(|r| {
            if r.end() < c {
                std::cmp::Ordering::Less
            } else if r.start() > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()
}

/// The substitute of a word-difference character, None for the others.
fn word_sub(c: char) -> Option<char> {
    let (d, rank) = word_diff();
    let i = range_of(d, c)?;
    char::from_u32(WORD_SUB + rank[i] + (c as u32 - d.ranges()[i].start() as u32))
}

/// A class of a regex with word boundaries: its word-difference characters
/// at their substitutes, the substitutes of the others out.
fn word_class(set: &ClassUnicode) -> ClassUnicode {
    let (d, rank) = word_diff();
    let last = d.ranges().last().map_or(0, |r| {
        rank[rank.len() - 1] + r.end() as u32 - r.start() as u32
    });
    let subs = ClassUnicode::new([ClassUnicodeRange::new(
        char::from_u32(WORD_SUB).unwrap(),
        char::from_u32(WORD_SUB + last).unwrap(),
    )]);
    let mut inside = set.clone();
    inside.intersect(d);
    let mut m = set.clone();
    m.difference(d);
    m.difference(&subs);
    m.union(&ClassUnicode::new(inside.ranges().iter().filter_map(|r| {
        Some(ClassUnicodeRange::new(
            word_sub(r.start())?,
            word_sub(r.end())?,
        ))
    })));
    m
}

/// Append a class; with `words` through `word_class`.
fn put_class(out: &mut String, class: &str, words: bool) -> Option<()> {
    if words {
        out.push_str(&class_text(&word_class(&class_of(class)?)));
    } else {
        out.push_str(class);
    }
    Some(())
}

/// Translate the bracket expression that starts at `chars[*i]` and move
/// `*i` past it. Backslashes inside are literal. POSIX classes are not
/// folded under `ci`: they hold both cases, and folding them is slow. Also
/// the plain forms of several letters that it matches under `accents`, such
/// as `ss` for `ß`.
fn bracket(chars: &[char], i: &mut usize, flags: Flags) -> Option<(String, Vec<&'static str>)> {
    *i += 1;
    let neg = chars.get(*i) == Some(&'^');
    if neg {
        *i += 1;
    }
    let (mut out, classes) = bracket_body(chars, i, flags.ci)?;
    let mut long = Vec::new();
    if out == "[]" {
        out.clear();
    } else if flags != Flags::default() {
        let mut set = class_of(&out)?;
        if flags.accents {
            long = plain_letters(&mut set, neg);
        }
        if flags.ci {
            fold_case(&mut set);
        }
        out = class_text(&set);
    }
    if !classes.is_empty() {
        out = format!("[{classes}{out}]");
    }
    Some((negated(neg, &out), long))
}

fn bracket_body(chars: &[char], i: &mut usize, ci: bool) -> Option<(String, String)> {
    let mut classes = String::new();
    let mut out = String::from("[");
    let mut start = 1;
    if chars.get(*i) == Some(&']') {
        out.push_str("\\]");
        *i += 1;
    }
    loop {
        let &d = chars.get(*i)?;
        *i += 1;
        match (d, chars.get(*i)) {
            (']', _) => {
                out.push(']');
                return Some((out, classes));
            }
            ('[', Some(':' | '.' | '=')) => {
                let close = chars[*i];
                let inner = bracket_item(chars, i, close)?;
                if close == ':' {
                    start = out.len();
                    classes.push_str(bracket_class(&out, inner, ci)?);
                } else {
                    out.push_str(&collating_element(inner)?);
                }
            }
            (_, next) => push_bracket_char(&mut out, d, next, start),
        }
    }
}

fn bracket_class(out: &str, inner: &[char], ci: bool) -> Option<&'static str> {
    // A class cannot end a range: after an open `a-`, U+0000 fails to parse.
    class_of(&format!(r"{out}\x{{0}}]"))?;
    posix_class(&inner.iter().collect::<String>(), ci)
}

// C.UTF-8 has single ASCII characters only: `[.-.]`, `[=a=]`.
fn collating_element(inner: &[char]) -> Option<String> {
    let [ch] = inner else { return None };
    ch.is_ascii()
        .then(|| regex::escape(ch.encode_utf8(&mut [0u8; 4])))
}

fn bracket_item<'a>(chars: &'a [char], i: &mut usize, close: char) -> Option<&'a [char]> {
    let tail = &chars[*i + 1..];
    let len = tail.windows(2).position(|w| w == [close, ']'])?;
    *i += len + 3;
    Some(&tail[..len])
}

fn push_bracket_char(out: &mut String, d: char, next: Option<&char>, start: usize) {
    let range = d == '-' && next != Some(&']') && out.len() > start && !out.ends_with('[');
    if !range && matches!(d, '\\' | '[' | '&' | '~' | '^' | '-') {
        out.push('\\');
    }
    out.push(d);
}

fn plain_letters(set: &mut ClassUnicode, neg: bool) -> Vec<&'static str> {
    let mut long = Vec::new();
    let plain: Vec<&str> = accents::changed()
        .filter(|&(c, _)| range_of(set, c).is_some())
        .map(|(_, p)| p)
        .collect();
    for p in plain {
        let mut it = p.chars();
        match (it.next(), it.next()) {
            (Some(c), None) => set.push(ClassUnicodeRange::new(c, c)),
            _ if !neg => long.push(p),
            _ => {}
        }
    }
    long.sort_unstable();
    long.dedup();
    long
}

/// Translate a glibc POSIX extended regular expression into Rust syntax;
/// `ci`: the regex is case-insensitive (REG_ICASE).
///
/// GNU escapes `\w \W \s \S` match the glibc classes `[_[:alnum:]]` and
/// `[[:space:]]` and their complements, `\b \B` keep their meaning,
/// `\<`/`\>` are the start and the end of a word, `` \` ``/`\'` anchor at
/// text start/end; any other escaped character is literal (so `\d` is the
/// letter d). Inside a bracket expression a backslash is an ordinary
/// character. Perl extensions such as `(?i)` are not ERE and are rejected.
/// Under `ci` every letter and class becomes the explicit set of what it
/// matches: the simple case folding of Unicode. Under `accents` letters and
/// classes lose their accents, and `Ere::is_match` takes them off the text.
/// With word boundaries the word-difference characters stand at their
/// substitutes (`word_diff`); `Ere::is_match` replaces them in the text too.
pub fn translate_ere(re: &str, flags: Flags) -> Option<String> {
    translate(re, flags).map(|t| t.0)
}

/// The translation and whether it has word boundaries.
fn translate(re: &str, flags: Flags) -> Option<(String, bool)> {
    let (t, words) = translate_with(re, flags, false)?;
    if words {
        translate_with(re, flags, true)
    } else {
        Some((t, false))
    }
}

fn translate_with(re: &str, flags: Flags, words: bool) -> Option<(String, bool)> {
    let chars: Vec<char> = re.chars().collect();
    let mut out = String::with_capacity(re.len() + 8);
    let mut i = 0;
    let mut bounds = false;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                bounds |= put_escape(chars.get(i + 1).copied(), flags, words, &mut out)?;
                i += 2;
            }
            '[' => put_bracket(&chars, &mut i, flags, words, &mut out)?,
            '(' if chars.get(i + 1) == Some(&'?') => return None,
            '{' => put_interval(&chars, &mut i, &mut out)?,
            c => {
                put_char(c, flags, words, &mut out);
                i += 1;
            }
        }
    }
    Some((out, bounds))
}

fn put_char(c: char, flags: Flags, words: bool, out: &mut String) {
    if (flags.ci && c.is_alphabetic())
        || (flags.accents && !c.is_ascii())
        || (words && word_sub(c).is_some())
    {
        literal(c, flags, words, out);
    } else {
        out.push(c);
    }
}

/// Returns whether the escape is a word boundary.
fn put_escape(c: Option<char>, flags: Flags, words: bool, out: &mut String) -> Option<bool> {
    let c = c?;
    match c {
        'w' | 'W' | 's' | 'S' => {
            let class = match c {
                'w' | 'W' => format!("[_{}]", posix_class("alnum", flags.ci)?),
                _ => format!("[{}]", posix_class("space", flags.ci)?),
            };
            put_class(out, &negated(c.is_ascii_uppercase(), &class), words)?;
        }
        '`' => out.push_str("\\A"),
        '\'' => out.push_str("\\z"),
        '1'..='9' => return None,
        _ => return Some(put_boundary_or_literal(c, flags, words, out)),
    }
    Some(false)
}

fn put_boundary_or_literal(c: char, flags: Flags, words: bool, out: &mut String) -> bool {
    out.push_str(match c {
        'b' => "\\b",
        'B' => "\\B",
        '<' => "\\b{start}",
        '>' => "\\b{end}",
        _ => {
            literal(c, flags, words, out);
            return false;
        }
    });
    true
}

fn put_bracket(
    chars: &[char],
    i: &mut usize,
    flags: Flags,
    words: bool,
    out: &mut String,
) -> Option<()> {
    let (class, long) = bracket(chars, i, flags)?;
    if long.is_empty() {
        return put_class(out, &class, words);
    }
    out.push_str("(?:");
    put_class(out, &class, words)?;
    for p in long {
        out.push('|');
        p.chars().for_each(|c| literal(c, flags, words, out));
    }
    out.push(')');
    Some(())
}

// glibc reads `{,n}` as `{0,n}` and `{,}` as `{0,}`, and refuses white space
// inside. Leave other braces to the regex crate.
fn put_interval(chars: &[char], i: &mut usize, out: &mut String) -> Option<()> {
    out.push('{');
    *i += 1;
    let tail = &chars[*i..];
    let Some(end) = tail.iter().position(|&c| c == '}') else {
        return Some(());
    };
    let inner = &tail[..end];
    if !inner
        .iter()
        .all(|c| c.is_ascii_digit() || *c == ',' || c.is_whitespace())
    {
        return Some(());
    }
    if inner.iter().any(|c| c.is_whitespace()) {
        return None;
    }
    if inner.first() == Some(&',') {
        out.push('0');
    }
    out.extend(inner);
    out.push('}');
    *i += end + 1;
    Some(())
}

/// A regex written for glibc POSIX ERE, compiled. With word boundaries, the
/// characters the regex crate counts as word characters and glibc does not
/// are replaced by their substitutes in the text before it is matched. With
/// `accents` the pattern is in plain form, and the text is brought into it.
#[derive(Clone, Debug)]
pub struct Ere {
    re: Regex,
    words: bool,
    accents: bool,
}

impl Ere {
    pub fn is_match(&self, s: &str) -> bool {
        let plain = if self.accents {
            accents::plain(s)
        } else {
            s.into()
        };
        let s = &*plain;
        if self.words && !s.is_ascii() && s.chars().any(|c| word_sub(c).is_some()) {
            let t: String = s.chars().map(|c| word_sub(c).unwrap_or(c)).collect();
            return self.re.is_match(&t);
        }
        self.re.is_match(s)
    }

    /// The translated pattern.
    pub fn as_str(&self) -> &str {
        self.re.as_str()
    }

    pub fn accents(&self) -> bool {
        self.accents
    }
}

/// Compile a regex written for glibc POSIX ERE. Case-insensitive regexes
/// are translated into explicit classes (`translate_ere`), so the regex
/// crate itself compares case-sensitively.
///
/// Each Unicode class such as `[^[:alnum:]]` takes about 50 KB of the
/// program: client word searches with 60 of them need 3 MB, 32 MB holds
/// about 600. The lazy DFA needs a cache of 8 MB for them; with 2 MB it
/// falls back to a slower engine (31,000 names: 110 ms against 2 ms).
pub fn compile_regex(re: &str, flags: Flags) -> Result<Ere> {
    let err = || anyhow!("Invalid regular expression: \"{re}\"");
    let (translated, words) = translate(re, flags).ok_or_else(err)?;
    let re = RegexBuilder::new(&translated)
        // POSIX `.` matches newlines.
        .dot_matches_new_line(true)
        .size_limit(32 << 20)
        .dfa_size_limit(8 << 20)
        .build()
        .map_err(|_| err())?;
    Ok(Ere {
        re,
        words,
        accents: flags.accents,
    })
}

/// Value prefixes up to this many bytes are always kept whole in the tag
/// index (see `store::index_part`).
const MAX_PREFIX: usize = 180;

/// Byte strings one of which every value matched by `re` starts with: for
/// regexes anchored at the start whose beginnings form a small set, e.g.
/// `^Aldi` or `^(primary|secondary)$`; None for the others. The tag index is
/// then read only at these prefixes.
pub fn anchored_prefixes(re: &Ere) -> Option<Vec<Vec<u8>>> {
    use regex_syntax::hir::Look;
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    let hir = regex_syntax::ParserBuilder::new()
        .dot_matches_new_line(true)
        .build()
        .parse(re.as_str())
        .ok()?;
    // `^` without multi-line mode: every match starts at the beginning of the value.
    if !hir.properties().look_set_prefix().contains(Look::Start) {
        return None;
    }
    let seq = Extractor::new().kind(ExtractKind::Prefix).extract(&hir);
    let mut lits: Vec<Vec<u8>> = seq
        .literals()?
        .iter()
        .map(|l| l.as_bytes()[..l.as_bytes().len().min(MAX_PREFIX)].to_vec())
        .collect();
    // An empty prefix restricts nothing; NUL bytes are stored differently;
    // substitutes of word-difference characters (lead byte F1) are not in values.
    if lits.is_empty()
        || lits
            .iter()
            .any(|l| l.is_empty() || l.contains(&0) || l.contains(&0xF1))
    {
        return None;
    }
    if re.accents {
        lits = accents::starts(&lits, false)?;
    }
    lits.sort();
    lits.dedup();
    // A prefix that extends another one does not add values.
    let mut out: Vec<Vec<u8>> = Vec::new();
    for l in lits {
        if !out.last().is_some_and(|p| l.starts_with(p)) {
            out.push(l);
        }
    }
    Some(out)
}

const MAX_LITERALS: usize = 16;

/// Whether a literal set tells enough for a prefilter: at most 16
/// spellings, each at least 3 bytes. Under `,i` the Kelvin sign counts as
/// `k`: `park` has 24 spellings and counts 16. Longer sets, such as most
/// words of 5 letters and more under `,i`, do not give a prefilter.
fn literals_fit(v: &[Vec<u8>]) -> bool {
    let counted: std::collections::BTreeSet<String> = v
        .iter()
        .map(|l| String::from_utf8_lossy(l).replace('\u{212a}', "k"))
        .collect();
    v.iter().all(|l| l.len() >= 3) && counted.len() <= MAX_LITERALS
}

/// Byte strings one of which every value matched by `re` (a translated
/// pattern, see `compile_regex`) contains: the literals every match starts
/// or ends with, e.g. `Zürich` for `Zürich` or `(Bahnhof|Station)`. None
/// when they would not tell much (`literals_fit`).
pub fn required_literals(re: &str) -> Option<Vec<Vec<u8>>> {
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    let hir = regex_syntax::ParserBuilder::new()
        .dot_matches_new_line(true)
        .build()
        .parse(re)
        .ok()?;
    for kind in [ExtractKind::Prefix, ExtractKind::Suffix] {
        let seq = Extractor::new().kind(kind).extract(&hir);
        let Some(lits) = seq.literals() else { continue };
        // Substitutes of word-difference characters (lead byte F1) are not in values.
        if lits.is_empty() || lits.iter().any(|l| l.as_bytes().contains(&0xF1)) {
            continue;
        }
        let mut v: Vec<Vec<u8>> = lits.iter().map(|l| l.as_bytes().to_vec()).collect();
        v.sort();
        v.dedup();
        if literals_fit(&v) {
            return Some(v);
        }
    }
    None
}

/// A tag filter ready to match.
#[derive(Clone, Debug)]
pub enum TagFilter {
    HasKey(String),
    NotKey(String),
    /// The values are sorted.
    Eq(String, Vec<String>),
    Ne(String, Vec<String>),
    /// `prefixes`: see `anchored_prefixes` (for the tag index);
    /// `literals`: see `required_literals`.
    Regex {
        key: String,
        re: Ere,
        neg: bool,
        prefixes: Option<Vec<Vec<u8>>>,
        literals: Option<Vec<Vec<u8>>>,
    },
    KeyRegex {
        key: Ere,
        value: Ere,
        value_prefixes: Option<Vec<Vec<u8>>>,
        /// Byte strings one of which every key that passes starts with.
        key_prefixes: Option<Vec<Vec<u8>>>,
    },
    NotKeyRegex(Ere),
}

fn get<'a>(tags: &'a Tags, key: &str) -> Option<&'a str> {
    crate::model::tag(tags, key)
}

#[inline]
fn listed(values: &[String], v: &str) -> bool {
    match values {
        [one] => one == v,
        _ => values.binary_search_by(|x| x.as_str().cmp(v)).is_ok(),
    }
}

impl TagFilter {
    pub fn from_ast(f: &Filter) -> Result<Option<TagFilter>> {
        Ok(Some(match f {
            Filter::HasKey(k) => TagFilter::HasKey(k.clone()),
            Filter::NotKey(k) => TagFilter::NotKey(k.clone()),
            Filter::Eq(k, vs) => TagFilter::Eq(k.clone(), vs.clone()),
            Filter::Ne(k, vs) => TagFilter::Ne(k.clone(), vs.clone()),
            Filter::Regex {
                key,
                re,
                flags,
                neg,
            } => {
                let re = compile_regex(re, *flags)?;
                let prefixes = anchored_prefixes(&re);
                let literals = if flags.accents {
                    None
                } else {
                    required_literals(re.as_str())
                };
                TagFilter::Regex {
                    key: key.clone(),
                    re,
                    neg: *neg,
                    prefixes,
                    literals,
                }
            }
            Filter::KeyRegex { key, value, flags } => {
                let value = compile_regex(value, *flags)?;
                let value_prefixes = anchored_prefixes(&value);
                let key = compile_regex(key, *flags)?;
                let key_prefixes = anchored_prefixes(&key);
                TagFilter::KeyRegex {
                    key,
                    value,
                    value_prefixes,
                    key_prefixes,
                }
            }
            Filter::NotKeyRegex(key) => {
                TagFilter::NotKeyRegex(compile_regex(key, Flags::default())?)
            }
            _ => return Ok(None),
        }))
    }

    pub fn matches(&self, tags: &Tags) -> bool {
        match self {
            TagFilter::HasKey(k) => get(tags, k).is_some(),
            TagFilter::NotKey(k) => get(tags, k).is_none(),
            TagFilter::Eq(k, vs) => tags.values(k).any(|x| listed(vs, x)),
            TagFilter::Ne(k, vs) => !tags.values(k).any(|x| listed(vs, x)),
            TagFilter::Regex { key, re, neg, .. } => {
                let m = tags.values(key).any(|v| re.is_match(v));
                m != *neg
            }
            TagFilter::KeyRegex { key, value, .. } => tags
                .iter()
                .any(|(k, v)| key.is_match(k) && value.is_match(v)),
            TagFilter::NotKeyRegex(key) => !tags.iter().any(|(k, _)| key.is_match(k)),
        }
    }

    /// The tag an element has when it passes the filter; None for a filter
    /// that rules a tag out.
    pub fn need(&self) -> Option<Need<'_>> {
        Some(match self {
            TagFilter::HasKey(k) => Need {
                key: KeyTest::Is(k),
                value: None,
            },
            TagFilter::Eq(k, vs) => Need {
                key: KeyTest::Is(k),
                value: Some(Box::new(|v| listed(vs, v))),
            },
            TagFilter::Regex {
                key,
                re,
                neg: false,
                ..
            } => Need {
                key: KeyTest::Is(key),
                value: Some(Box::new(|v| re.is_match(v))),
            },
            TagFilter::KeyRegex { key, value, .. } => Need {
                key: KeyTest::Passes(Box::new(|k| key.is_match(k))),
                value: Some(Box::new(|v| value.is_match(v))),
            },
            _ => return None,
        })
    }

    /// Byte strings one of which the value of every element that passes
    /// the filter contains (at least 3 bytes each), or None.
    pub fn value_literals(&self) -> Option<Vec<&[u8]>> {
        match self {
            TagFilter::Eq(_, vs) if vs.len() <= MAX_LITERALS && vs.iter().all(|v| v.len() >= 3) => {
                Some(vs.iter().map(|v| v.as_bytes()).collect())
            }
            TagFilter::Regex {
                neg: false,
                literals: Some(l),
                ..
            } => Some(l.iter().map(|l| l.as_slice()).collect()),
            _ => None,
        }
    }

    /// Whether the filter can generate candidates from the tag index.
    pub fn is_positive(&self) -> bool {
        matches!(
            self,
            TagFilter::HasKey(_)
                | TagFilter::Eq(..)
                | TagFilter::Regex { neg: false, .. }
                | TagFilter::KeyRegex { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_regex(re: &str, ci: bool) -> Result<Ere> {
        super::compile_regex(re, Flags { ci, accents: false })
    }

    #[test]
    fn word_boundaries_survive_later_escapes() {
        let flags = Flags::default();
        let (pattern, words) = translate_with(r"\<a{,2}\>\.", flags, false).unwrap();
        assert_eq!(pattern, r"\b{start}a{0,2}\b{end}\.");
        assert!(words);
        assert!(translate_with(r"a{, 2}", flags, false).is_none());
        assert!(translate_with(r"\b\1", flags, false).is_none());
    }

    fn m(re: &str, s: &str) -> bool {
        compile_regex(re, false).unwrap().is_match(s)
    }

    fn mi(re: &str, s: &str) -> bool {
        compile_regex(re, true).unwrap().is_match(s)
    }

    /// Expected values from glibc `regexec` in C.UTF-8, as the C++ server runs it.
    #[test]
    fn posix_classes_as_glibc() {
        assert!(m("^[[:alnum:]]$", "ü"));
        assert!(m("^[[:alnum:]]$", "٣"));
        assert!(!m("^[[:alnum:]]$", "_"));
        assert!(m("^[[:alpha:]]$", "٣"));
        assert!(!m("^[[:digit:]]$", "٣"));
        assert!(m("^[[:alpha:]]$", "\u{e31}"));
        assert!(!m("^[[:alpha:]]$", "\u{301}"));
        // A word on its own: "Grüne" does not contain the word "ne".
        let word = "(^|[^[:alnum:]])ne([^[:alnum:]]|$)";
        assert!(!mi(word, "Grüne Aue"));
        assert!(!mi(word, "Domäne"));
        assert!(mi(word, "so 'ne Art Salon"));
        assert!(m("^[[:upper:]]$", "ǅ") && m("^[[:lower:]]$", "ǅ"));
        assert!(m("^[[:upper:]]$", "Ⅳ"));
        assert!(!m("^[[:upper:]]$", "a"));
        // REG_ICASE reads upper and lower as alpha.
        assert!(mi("^[[:upper:]]$", "a") && mi("^[[:upper:]]$", "ß") && mi("^[[:lower:]]$", "ª"));
        assert!(!mi("^[^[:upper:]]$", "a"));
        assert!(mi("^[[:upper:][:digit:]]+$", "a1"));
        assert!(!m("^[[:space:]]$", "\u{a0}") && m("^[[:space:]]$", "\u{2003}"));
        assert!(m("^[^[:space:]]$", "\u{85}") && m("^[[:cntrl:]]$", "\u{85}"));
        assert!(m("^[[:cntrl:]]$", "\u{2028}") && m("^[[:blank:]]$", "\u{3000}"));
        assert!(m("^[[:punct:]]$", "€") && m("^[[:punct:]]$", "\u{a0}"));
        assert!(m("^[[:graph:]]$", "\u{a0}") && m("^[[:print:]]$", "\u{a0}"));
        assert!(!m("^[[:xdigit:]]+$", "Ａ"));
        assert!(m("^[[:alpha:]-]+$", "a-b"));
        assert!(compile_regex("^[[:foo:]]$", false).is_err());
        assert!(compile_regex("[[:alpha:]", false).is_err());
        // GNU escapes: \w is [_[:alnum:]], \s is [[:space:]].
        assert!(m("^\\w$", "ü") && m("^\\w$", "_") && mi("^\\w$", "Ü"));
        assert!(!m("^\\w$", "\u{301}") && !m("^\\w$", "‿") && m("^\\W$", "\u{301}"));
        assert!(!m("^\\s$", "\u{a0}") && m("^\\S$", "\u{a0}"));
        // Collating elements and equivalence classes: one ASCII character.
        assert!(m("^[[=a=]]$", "a") && !m("^[[=a=]]$", "á") && mi("^[[=a=]]$", "A"));
        assert!(m("^[[.-.]a]$", "-") && m("^[[.].]]$", "]") && m("^[[=[=]]$", "["));
        assert!(compile_regex("[[=ab=]]", false).is_err());
        assert!(compile_regex("[[.ü.]]", false).is_err());
        // Many Unicode classes stay within the size limits.
        let many = "([^[:alnum:]]*x[^[:alpha:]]*y[^[:alnum:]]*){8}";
        assert!(compile_regex(many, true).is_ok());
        // A client word search with 120 classes (6 MB), as glibc compiles it.
        let words: Vec<String> = (0..60)
            .map(|k| format!("(^|[^[:alnum:]])word{k}([^[:alnum:]]|$)"))
            .collect();
        let words = format!("({})", words.join("|"));
        for ci in [false, true] {
            let r = compile_regex(&words, ci).unwrap();
            assert!(r.is_match("a word42") && !r.is_match("a word42x") && !r.is_match("aword7"));
        }
        assert!(mi(&words, "WORD59 Bar"));
        // An expression too large for 32 MB is refused, not compiled.
        assert!(compile_regex("([^[:alnum:]]x){1000}", false).is_err());
    }

    #[test]
    fn case_insensitive_pairs() {
        for (plain, name) in [
            ("zurich", "Zürich"),
            ("lodz", "Łódź"),
            ("tromso", "Tromsø"),
            ("istanbul", "İstanbul"),
            ("diyarbakir", "Diyarbakır"),
        ] {
            assert!(!mi(plain, name) && mi(name, name), "{name}");
        }
        assert!(!mi("^ı$", "I") && !mi("^ı$", "i") && !mi("^I$", "ı") && mi("^ı$", "ı"));
        assert!(!mi("^i$", "İ") && mi("^İ$", "İ") && !mi("^İ$", "i"));
        assert!(mi("^k$", "\u{212a}") && mi("^\u{212a}$", "K") && mi("^k$", "K"));
        assert!(mi("^ω$", "\u{2126}") && mi("^å$", "\u{212b}") && mi("^θ$", "\u{3f4}"));
        assert!(mi("^ß$", "ẞ") && mi("^ẞ$", "ß") && mi("^ß$", "ß") && !mi("^ß$", "ss"));
        assert!(
            mi("^σ$", "ς") && mi("^ς$", "Σ") && mi("^µ$", "Μ") && mi("^ǅ$", "ǆ") && mi("^s$", "ſ")
        );
        assert!(mi("^école$", "ÉCOLE") && mi("^москва$", "МОСКВА") && mi("^ϑ$", "θ"));
        assert!(
            mi("^[a-z]$", "ſ")
                && !mi("^[a-z]$", "ı")
                && mi("^[A-Z]$", "a")
                && mi("^[a-z]$", "\u{212a}")
        );
        assert!(mi("^[A-z]$", "q") && mi("^[A-z]$", "_") && mi("^[а-ё]$", "Ж"));
        assert!(
            mi("^[^A-Z]$", "ı")
                && !mi("^[^A-Z]$", "\u{212a}")
                && !mi("^[^a]$", "A")
                && mi("^[^ı]$", "I")
        );
        assert!(
            mi("^[ik]$", "I")
                && mi("^[IK]$", "k")
                && mi("^[ß]$", "ẞ")
                && mi("^[é]$", "É")
                && mi("^[]I-]$", "i")
                && mi("^[[=i=]]$", "I")
        );
        assert!(!mi("^[a-h]$", "I") && !mi("^[à-ÿ]$", "č") && mi("^[à-ÿ]$", "É"));
        assert!(mi("^[0-9a-f]+$", "A1f") && !mi("^[0-9a-f]$", "g"));
        assert!(mi("^\\w+$", "Diyarbakır_1") && !mi("^\\W$", "_") && mi("^\\W$", " "));
        assert!(mi("^[[:lower:]_]$", "_") && !mi("^[^[:upper:]]$", "ı"));
        assert!(mi("\\b[^a]\\b", "b") && !mi("^[^a]\\b", "A") && mi("\\b\u{212a}[i]\\b", "kI"));
        // Operators keep their meaning; escaped letters are literal letters.
        assert!(mi("^(ab|cd)+$", "ABcD") && mi("^a{2}$", "aA") && mi("^\\d$", "D"));
        for bad in ["*a", "a{2", "[z-a]", "(?s)a", "[[:foo:]]"] {
            assert!(compile_regex(bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn brackets_as_grep() {
        // As grep -E, without and with -i; grep -i refuses the ranges ^-z and ^-b.
        for (re, plain, folded) in [
            ("[[:digit:]^a]", "05^a", "05A^a"),
            ("[^[:digit:]^a]", "-ABZ_bz", "-BZ_bz"),
            ("[[:alpha:]^]", "ABZ^abz", "ABZ^abz"),
            ("[^^[:digit:]]", "-ABZ_abz", "-ABZ_abz"),
            ("[^^a]", "05-ABZ_bz", "05-BZ_bz"),
            ("[^^]", "05-ABZ_abz", "05-ABZ_abz"),
            ("[a^-]", "-^a", "-A^a"),
            ("[Z^-_]", "Z^_", "Z^_z"),
            ("[a^-z]", "^_abz", "ABZ^_abz"),
            ("[^^-b]", "05-ABZz", "05-Zz"),
            ("[[:digit:]^-b]", "05^_ab", "05AB^_ab"),
            ("[-[:digit:]]", "05-", "05-"),
            ("[^-[:digit:]]", "ABZ^_abz", "ABZ^_abz"),
            ("[a-b[:digit:]]", "05ab", "05ABab"),
            ("[a-[.b.][:digit:]]", "05ab", "05ABab"),
            ("[[:digit:][.a.]-[.b.]-]", "05-ab", "05-ABab"),
        ] {
            for (ci, expected) in [(false, plain), (true, folded)] {
                let r = compile_regex(&format!("^{re}$"), ci).unwrap();
                let found: String = "05-ABZ^_abz"
                    .chars()
                    .filter(|c| r.is_match(&c.to_string()))
                    .collect();
                assert_eq!(found, expected, "{re} {ci}");
            }
        }
        for bad in [
            "[a^-A]",
            "[a-[:digit:]]",
            "[a-[:digit:]z]",
            "[^A-[:digit:]]",
            "[a^-[:digit:]]",
            "[[.a.]-[:digit:]]",
        ] {
            assert!(
                compile_regex(bad, false).is_err() && compile_regex(bad, true).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn accents_ignored() {
        let re =
            |re: &str, ci: bool| super::compile_regex(re, Flags { ci, accents: true }).unwrap();
        for (plain, name) in [
            ("Zurich", "Zürich"),
            ("Zurich", "Zu\u{308}rich"),
            ("Lodz", "Łódź"),
            ("Tromso", "Tromsø"),
            ("Istanbul", "İstanbul"),
            ("Diyarbakir", "Diyarbakır"),
            ("Strasse", "Straße"),
            ("Αθηνα", "Αθήνα"),
            ("Орел", "Орёл"),
            ("Ho Chi Minh", "Hồ Chí Minh"),
        ] {
            let whole = format!("^{plain}$");
            assert!(
                re(&whole, false).is_match(name) && re(&format!("^{name}$"), false).is_match(plain),
                "{name}"
            );
            assert!(
                re(&whole.to_lowercase(), true).is_match(name)
                    && !re(&plain.to_lowercase(), false).is_match(name),
                "{name}"
            );
            assert!(
                re(&format!("^{}$", name.to_uppercase()), true).is_match(plain),
                "{name}"
            );
        }
        assert!(!re("zuerich", true).is_match("Zürich") && !re("か", true).is_match("が"));
        let a = |p: &str, s: &str| re(p, false).is_match(s);
        assert!(
            a("^[é]$", "e")
                && a("^[e]$", "é")
                && !a("^[^e]$", "é")
                && !a("^[^é]$", "e")
                && a("^[à-ÿ]$", "o")
        );
        assert!(
            a("^[ß]$", "ss")
                && a("^[xß]e$", "ße")
                && a("^ß+$", "ssß")
                && a("^e\u{301}+$", "éé")
                && a("^.$", "e\u{301}")
        );
        assert!(
            a("\\bcafe\\b", "le café")
                && !a("\\bcafe\\b", "cafés")
                && a("^[[:alpha:]é]+$", "Zürich")
        );
        assert!(re("KADIKÖY", true).is_match("Kadıköy"));
    }

    #[test]
    fn posix_classes_hold_both_cases() {
        for name in [
            "alnum", "alpha", "upper", "lower", "digit", "xdigit", "space", "blank", "cntrl",
            "print", "graph", "punct",
        ] {
            let set = class_of(posix_class(name, true).unwrap()).unwrap();
            let mut folded = set.clone();
            folded.case_fold_simple();
            assert_eq!(set, folded, "{name}");
        }
        assert!(
            mi("^[[:digit:]a]+$", "1A")
                && !mi("^[^[:digit:]a]$", "A")
                && mi("^[a[:digit:]-]+$", "A-1")
                && !m("^[a[:digit:]-z]$", "b")
        );
    }

    #[test]
    fn folding_case_leaves_out_letters_without_another_case() {
        let mut letters = 0;
        for c in (0..=0x10FFFFu32).filter_map(char::from_u32) {
            let mut unicode = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
            let mut ours = unicode.clone();
            unicode.case_fold_simple();
            if unicode.iter().map(|r| r.len()).sum::<usize>() > 1 {
                fold_case(&mut ours);
                assert_eq!(ours, unicode, "{c}");
                letters += 1;
            }
        }
        assert!(letters > 2800, "{letters}");
        // looked at one by one, the million characters of a class take 7 ms
        let start = std::time::Instant::now();
        let re = compile_regex(&"[!-\u{10FFFF}]".repeat(1000), true).unwrap();
        assert!(re.is_match(&"é".repeat(1000)) && !re.is_match(&"é".repeat(999)));
        assert!(start.elapsed().as_secs_f64() < 2.0, "{:?}", start.elapsed());
    }

    #[test]
    fn case_insensitive_prefixes_hold_every_match() {
        assert_eq!(
            pre("^ki", true),
            Some(
                ["KI", "Ki", "kI", "ki", "\u{212a}I", "\u{212a}i"]
                    .map(String::from)
                    .to_vec()
            )
        );
        let mut pairs = 0;
        for c in (0x80..=0x10FFFFu32).filter_map(char::from_u32) {
            let mut set = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
            set.case_fold_simple();
            let same: Vec<char> = set
                .ranges()
                .iter()
                .flat_map(|r| r.start()..=r.end())
                .collect();
            if same.len() == 1 {
                continue;
            }
            let re = compile_regex(&format!("^{c}{c}"), true).unwrap();
            let (prefixes, literals) = (
                anchored_prefixes(&re).unwrap(),
                required_literals(re.as_str()),
            );
            for x in same {
                for v in [format!("{c}{x}"), format!("{x}{c}")] {
                    assert!(
                        re.is_match(&v) && prefixes.iter().any(|p| v.as_bytes().starts_with(p)),
                        "{c} {v}"
                    );
                    assert!(
                        literals
                            .as_ref()
                            .is_none_or(|l| l.iter().any(|l| v.as_bytes().starts_with(l))),
                        "{c} {v}"
                    );
                    pairs += 1;
                }
            }
        }
        assert!(pairs > 5000, "{pairs}");
    }

    /// Word boundaries as glibc `regexec` answers them: word characters are
    /// `[_[:alnum:]]`, so a combining mark, ZWNJ, ZWJ, a Thai tone mark and
    /// connector punctuation other than `_` end a word.
    #[test]
    fn word_boundaries_as_glibc() {
        assert!(
            m("Cafe\\b", "Cafe\u{301}")
                && !m("Cafe\\B", "Cafe\u{301}")
                && m("\\<Cafe\\>", "Cafe\u{301}")
        );
        assert!(
            m("\\bکتاب\\b", "کتاب\u{200c}ها") && m("x\\b", "x\u{203f}y") && m("x\\b", "x\u{200d}y")
        );
        assert!(m("น\\b", "น\u{e49}ำ") && !m("\\B", "x\u{203f}y") && m("\\B", "\u{301}"));
        assert!(
            m("\\b\u{301}", "e\u{301}")
                && !m("\u{301}\\b", "e\u{301}")
                && m("\u{301}\\b", "b\u{301}c")
        );
        assert!(
            m("[\u{301}]\\b", "b\u{301}c")
                && !m("e.\\b", "e\u{301}")
                && !m("\\b[^a]\\b", "🍺\u{fe0f} Bar")
        );
        // \< is the start and \> the end of a word, not any boundary.
        assert!(
            !m("a\\<", "a b") && !m("\\>a", "a b") && m("\\<b", "a b") && m("b\\>", "b\u{301}c")
        );
        assert!(mi("\\bCAFE\\b", "cafe\u{301}") && mi("\\bKADIKÖY\\b", "Kadiköy\u{200c}"));
        // Without boundaries the text is matched as it is.
        assert!(
            m("^e\u{301}$", "e\u{301}") && m("^[^[:alnum:]]$", "\u{301}") && m("^.$", "\u{200c}")
        );
        // The tag index prefixes leave out the substitutes.
        assert_eq!(pre("^Cafe\u{301}\\b", false), None);
        assert_eq!(pre("^Cafe\\b", false), Some(vec!["Cafe".to_string()]));
    }

    #[test]
    fn posix_ere_semantics() {
        assert!(m("\\d", "d"));
        assert!(!m("\\d", "5"));
        assert!(m("a.b", "a\nb"));
        assert!(m("[\\.]", "\\"));
        assert!(m("[\\.]", "."));
        assert!(m("[[:digit:]]+", "42"));
        assert!(m("^\\<ab\\>$", "ab"));
        assert!(m("a-b", "a-b"));
        assert!(m("[a-c]", "b"));
        assert!(m("[]x]", "]"));
        assert!(compile_regex("(?i)x", false).is_err());
        assert!(m("\\.", "."));
        assert!(!m("\\.", "x"));
        // Intervals as glibc reads them.
        assert!(
            m("^a{,2}$", "")
                && m("^a{,2}$", "aa")
                && !m("^a{,2}$", "aaa")
                && m("^(ab){,2}$", "abab")
        );
        assert!(
            m("^a{,}$", "aaa") && m("^a{,0}$", "") && !m("^a{,0}$", "a") && m("^a{,2}b$", "aab")
        );
        assert!(m("^x{1}{2}$", "xx") && mi("^A{,2}$", "aA"));
        for bad in [
            "^a{ 2}$", "^a{2 }$", "^a{}$", "^a{2$", "^{$", "{z}", "^a{x}$", "^a{2,1}$", "^a{,2",
        ] {
            assert!(compile_regex(bad, false).is_err(), "{bad}");
        }
    }

    #[test]
    fn value_lists_match_and_give_literals() {
        let list = |vs: &[&str]| vs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let tags = |v: &str| Tags::from_pairs([("a", "x"), ("k", v), ("z", "bus")]);
        let (eq, ne) = (
            TagFilter::Eq("k".into(), list(&["bus", "stop", "tram"])),
            TagFilter::Ne("k".into(), list(&["bus", "stop", "tram"])),
        );
        for (v, hit) in [
            ("bus", true),
            ("stop", true),
            ("tram", true),
            ("", false),
            ("bu", false),
            ("bus|tram", false),
            ("train", false),
            ("zoo", false),
        ] {
            assert_eq!(
                (eq.matches(&tags(v)), ne.matches(&tags(v))),
                (hit, !hit),
                "{v}"
            );
        }
        let other = Tags::from_pairs([("z", "bus")]);
        assert!(!eq.matches(&other) && ne.matches(&other));
        let two = Tags::from_pairs([("k", "bus"), ("k", "ferry")]);
        assert!(eq.matches(&two) && !ne.matches(&two));
        assert_eq!(
            eq.value_literals(),
            Some(vec![&b"bus"[..], b"stop", b"tram"])
        );
        assert!(eq.is_positive() && !ne.is_positive() && ne.value_literals().is_none());
        assert_eq!(
            TagFilter::Eq("k".into(), list(&["bus", "no"])).value_literals(),
            None
        );
        let many: Vec<String> = (10..27).map(|k| format!("w{k}")).collect();
        assert_eq!(
            TagFilter::Eq("k".into(), many[..16].to_vec())
                .value_literals()
                .map(|v| v.len()),
            Some(16)
        );
        assert_eq!(TagFilter::Eq("k".into(), many).value_literals(), None);
    }

    fn pre(re: &str, ci: bool) -> Option<Vec<String>> {
        let r = compile_regex(re, ci).unwrap();
        anchored_prefixes(&r).map(|v| {
            v.into_iter()
                .map(|b| String::from_utf8(b).unwrap())
                .collect()
        })
    }

    fn lits(re: &str, ci: bool) -> Option<Vec<String>> {
        let r = compile_regex(re, ci).unwrap();
        required_literals(r.as_str()).map(|v| {
            v.into_iter()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .collect()
        })
    }

    #[test]
    fn required_literals_of_common_regexes() {
        let v = |xs: &[&str]| Some(xs.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(lits("Zürich", false), v(&["Zürich"]));
        assert_eq!(lits("(Bahnhof|Station)", false), v(&["Bahnhof", "Station"]));
        assert_eq!(lits("ab", false), None);
        assert_eq!(lits("[[:alpha:]]+x", false), None);
        let many: Vec<String> = (10..27).map(|k| format!("w{k}x")).collect();
        assert_eq!(lits(&many.join("|"), false), None);
        assert_eq!(
            lits(&many[..16].join("|"), false).map(|v| v.len()),
            Some(16)
        );
        assert_eq!(lits("rue", true).map(|v| v.len()), Some(8));
        let mini = lits("Mini", true).unwrap();
        assert!(
            mini.len() == 16 && mini.contains(&"MINI".to_string()),
            "{mini:?}"
        );
        for s in ["Minigolf", "MINI pitch", "Kalamini"] {
            assert!(mini.iter().any(|x| s.contains(x.as_str())), "{s}");
        }
        assert_eq!(lits("Park", true).map(|v| v.len()), Some(24));
        // Longer words under ,i: none.
        assert_eq!(lits("Peletier", true), None);
        // The extractor cuts long alternatives itself: as before, 8 prefixes.
        assert_eq!(
            lits("^(улица Ленина|Ленина|Ленина улица)$", true).map(|v| v.len()),
            Some(8)
        );
    }

    #[test]
    fn anchored_prefixes_of_common_regexes() {
        let v = |xs: &[&str]| Some(xs.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(pre("^Aldi", false), v(&["Aldi"]));
        assert_eq!(
            pre("^(primary|secondary)$", false),
            v(&["primary", "secondary"])
        );
        assert_eq!(pre("^(a|ab|b)", false), v(&["a", "b"]));
        assert_eq!(pre("^ab", true), v(&["AB", "Ab", "aB", "ab"]));
        assert_eq!(pre("^Stra(ss|ß)e", false), v(&["Strasse", "Straße"]));
        // Not anchored, anchored in one branch only, or no fixed start.
        assert_eq!(pre("Aldi", false), None);
        assert_eq!(pre("^a|b", false), None);
        assert_eq!(pre("^.*x", false), None);
        assert_eq!(pre("^", false), None);
        assert_eq!(pre("^[[:alpha:]]", false), None);
        // Every value the regex matches starts with a prefix.
        for (re, vals) in [
            ("^Al(di|ber)", &["Aldi Süd", "Alberto", "Al"][..]),
            ("^(x|y)z?$", &["x", "yz", "q"]),
        ] {
            let r = compile_regex(re, false).unwrap();
            let ps = anchored_prefixes(&r).unwrap();
            for s in vals {
                if r.is_match(s) {
                    assert!(ps.iter().any(|p| s.as_bytes().starts_with(p)), "{re} {s}");
                }
            }
        }
    }
}

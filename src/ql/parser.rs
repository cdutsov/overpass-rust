//! Recursive descent parser for Overpass QL (see docs/spec/ql-grammar.md).

use super::ast::*;
use super::lexer::{Tok, Token, tokenize};
use crate::geo::BBox;
use crate::model::{ElemType, NOW, parse_stamp, parse_timestamp};
use anyhow::{Result, anyhow, bail};

pub fn parse(src: &str) -> Result<Script> {
    let trimmed = src.trim_start();
    if trimmed.is_empty() {
        if src.is_empty() {
            bail!("encoding error: Your input is empty.");
        }
        bail!("encoding error: Your input contains only whitespace.");
    }
    if trimmed.starts_with('<') {
        // The XML query language becomes QL text first.
        let ql = super::xml::to_ql(src)?;
        return parse_ql(&ql);
    }
    parse_ql(src)
}

fn parse_ql(src: &str) -> Result<Script> {
    let toks = tokenize(src)?;
    let mut p = Parser {
        toks,
        pos: 0,
        global_bbox: false,
        expr_depth: 0,
        depth: 0,
        ectx: ECtx::Set,
        regex_time: std::time::Duration::ZERO,
    };
    p.script()
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    global_bbox: bool,
    /// Current expression nesting, bounded to keep recursion off the stack limit.
    expr_depth: usize,
    /// Height of the tree of the expression parsed last (a literal: 1).
    /// Operator chains such as `1+1+1` nest without parentheses, and the
    /// evaluator, `Clone` and `Drop` recurse over the tree.
    depth: usize,
    /// What the expression being parsed can evaluate.
    ectx: ECtx,
    /// Time spent compiling regular expressions (`check_regex`).
    regex_time: std::time::Duration,
}

const MAX_EXPR_DEPTH: usize = 256;

/// Largest height of an expression tree. The evaluator takes less than
/// 1 kB of stack per level; query threads have 64 MB.
const MAX_EXPR_HEIGHT: usize = 1024;

/// Most fields of `[out:csv(...)]`.
const MAX_CSV_FIELDS: usize = 10_000;

const AGGREGATORS: &[&str] = &["u", "set", "min", "max", "sum", "count", "gcat"];

/// Where an expression is evaluated (C++ `QL_Context`): on a set (`make`,
/// `if`), on an element (`convert`, `(if:)`, `for`, aggregator arguments) or
/// on a member of an element (`per_member`, `per_vertex`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ECtx {
    Set,
    Elem,
    Member,
}

/// Value type of an expression (C++ `Eval_Return_Type`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ty {
    Str,
    Geom,
    /// A list of strings: only `keys()`, accepted only by `for (...)`.
    Container,
}

/// The date settings of a script, checked after all settings.
#[derive(Default)]
struct Dates {
    date: Option<String>,
    from: Option<String>,
    augmented: bool,
    line: usize,
}

impl Ty {
    fn name(self) -> &'static str {
        match self {
            Ty::Str => "string",
            Ty::Geom => "geometry",
            Ty::Container => "container",
        }
    }
}

/// Functions that need an element to evaluate (`t` stands for `t[...]`).
const ELEM_FUNCS: &[&str] = &[
    "t",
    "id",
    "type",
    "keys",
    "version",
    "timestamp",
    "changeset",
    "uid",
    "user",
    "is_closed",
    "geom",
    "length",
    "area_size",
    "lat",
    "lon",
    "is_tag",
    "count_tags",
    "count_members",
    "count_distinct_members",
    "count_by_role",
    "count_distinct_by_role",
    "per_member",
    "per_vertex",
];

/// Functions that need a member of an element.
const MEMBER_FUNCS: &[&str] = &["pos", "mtype", "ref", "role", "angle"];

fn ty_of(e: &Expr) -> Ty {
    match e {
        Expr::Call(n, _)
            if matches!(
                n.as_str(),
                "geom" | "center" | "trace" | "hull" | "pt" | "lstr" | "poly"
            ) =>
        {
            Ty::Geom
        }
        Expr::Agg { name, .. } if name == "gcat" => Ty::Geom,
        Expr::Call(n, _) if n == "keys" => Ty::Container,
        Expr::Ternary(_, a, _) => ty_of(a),
        _ => Ty::Str,
    }
}

/// Functions and aggregators whose C++ evaluator has another name.
const EVAL_NAMES: &[(&str, &str)] = &[
    ("t", "value"),
    ("keys", "all-keys"),
    ("count_tags", "prop-count"),
    ("count_members", "prop-count"),
    ("count_distinct_members", "prop-count"),
    ("count_by_role", "prop-count"),
    ("count_distinct_by_role", "prop-count"),
    ("geom", "geometry"),
    ("mtype", "membertype"),
    ("pt", "point"),
    ("lstr", "linestring"),
    ("poly", "polygon"),
    ("u", "union"),
    ("max", "umax"),
    ("gcat", "geom-concat"),
    ("count", "set-count"),
];

/// Names of the C++ evaluators of the operators, in the order of `BinOp`.
const BINARY_EVAL_NAMES: [&str; 12] = [
    "or",
    "and",
    "equal",
    "not-equal",
    "less",
    "less-equal",
    "greater",
    "greater-equal",
    "plus",
    "minus",
    "times",
    "divided-by",
];

/// Name of the C++ evaluator for an expression, as type errors show it.
fn eval_name(e: &Expr) -> String {
    let name = match e {
        Expr::Lit(_) => "fixed",
        Expr::Tag(_) => "value",
        Expr::Generic => "generic",
        Expr::SetProp { .. } => "set-key",
        Expr::Call(name, _) | Expr::Agg { name, .. } => EVAL_NAMES
            .iter()
            .find(|(n, _)| n == name)
            .map_or(name.as_str(), |(_, eval)| eval),
        Expr::Unary(UnOp::Not, _) => "not",
        Expr::Unary(UnOp::Neg, _) => "negate",
        Expr::Binary(op, ..) => BINARY_EVAL_NAMES[*op as usize],
        Expr::Ternary(..) => "ternary",
    };
    format!("eval-{}", name.replace('_', "-"))
}

fn parse_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// `strtoll(base 0)` followed by an optional binary or decimal suffix.
/// Unlike in C++, a leading zero does not mean octal.
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let digits_end = s
        .find(|c: char| !(c.is_ascii_alphanumeric()))
        .unwrap_or(s.len());
    let (num, rest) = s.split_at(digits_end);
    let (num, suffix) = match num.find(|c: char| !c.is_ascii_hexdigit() && c != 'x' && c != 'X') {
        Some(p) => (&num[..p], &num[p..]),
        None => (num, ""),
    };
    let suffix = format!("{}{}", suffix, rest.trim());
    let v: u64 = if let Some(h) = num.strip_prefix("0x").or_else(|| num.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()?
    } else {
        num.parse().ok()?
    };
    let mult: u64 = match suffix.trim() {
        "" => 1,
        "ki" => 1 << 10,
        "Mi" => 1 << 20,
        "Gi" => 1 << 30,
        "k" => 1_000,
        "M" => 1_000_000,
        "G" => 1_000_000_000,
        _ => return None,
    };
    let v = v.checked_mul(mult)?;
    (v > 0).then_some(v)
}

impl OutMode {
    fn parse(w: &str) -> Option<Self> {
        match w {
            "ids" => Some(OutMode::Ids),
            "skel" => Some(OutMode::Skel),
            "body" => Some(OutMode::Body),
            "tags" => Some(OutMode::Tags),
            "meta" => Some(OutMode::Meta),
            _ => None,
        }
    }
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)].tok
    }
    fn line(&self) -> usize {
        self.toks[self.pos].line
    }
    fn next(&mut self) -> Tok {
        let t = self.toks[self.pos].tok.clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn found(&self) -> String {
        match &self.toks[self.pos].tok {
            Tok::Word(w) => w.clone(),
            Tok::Str(s) => format!("\"{s}\""),
            Tok::Num(n) => n.clone(),
            Tok::P(p) => p.to_string(),
            Tok::Other(o) => o.clone(),
            Tok::Eof => "end of input".into(),
        }
    }
    fn err<T>(&self, msg: impl std::fmt::Display) -> Result<T> {
        if matches!(self.peek(), Tok::Eof) {
            bail!(
                "line {}: parse error: {} Unexpected end of input.",
                self.line(),
                msg
            )
        }
        bail!("line {}: parse error: {}", self.line(), msg)
    }
    fn expected_either<T>(&self, a: &str, b: &str) -> Result<T> {
        self.err(format!(
            "'{a}' or '{b}' expected - '{}' found.",
            self.quoted_found()
        ))
    }
    /// The next token as C++ shows it: strings with their quotes.
    fn quoted_found(&self) -> String {
        match self.peek() {
            Tok::Str(s) => format!("\"{s}\""),
            _ => self.found(),
        }
    }
    fn expected<T>(&self, what: &str) -> Result<T> {
        self.err(format!("'{what}' expected - '{}' found.", self.found()))
    }
    fn static_err<T>(&self, line: usize, msg: impl std::fmt::Display) -> Result<T> {
        bail!("line {line}: static error: {msg}")
    }
    fn is_p(&self, p: &str) -> bool {
        matches!(self.peek(), Tok::P(x) if *x == p)
    }
    fn peek_word(&self) -> Option<&str> {
        match self.peek() {
            Tok::Word(w) => Some(w),
            _ => None,
        }
    }
    fn is_word(&self, w: &str) -> bool {
        self.peek_word() == Some(w)
    }
    fn eat_p(&mut self, p: &str) -> bool {
        if self.is_p(p) {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect_p(&mut self, p: &str) -> Result<()> {
        if self.eat_p(p) {
            Ok(())
        } else {
            self.expected(p)
        }
    }
    fn ident(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Tok::Word(w) => {
                self.next();
                Ok(w)
            }
            _ => self.err(format!("{what} expected - '{}' found.", self.found())),
        }
    }
    /// TEXT acceptor: string, word, or number token (verbatim).
    fn text(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Tok::Word(w) => {
                self.next();
                Ok(w)
            }
            Tok::Str(s) => {
                self.next();
                Ok(s)
            }
            Tok::Num(n) => {
                self.next();
                Ok(n)
            }
            _ => self.err(format!("{what} expected - '{}' found.", self.found())),
        }
    }
    /// C++ reads a word in place of a coordinate as 0 and searches there; here it is an error.
    fn number(&mut self, what: &str) -> Result<f64> {
        let line = self.line();
        let neg = self.eat_p("-");
        let t = self.text(what)?;
        let v = parse_number(&t)
            .ok_or_else(|| anyhow!("line {line}: parse error: {what} expected - '{t}' found."))?;
        Ok(if neg { -v } else { v })
    }
    /// `.name` set reference
    fn set_name(&mut self) -> Result<String> {
        self.expect_p(".")?;
        self.ident("Variable")
    }
    fn opt_into(&mut self) -> Result<String> {
        if self.eat_p("->") {
            self.set_name()
        } else {
            Ok("_".into())
        }
    }

    fn script(&mut self) -> Result<Script> {
        let mut settings = Settings::default();
        if self.is_p("[") {
            let mut dates = Dates::default();
            while self.is_p("[") {
                self.setting(&mut settings, &mut dates)?;
            }
            dates.line = self.line();
            self.expect_p(";")?;
            self.apply_dates(&mut settings, dates)?;
        }
        self.global_bbox = settings.bbox.is_some();
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Tok::Eof) {
            stmts.push(self.stmt(0)?);
        }
        if settings.out == OutFormat::Pbf {
            if let Err((line, msg)) = crate::output::pbf::check(&stmts) {
                return self.static_err(line, msg);
            }
        }
        Ok(Script { settings, stmts })
    }

    /// The checks of the C++ `osm-script` statement on its date attributes.
    fn apply_dates(&self, s: &mut Settings, d: Dates) -> Result<()> {
        let form =
            "must be empty or contain a timestamp exactly in the form \"yyyy-mm-ddThh:mm:ssZ\".";
        if let Some(v) = d.date.as_deref().filter(|v| !v.is_empty()) {
            s.date = parse_stamp(v);
            if s.date == 0 {
                return self.static_err(d.line, format!("The attribute \"date\" {form}"));
            }
        }
        if let Some(v) = d.from.as_deref().filter(|v| !v.is_empty()) {
            let from = parse_stamp(v);
            if from == 0 {
                return self.static_err(d.line, format!("The attribute \"from\" {form}"));
            }
            if !matches!(s.out, OutFormat::Xml) {
                return self.static_err(
                    d.line,
                    "The selected output format does not support the diff or adiff mode.",
                );
            }
            s.diff_from = Some(from);
            s.augmented = d.augmented;
        } else if d.augmented {
            return self.static_err(
                d.line,
                "The attribute \"augmented\" can only be set if the attribute \"from\" is set.",
            );
        }
        Ok(())
    }

    fn setting(&mut self, s: &mut Settings, dates: &mut Dates) -> Result<()> {
        self.expect_p("[")?;
        let line = self.line();
        let key = self.ident("Keyword")?;
        // C++ checks the syntax first: a colon, then the value(s), then ']';
        // an unknown name is a static error afterwards.
        self.expect_p(":")?;
        match key.as_str() {
            "date" | "diff" | "adiff" => self.date_setting(&key, dates)?,
            _ => self.script_setting(&key, line, s)?,
        }
        self.expect_p("]")
    }

    fn script_setting(&mut self, key: &str, line: usize, s: &mut Settings) -> Result<()> {
        match key {
            "out" => s.out = self.output_format()?,
            "timeout" => {
                s.timeout = self.size_setting(line, "timeout")?.min(u32::MAX as u64) as u32
            }
            "maxsize" => s.maxsize = Some(self.size_setting(line, "element-limit")?),
            "bbox" => s.bbox = Some(self.bbox_setting(line)?),
            _ => return self.unknown_setting(key, line),
        }
        Ok(())
    }

    fn unknown_setting(&mut self, key: &str, line: usize) -> Result<()> {
        self.text("Value")?;
        self.expect_p("]")?;
        self.static_err(
            line,
            format!("Unknown attribute \"{key}\" in element \"osm-script\"."),
        )
    }

    fn output_format(&mut self) -> Result<OutFormat> {
        let f = self.text("Value")?;
        match f.as_str() {
            "xml" => Ok(OutFormat::Xml),
            "json" => Ok(OutFormat::Json),
            "pbf" => Ok(OutFormat::Pbf),
            "csv" => Ok(OutFormat::Csv(self.csv_spec()?)),
            _ => self.err(format!("Unknown output format: {f}")),
        }
    }

    fn size_setting(&mut self, line: usize, attr: &str) -> Result<u64> {
        // Every token up to ']' is the value; a malformed one is the
        // C++ static error below.
        let mut v = self.text("Value")?;
        while !self.is_p("]") && !matches!(self.peek(), Tok::Eof) {
            v.push(' ');
            v.push_str(&self.found());
            self.next();
        }
        let Some(n) = parse_size(&v) else {
            return self.static_err(
                line,
                format!("For the attribute \"{attr}\" of the element \"osm-script\" the only allowed values are positive integers optionally with suffix \"ki\", \"Mi\", or \"Gi\"."),
            );
        };
        Ok(n)
    }

    fn bbox_setting(&mut self, line: usize) -> Result<BBox> {
        let mut nums = vec![self.number("Number")?];
        while self.eat_p(",") {
            nums.push(self.number("Number")?);
        }
        if nums.len() != 4 {
            return self.static_err(line, "A bounding box needs four comma-separated values.");
        }
        let b = BBox {
            south: nums[0],
            west: nums[1],
            north: nums[2],
            east: nums[3],
        };
        if !(-90.0..=90.0).contains(&b.south) || !(-90.0..=90.0).contains(&b.north) {
            return self.static_err(
                line,
                "Latitudes in bounding boxes must be between -90.0 and 90.0.",
            );
        }
        if !(-180.0..=180.0).contains(&b.west) || !(-180.0..=180.0).contains(&b.east) {
            return self.static_err(
                line,
                "Longitudes in bounding boxes must be between -180.0 and 180.0.",
            );
        }
        Ok(b)
    }

    fn date_setting(&mut self, key: &str, dates: &mut Dates) -> Result<()> {
        let value = self.text("Value")?;
        if key == "date" {
            dates.date = Some(value);
            return Ok(());
        }
        dates.from = Some(value);
        dates.augmented |= key == "adiff";
        if self.eat_p(",") {
            dates.date = Some(self.text("Value")?);
        } else if !self.is_p("]") {
            return self.expected_either(",", "]");
        }
        Ok(())
    }

    /// TEXT that may be a negative number.
    fn text_or_negative(&mut self) -> Result<String> {
        if self.eat_p("-") {
            return Ok(format!("-{}", self.text("Value")?));
        }
        self.text("Value")
    }

    fn csv_spec(&mut self) -> Result<CsvSpec> {
        let mut spec = CsvSpec {
            fields: Vec::new(),
            header: true,
            separator: "\t".into(),
        };
        self.expect_p("(")?;
        loop {
            let special = self.eat_p("::");
            let name = self.text("CSV format specification")?;
            spec.fields.push(if special {
                CsvField::Special(name)
            } else {
                CsvField::Tag(name)
            });
            if !self.eat_p(",") {
                break;
            }
            // Every element is a line with all fields: with 400,000 of them,
            // the lines that are formatted at a time (8192) took 3 GB.
            if spec.fields.len() >= MAX_CSV_FIELDS {
                return self.static_err(
                    self.line(),
                    format!("The CSV format takes at most {MAX_CSV_FIELDS} fields."),
                );
            }
        }
        if self.eat_p(";") {
            let h = self.text("CSV output header line (true or false)")?;
            spec.header = h != "false";
            if self.eat_p(";") {
                spec.separator = self.text("CSV separator character")?;
            }
        }
        self.expect_p(")")?;
        Ok(spec)
    }

    fn bbox_static(&self, line: usize, elem: &str, b: BBox) -> Result<BBox> {
        for (name, v) in [("s", b.south), ("n", b.north)] {
            if v < -90.0 || v > 90.0 {
                return self.static_err(line, format!("For the attribute \"{name}\" of the element \"{elem}\" the only allowed values are floats between -90.0 and 90.0."));
            }
        }
        for (name, v) in [("w", b.west), ("e", b.east)] {
            if v < -180.0 || v > 180.0 {
                return self.static_err(line, format!("For the attribute \"{name}\" of the element \"{elem}\" the only allowed values are floats between -180.0 and 180.0."));
            }
        }
        if b.south > b.north {
            return self.static_err(line, format!("The value of attribute \"n\" of the element \"{elem}\" must always be greater or equal than the value of attribute \"s\"."));
        }
        Ok(b)
    }

    fn block(&mut self, depth: usize) -> Result<Vec<Stmt>> {
        let close = if self.eat_p("{") {
            "}"
        } else if self.eat_p("(") {
            ")"
        } else {
            return self.err(format!("'(' or '{{' expected - '{}' found.", self.found()));
        };
        let mut body = Vec::new();
        while !self.is_p(close) {
            if matches!(self.peek(), Tok::Eof) {
                return self.expected(close);
            }
            body.push(self.stmt(depth + 1)?);
        }
        self.next();
        Ok(body)
    }

    fn end(&mut self) -> Result<()> {
        self.expect_p(";")
    }

    fn stmt(&mut self, depth: usize) -> Result<Stmt> {
        if depth >= 1023 {
            return self.err("Nesting of statements is limited to 1023 levels");
        }
        let line = self.line();
        if self.is_p("(") {
            return self.union(depth);
        }
        match self.peek_word() {
            Some("foreach" | "for") => self.loop_stmt(depth, line),
            Some("complete") => self.complete_stmt(depth, line),
            Some("if") => self.if_stmt(depth, line),
            Some("retro") => self.retro_stmt(depth, line),
            Some("timeline") => self.timeline_stmt(line),
            _ => self.prefixed_stmt(depth, line),
        }
    }

    fn opt_input(&mut self) -> Result<Option<String>> {
        if self.is_p(".") {
            Ok(Some(self.set_name()?))
        } else {
            Ok(None)
        }
    }

    fn loop_stmt(&mut self, depth: usize, line: usize) -> Result<Stmt> {
        let keyed = self.is_word("for");
        self.next();
        let input = self.opt_input()?.unwrap_or_else(|| "_".into());
        let var = if self.eat_p("->") {
            Some(self.set_name()?)
        } else {
            None
        };
        let key = if keyed { Some(self.for_key()?) } else { None };
        let body = self.block(depth + 1)?;
        self.eat_p(";");
        let kind = match key {
            Some(key) => StmtKind::For {
                input,
                var,
                key,
                body,
            },
            None => StmtKind::Foreach { input, var, body },
        };
        Ok(Stmt {
            kind,
            into: "_".into(),
            line,
        })
    }

    fn for_key(&mut self) -> Result<Expr> {
        self.expect_p("(")?;
        let saved = std::mem::replace(&mut self.ectx, ECtx::Elem);
        let e = self.expr();
        self.ectx = saved;
        let e = e?;
        if ty_of(&e) != Ty::Container {
            self.want(&e, Ty::Str, "string or container")?;
        }
        self.expect_p(")")?;
        Ok(e)
    }

    fn complete_stmt(&mut self, depth: usize, line: usize) -> Result<Stmt> {
        self.next();
        let limit = if self.eat_p("(") {
            let t = self.text("maximum loop number")?;
            self.expect_p(")")?;
            let n: u64 = t.parse().unwrap_or(0);
            if !(1..=1_048_576).contains(&n) {
                return self.static_err(line, "For the attribute \"maxnum\" of the element \"complete\" the only allowed values are positive integers between 1 and 1048576.");
            }
            Some(n)
        } else {
            None
        };
        let input = self.opt_input()?.unwrap_or_else(|| "_".into());
        let into = self.opt_into()?;
        let body = self.block(depth)?;
        self.eat_p(";");
        Ok(Stmt {
            kind: StmtKind::Complete {
                input,
                var: Some(into.clone()),
                limit,
                body,
            },
            into,
            line,
        })
    }

    fn if_stmt(&mut self, depth: usize, line: usize) -> Result<Stmt> {
        self.next();
        self.expect_p("(")?;
        let cond = self.typed(ECtx::Set, Ty::Str, "string")?;
        self.expect_p(")")?;
        let then = self.block(depth)?;
        let els = if self.is_word("else") {
            self.next();
            self.block(depth)?
        } else {
            Vec::new()
        };
        self.eat_p(";");
        Ok(Stmt {
            kind: StmtKind::If { cond, then, els },
            into: "_".into(),
            line,
        })
    }

    fn retro_stmt(&mut self, depth: usize, line: usize) -> Result<Stmt> {
        self.next();
        self.expect_p("(")?;
        if self.is_p(")") {
            return self.err("Evaluator expected, but empty token found.");
        }
        let date = self.typed(ECtx::Set, Ty::Str, "string")?;
        self.expect_p(")")?;
        let body = self.block(depth)?;
        self.eat_p(";");
        Ok(Stmt {
            kind: StmtKind::Retro { date, body },
            into: "_".into(),
            line,
        })
    }

    fn stmt_end(&mut self) -> Result<String> {
        let into = self.opt_into()?;
        self.end()?;
        Ok(into)
    }

    fn timeline_stmt(&mut self, line: usize) -> Result<Stmt> {
        self.next();
        self.expect_p("(")?;
        let etype = self.text("OSM base type")?;
        self.expect_p(",")?;
        let id = self.text("OSM element id")?;
        let version = if self.eat_p(",") {
            Some(self.text("Number")?)
        } else {
            None
        };
        self.expect_p(")")?;
        let into = self.stmt_end()?;
        // Syntax errors take precedence over invalid attribute values.
        let kind = self.timeline_kind(line, &etype, &id, version)?;
        Ok(Stmt { kind, into, line })
    }

    fn timeline_kind(
        &self,
        line: usize,
        etype: &str,
        id: &str,
        version: Option<String>,
    ) -> Result<StmtKind> {
        let etype = match etype {
            "node" => ElemType::Node,
            "way" => ElemType::Way,
            "rel" | "relation" => ElemType::Relation,
            _ => return self.static_err(line, "For the attribute \"type\" of the element \"timeline\" the only allowed values are \"node\", \"way\", or \"relation\"."),
        };
        let id = atoll(id);
        if id == 0 {
            return self.static_err(line, "For the attribute \"ref\" of the element \"timeline\" the only allowed values are positive integers.");
        }
        let version = match version {
            None => 0,
            Some(v) if v.is_empty() => 0,
            Some(v) => match atoll(&v) {
                0 => return self.static_err(line, "For the attribute \"version\" of the element \"timeline\" the only allowed values are positive integers."),
                n => n as u32,
            },
        };
        Ok(StmtKind::Timeline {
            etype,
            id: id as u64,
            version,
        })
    }

    fn prefixed_stmt(&mut self, depth: usize, line: usize) -> Result<Stmt> {
        let set = self.opt_input()?;
        let explicit = set.is_some();
        let input = set.unwrap_or_else(|| "_".into());
        match self.peek_word() {
            Some("out") => {
                self.next();
                let opts = self.out_opts()?;
                let line = self.line();
                self.end()?;
                Ok(Stmt {
                    kind: StmtKind::Out { input, opts },
                    into: "_".into(),
                    line,
                })
            }
            Some("compare") => self.compare_stmt(depth, line, input),
            _ => {
                let kind = self.set_or_query(line, input, explicit)?;
                let into = self.stmt_end()?;
                Ok(Stmt { kind, into, line })
            }
        }
    }

    fn set_or_query(&mut self, line: usize, input: String, explicit: bool) -> Result<StmtKind> {
        if let Some(op) = self.recurse_op() {
            return Ok(StmtKind::Recurse { op, input });
        }
        match self.peek_word() {
            Some("is_in") => {
                self.next();
                let coord = if self.eat_p("(") {
                    Some(self.is_in_coord(line)?)
                } else {
                    None
                };
                Ok(StmtKind::IsIn { input, coord })
            }
            Some("map_to_area") => {
                self.next();
                Ok(StmtKind::MapToArea { input })
            }
            Some("make" | "convert") => self.make_stmt(line, input, explicit),
            Some("local") => self.static_err(
                line,
                "The statement \"local\" is not supported by this server yet.",
            ),
            _ if explicit => Ok(StmtKind::Item { set: input }),
            _ => self.query_stmt(),
        }
    }

    fn recurse_op(&mut self) -> Option<RecurseOp> {
        let op = match self.peek() {
            Tok::P("<") => RecurseOp::Up,
            Tok::P("<<") => RecurseOp::UpRel,
            Tok::P(">") => RecurseOp::Down,
            Tok::P(">>") => RecurseOp::DownRel,
            _ => return None,
        };
        self.next();
        Some(op)
    }

    fn is_in_coord(&mut self, line: usize) -> Result<(f64, f64)> {
        let lat = self.number("Number")?;
        if !self.eat_p(",") {
            return self.static_err(line, "For the attribute \"lon\" of the element \"coord-query\" the only allowed values are floats between -180.0 and 180.0.");
        }
        let lon = self.number("Number")?;
        self.expect_p(")")?;
        if lat < -90.0 || lat > 90.0 {
            return self.static_err(line, "For the attribute \"lat\" of the element \"coord-query\" the only allowed values are floats between -90.0 and 90.0.");
        }
        if lon < -180.0 || lon > 180.0 {
            return self.static_err(line, "For the attribute \"lon\" of the element \"coord-query\" the only allowed values are floats between -180.0 and 180.0.");
        }
        Ok((lat, lon))
    }

    fn make_stmt(&mut self, line: usize, input: String, explicit: bool) -> Result<StmtKind> {
        let convert = self.is_word("convert");
        self.next();
        if !convert && explicit {
            return self.static_err(line, "Unknown attribute \"from\" in element \"make\".");
        }
        let name = match self.peek() {
            Tok::Word(_) => self.ident("Element class name")?,
            _ => {
                return self
                    .static_err(line, "The attribute type must be set to a nonempty string.");
            }
        };
        let entries = self.make_entries(convert)?;
        if convert {
            Ok(StmtKind::Convert {
                input,
                name,
                entries,
            })
        } else {
            Ok(StmtKind::Make { name, entries })
        }
    }

    fn compare_stmt(&mut self, depth: usize, line: usize, input: String) -> Result<Stmt> {
        self.next();
        let delta = self.compare_delta()?;
        let into = self.opt_into()?;
        let mut body = Vec::new();
        if self.is_p("(") || self.is_p("{") {
            body = self.block(depth)?;
            self.eat_p(";");
        } else {
            self.end()?;
        }
        Ok(Stmt {
            kind: StmtKind::Compare { input, delta, body },
            into,
            line,
        })
    }

    fn compare_delta(&mut self) -> Result<Option<Expr>> {
        if !self.eat_p("(") {
            return Ok(None);
        }
        let mut delta = None;
        if self.is_word("delta") {
            self.next();
            self.expect_p(":")?;
            if self.is_p(")") {
                return self.err("Evaluator expected, but empty token found.");
            }
            delta = Some(self.typed(ECtx::Elem, Ty::Str, "string")?);
            if self.is_p(",") {
                return self.err("\",\" cannot be used as binary operator");
            }
        }
        self.expect_p(")")?;
        Ok(delta)
    }

    fn query_stmt(&mut self) -> Result<StmtKind> {
        let Tok::Word(w) = self.peek() else {
            return self.err(format!("Unknown type \"{}\"", self.found()));
        };
        let Some(types) = Types::parse(w) else {
            return self.err(format!("Unknown type \"{w}\""));
        };
        self.next();
        let filters = self.query_filters(&types)?;
        if filters.is_empty() && !self.global_bbox {
            return self.err("An empty query is not allowed");
        }
        Ok(StmtKind::Query { types, filters })
    }

    fn union(&mut self, depth: usize) -> Result<Stmt> {
        let line = self.line();
        self.expect_p("(")?;
        let mut items = Vec::new();
        let mut minus: Option<Stmt> = None;
        while !self.is_p(")") {
            if matches!(self.peek(), Tok::Eof) {
                return self.expected(")");
            }
            if !items.is_empty() && self.is_p("-") && minus.is_none() && items.len() == 1 {
                self.next();
                let m = self.stmt(depth + 2)?;
                if matches!(m.kind, StmtKind::Out { .. }) {
                    return self.static_err(
                        m.line,
                        "Element \"print\" cannot be subelement of element \"difference\".",
                    );
                }
                if matches!(m.kind, StmtKind::Retro { .. }) {
                    return self.static_err(
                        m.line,
                        "Element \"retro\" cannot be subelement of element \"difference\".",
                    );
                }
                minus = Some(m);
                if !self.is_p(")") {
                    return self.err("difference always requires two operands");
                }
                break;
            }
            let s = self.stmt(depth + 2)?;
            if matches!(s.kind, StmtKind::Out { .. }) {
                return self.static_err(
                    s.line,
                    "Element \"print\" cannot be subelement of element \"union\".",
                );
            }
            items.push(s);
        }
        if let Some(s) = items
            .iter()
            .find(|s| matches!(s.kind, StmtKind::Retro { .. }))
        {
            let parent = if minus.is_some() {
                "difference"
            } else {
                "union"
            };
            return self.static_err(
                s.line,
                format!("Element \"retro\" cannot be subelement of element \"{parent}\"."),
            );
        }
        self.expect_p(")")?;
        let into = self.opt_into()?;
        self.end()?;
        let kind = match minus {
            Some(m) => StmtKind::Difference(Box::new(items.remove(0)), Box::new(m)),
            None => StmtKind::Union(items),
        };
        Ok(Stmt { kind, into, line })
    }

    fn out_opts(&mut self) -> Result<OutOpts> {
        let mut o = OutOpts::default();
        loop {
            match self.peek() {
                Tok::Word(w) => {
                    self.out_option(&mut o, w)?;
                    self.next();
                }
                Tok::Num(n) => {
                    let digits: String = n.chars().take_while(|c| c.is_ascii_digit()).collect();
                    self.next();
                    o.limit = Some(
                        digits
                            .parse::<u64>()
                            .unwrap_or(u64::MAX)
                            .min(u32::MAX as u64),
                    );
                }
                Tok::P("(") => o.geom_bbox = Some(self.print_bbox()?),
                Tok::P(";") | Tok::Eof => break,
                _ => return self.err(format!("Invalid parameter for print: \"{}\"", self.found())),
            }
        }
        Ok(o)
    }

    fn out_option(&self, o: &mut OutOpts, w: &str) -> Result<()> {
        if let Some(mode) = OutMode::parse(w) {
            o.mode = mode;
            o.count = false;
            return Ok(());
        }
        match w {
            "count" => o.count = true,
            "noids" => o.noids = true,
            "geom" => o.geom = GeomMode::Geom,
            "bb" => o.geom = GeomMode::Bb,
            "center" => o.geom = GeomMode::Center,
            "qt" => o.order = Order::Quadtile,
            "asc" => o.order = Order::Id,
            "quirks" => {
                return self.static_err(
                    self.line(),
                    "For the attribute \"mode\" of the element \"print\" the only allowed values are \"ids_only\", \"skeleton\", \"body\", \"tags\",  \"count\", or \"meta\".",
                );
            }
            _ => return self.err(format!("Invalid parameter for print: \"{w}\"")),
        }
        Ok(())
    }

    fn print_bbox(&mut self) -> Result<BBox> {
        let line = self.line();
        self.next();
        let south = self.number("Number")?;
        self.expect_p(",")?;
        let west = self.number("Number")?;
        self.expect_p(",")?;
        let north = self.number("Number")?;
        self.expect_p(",")?;
        let east = self.number("Number")?;
        self.expect_p(")")?;
        self.bbox_static(
            line,
            "print",
            BBox {
                south,
                west,
                north,
                east,
            },
        )
    }

    fn query_filters(&mut self, types: &Types) -> Result<Vec<Filter>> {
        let mut tags = Vec::new();
        let mut parens = Vec::new();
        if self.is_p(".") {
            tags.push(Filter::Input(self.set_name()?));
        }
        loop {
            if self.is_p("[") {
                tags.push(self.tag_filter()?);
            } else if self.is_p("(") {
                parens.push(self.paren_filter(types)?);
            } else if self.is_p(".") {
                tags.push(Filter::Input(self.set_name()?));
            } else {
                break;
            }
        }
        tags.extend(parens);
        Ok(tags)
    }

    fn tag_filter(&mut self) -> Result<Filter> {
        let line = self.line();
        self.expect_p("[")?;
        let key_regex = self.eat_p("~");
        if self.eat_p("!") {
            return self.absent_key(line);
        }
        let key = self.text("Key")?;
        let neg = self.eat_p("!");
        match self.peek() {
            Tok::P("]") => {
                self.next();
                self.literal_key(key_regex)?;
                self.check_key(line, &key)?;
                Ok(Filter::HasKey(key))
            }
            Tok::P("=" | "!=") => {
                self.literal_key(key_regex)?;
                self.tag_values(line, key)
            }
            Tok::P("~") => self.tag_regex(line, key, key_regex, neg),
            _ => self.err(format!(
                "'!', '~', '=', '!=', or ']'  expected - '{}' found.",
                self.found()
            )),
        }
    }

    fn literal_key(&self, key_regex: bool) -> Result<()> {
        if key_regex {
            return self.err("A regular expression for a key can only be combined with a regular expression as value criterion");
        }
        Ok(())
    }

    fn check_key(&self, line: usize, key: &str) -> Result<()> {
        if key.is_empty() {
            return self.static_err(line, "For the attribute \"k\" of the element \"has-kv\" the only allowed values are non-empty strings.");
        }
        Ok(())
    }

    fn absent_key(&mut self, line: usize) -> Result<Filter> {
        let regex = self.eat_p("~");
        let key = self.text("Key")?;
        self.expect_p("]")?;
        self.check_key(line, &key)?;
        if regex {
            self.check_regex(line, &key, Flags::default())?;
            Ok(Filter::NotKeyRegex(key))
        } else {
            Ok(Filter::NotKey(key))
        }
    }

    fn tag_values(&mut self, line: usize, key: String) -> Result<Filter> {
        let ne = matches!(self.next(), Tok::P("!="));
        let mut values = vec![self.text("Value")?];
        while self.eat_p("|") {
            values.push(self.text("Value")?);
        }
        self.expect_p("]")?;
        self.check_key(line, &key)?;
        values.sort_unstable();
        values.dedup();
        Ok(if ne {
            Filter::Ne(key, values)
        } else {
            Filter::Eq(key, values)
        })
    }

    fn regex_flags(&mut self) -> Result<Flags> {
        if !self.eat_p(",") {
            return Ok(Flags::default());
        }
        let flags = match self.peek_word() {
            Some("i") => Flags {
                ci: true,
                accents: false,
            },
            Some("a") => Flags {
                ci: false,
                accents: true,
            },
            Some("ia" | "ai") => Flags {
                ci: true,
                accents: true,
            },
            _ => return self.expected_either("i", "a"),
        };
        self.next();
        Ok(flags)
    }

    fn tag_regex(
        &mut self,
        line: usize,
        key: String,
        key_regex: bool,
        neg: bool,
    ) -> Result<Filter> {
        self.next();
        let re = self.text("Value")?;
        let flags = self.regex_flags()?;
        self.expect_p("]")?;
        if key_regex {
            return self.key_regex_filter(line, key, re, flags, neg);
        }
        if re.is_empty() {
            self.check_key(line, &key)?;
            return Ok(Filter::HasKey(key));
        }
        self.check_regex(line, &re, flags)?;
        self.check_key(line, &key)?;
        Ok(Filter::Regex {
            key,
            re,
            flags,
            neg,
        })
    }

    fn key_regex_filter(
        &mut self,
        line: usize,
        key: String,
        re: String,
        flags: Flags,
        neg: bool,
    ) -> Result<Filter> {
        self.check_key(line, &key)?;
        if neg {
            return self.static_err(line, "In the element \"has-kv\" regular expressions on keys cannot be combined with negation.");
        }
        self.check_regex(line, &key, flags)?;
        self.check_regex(line, &re, flags)?;
        Ok(Filter::KeyRegex {
            key,
            value: re,
            flags,
        })
    }

    /// C++ reads the numbers of a `(...)` clause as expressions: a word,
    /// number, string or one of `| & \\ ~` after a number is "Operator
    /// expected"; `, ) ; ] } ->` end the number and leave the error, if any,
    /// to the clause. (Arithmetic inside the clause is not evaluated here.)
    fn after_clause_number(&self) -> Result<()> {
        match self.peek() {
            Tok::Word(_)
            | Tok::Num(_)
            | Tok::Str(_)
            | Tok::P("|" | "&" | "\\" | "~")
            | Tok::Other(_) => {
                self.err(format!("Operator expected, but \"{}\"found.", self.found()))
            }
            _ => Ok(()),
        }
    }

    fn paren_filter(&mut self, types: &Types) -> Result<Filter> {
        let line = self.line();
        self.expect_p("(")?;
        let f = match self.peek().clone() {
            Tok::Num(_) | Tok::P("-") => self.id_or_bbox(line)?,
            Tok::Word(w) => {
                self.next();
                self.named_filter(&w, types, line)?
            }
            Tok::P(")") => bail!("line 0: parse error: Unknown query clause"),
            Tok::P(_) => self.recurse_op_filter()?,
            _ => return self.err("Unknown query clause"),
        };
        self.expect_p(")")?;
        Ok(f)
    }

    fn named_filter(&mut self, name: &str, types: &Types, line: usize) -> Result<Filter> {
        match name {
            "id" => self.id_filter(types, line),
            "around" => self.around_filter(line),
            "poly" => self.poly_filter(line),
            "area" => self.area_filter(line),
            "pivot" => self.input_set().map(Filter::Pivot),
            "if" => {
                self.expect_p(":")?;
                self.typed(ECtx::Elem, Ty::Str, "string").map(Filter::If)
            }
            "newer" | "changed" | "user" | "uid" | "user_touched" | "uid_touched" => {
                self.meta_filter(name, line)
            }
            // Left over when the request omitted the bbox parameter.
            "bbox" => self.err("bbox requires four arguments"),
            _ => self.recurse_filter(name, types, line),
        }
    }

    fn input_set(&mut self) -> Result<String> {
        if self.is_p(".") {
            self.set_name()
        } else {
            Ok("_".into())
        }
    }

    fn comma_list<T>(&mut self, item: impl Fn(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut values = vec![item(self)?];
        while self.eat_p(",") {
            values.push(item(self)?);
        }
        Ok(values)
    }

    fn id_or_bbox(&mut self, line: usize) -> Result<Filter> {
        let vals = self.comma_list(|p| {
            let n = p.number("Number")?;
            p.after_clause_number()?;
            Ok(n)
        })?;
        if !self.is_p(")") {
            return self.expected(")");
        }
        match vals.as_slice() {
            [_] => self.checked_ids(line, vals),
            &[south, west, north, east] => self
                .bbox_static(
                    line,
                    "bbox-query",
                    BBox {
                        south,
                        west,
                        north,
                        east,
                    },
                )
                .map(Filter::BBox),
            _ => self.err("bbox requires four arguments"),
        }
    }

    fn id_filter(&mut self, types: &Types, line: usize) -> Result<Filter> {
        self.expect_p(":")?;
        let ids = self.comma_list(|p| p.number("OSM element id"))?;
        if types.derived {
            return self.static_err(line, "For the attribute \"type\" of the element \"id-query\" the only allowed values are \"node\", \"way\", \"relation\", or \"area\".");
        }
        self.checked_ids(line, ids)
    }

    fn checked_ids(&self, line: usize, ids: Vec<f64>) -> Result<Filter> {
        if ids.iter().any(|v| *v <= 0.0 || v.fract() != 0.0) {
            return self.static_err(line, "For the attribute \"ref\" of the element \"id-query\" the only allowed values are positive integers.");
        }
        Ok(Filter::Ids(ids.into_iter().map(|v| v as u64).collect()))
    }

    fn around_filter(&mut self, line: usize) -> Result<Filter> {
        let input = if self.is_p(".") {
            Some(self.set_name()?)
        } else {
            None
        };
        if !self.eat_p(":") {
            return self.err("around requires the radius as first argument");
        }
        let radius = self.number("Number")?;
        let mut coords = Vec::new();
        while self.eat_p(",") {
            coords.push(self.number("Number")?);
        }
        if coords.len() % 2 != 0 {
            return self.err("around requires an odd number of arguments");
        }
        if radius < 0.0 {
            return self.static_err(line, "For the attribute \"radius\" of the element \"around\" the only allowed values are nonnegative floats.");
        }
        let points: Vec<(f64, f64)> = coords.chunks(2).map(|c| (c[0], c[1])).collect();
        self.check_around_points(line, &points)?;
        Ok(Filter::Around {
            input,
            radius,
            points,
        })
    }

    fn check_around_points(&self, line: usize, points: &[(f64, f64)]) -> Result<()> {
        for (lat, lon) in points {
            if *lat < -90.0 || *lat > 90.0 {
                return self.static_err(line, "For the attribute \"lat\" of the element \"around\" the only allowed values are floats between -90.0 and 90.0.");
            }
            if *lon < -180.0 || *lon > 180.0 {
                return self.static_err(line, "For the attribute \"lon\" of the element \"around\" the only allowed values are floats between -180.0 and 180.0.");
            }
        }
        Ok(())
    }

    fn poly_filter(&mut self, line: usize) -> Result<Filter> {
        self.expect_p(":")?;
        let s = self.text("Value")?;
        let nums: Option<Vec<f64>> = s.split_whitespace().map(parse_number).collect();
        let Some(nums) = nums.filter(|n| n.len() % 2 == 0 && n.len() >= 6) else {
            return self.static_err(line, "For the attribute \"bounds\" of the element \"polygon-query\" the only allowed values are an even number of float values.");
        };
        let pts: Vec<(f64, f64)> = nums.chunks(2).map(|c| (c[0], c[1])).collect();
        if pts
            .iter()
            .any(|(lat, lon)| !(-90.0..=90.0).contains(lat) || !(-180.0..=180.0).contains(lon))
        {
            return self.static_err(line, "For the attribute \"bounds\" of the element \"polygon-query\" the only allowed values are pairs of latitudes and longitudes.");
        }
        Ok(Filter::Poly(pts))
    }

    fn area_filter(&mut self, line: usize) -> Result<Filter> {
        let set = self.input_set()?;
        let id = if self.eat_p(":") {
            // C++: atoll, then stored as a 32 bit area id.
            let v = atoll(&self.text("Value")?);
            if v <= 0 {
                return self.static_err(line, "For the attribute \"ref\" of the element \"area-query\" the only allowed values are positive integers.");
            }
            Some(v as u64 & 0xffff_ffff)
        } else {
            None
        };
        Ok(Filter::Area { set, id })
    }

    fn meta_filter(&mut self, name: &str, line: usize) -> Result<Filter> {
        match name {
            "newer" => self.newer_filter(line),
            "changed" => self.changed_filter(line),
            "user" => {
                self.expect_p(":")?;
                self.comma_list(|p| p.text("Value")).map(Filter::User)
            }
            "uid" => {
                self.expect_p(":")?;
                self.comma_list(|p| p.number("Value").map(|v| v as u32))
                    .map(Filter::Uid)
            }
            _ => self.touched_filter(name, line),
        }
    }

    fn newer_filter(&mut self, line: usize) -> Result<Filter> {
        self.expect_p(":")?;
        let s = self.text("Value")?;
        let Some(ts) = parse_timestamp(&s) else {
            return self.static_err(line, "The attribute \"than\" of the element \"newer\" must be a timestamp of the form \"YYYY-MM-DDThh:mm:ssZ\".");
        };
        Ok(Filter::Newer(ts))
    }

    fn touched_value(&mut self) -> Result<(String, bool)> {
        match self.peek().clone() {
            Tok::P(")") => Ok((String::new(), false)),
            Tok::Str(v) => {
                self.next();
                Ok((v, true))
            }
            Tok::Word(v) | Tok::Num(v) => {
                self.next();
                Ok((v, false))
            }
            _ => self.err(format!("Value expected - '{}' found.", self.found())),
        }
    }

    fn touched_filter(&mut self, name: &str, line: usize) -> Result<Filter> {
        // C++ reads everything up to the parenthesis, and
        // an empty name or an id of 0 is no user.
        let none = "Exactly one of the two attributes \"name\" and \"uid\" must be set.";
        let values = if self.eat_p(":") {
            self.comma_list(Self::touched_value)?
        } else {
            Vec::new()
        };
        if name == "user_touched" {
            if values.is_empty() || values.iter().any(|v| v.0.is_empty()) {
                return self.static_err(line, none);
            }
            Ok(Filter::UserTouched(
                values.into_iter().map(|v| v.0).collect(),
            ))
        } else {
            let ids: Vec<u32> = values
                .iter()
                .map(|(v, quoted)| if *quoted { 0 } else { atoll(v) as u32 })
                .collect();
            if ids.is_empty() || ids.contains(&0) {
                return self.static_err(line, none);
            }
            Ok(Filter::UidTouched(ids))
        }
    }

    fn changed_dates(&mut self) -> Result<(Option<String>, Option<String>)> {
        let comma = "Unexpected token \",\" after \"changed\"";
        if self.is_p(")") {
            return Ok((None, None));
        }
        if self.is_p(",") {
            return self.err(comma);
        }
        if !self.eat_p(":") {
            return self.err(format!("Operator expected, but \"{}\"found.", self.found()));
        }
        if self.is_p(")") {
            return self.err("Date required after \"changed\" with colon");
        }
        let since = self.text("Value")?;
        if !self.eat_p(",") {
            return Ok((Some(since.clone()), Some(since)));
        }
        if self.is_p(")") {
            return self.err(comma);
        }
        let until = self.text("Value")?;
        if self.is_p(",") {
            return self.err(comma);
        }
        Ok((Some(since), Some(until)))
    }

    fn changed_filter(&mut self, line: usize) -> Result<Filter> {
        let (since, until) = self.changed_dates()?;
        // A date of 19 characters or more, else `NOW`: the
        // error below then names it.
        let stamp = |v: &Option<String>| {
            v.as_deref()
                .map_or(NOW, |d| if d.len() >= 19 { parse_stamp(d) } else { NOW })
        };
        let (s, u) = (stamp(&since), stamp(&until));
        if since.is_some() && (s == 0 || s == NOW) {
            return self.static_err(line, "The attribute \"since\" must contain a timestamp exactly in the form \"yyyy-mm-ddThh:mm:ssZ\".");
        }
        if until.is_some() && (u == 0 || u == NOW) {
            return self.static_err(line, "The attribute \"until\" must contain a timestamp exactly in the form \"yyyy-mm-ddThh:mm:ssZ\".");
        }
        Ok(Filter::Changed { since: s, until: u })
    }

    fn recurse_op_filter(&mut self) -> Result<Filter> {
        let Some(op) = self.recurse_op() else {
            return self.err("Unknown query clause");
        };
        self.opt_input()?;
        Ok(Filter::RecurseOp(op))
    }

    fn recurse_filter(&mut self, name: &str, types: &Types, line: usize) -> Result<Filter> {
        let kind = match name {
            "w" => RecurseFilter::W,
            "r" => RecurseFilter::R,
            "bn" => RecurseFilter::Bn,
            "bw" => RecurseFilter::Bw,
            "br" => RecurseFilter::Br,
            "way_cnt" => RecurseFilter::WayCnt,
            "way_link" => RecurseFilter::WayLink,
            _ => return self.err("Unknown query clause"),
        };
        self.check_recurse_type(name, kind, types)?;
        self.recurse_arguments(kind, types, line)
    }

    fn check_recurse_type(&self, name: &str, kind: RecurseFilter, types: &Types) -> Result<()> {
        // Result types each recursion accepts, as the C++ factory checks them.
        let selected = (types.node, types.way, types.relation);
        let (ok, result) = match kind {
            RecurseFilter::R => (
                selected != (false, false, false),
                "nodes, ways, or relations",
            ),
            RecurseFilter::W | RecurseFilter::WayCnt | RecurseFilter::WayLink => {
                (selected == (true, false, false), "nodes")
            }
            RecurseFilter::Br | RecurseFilter::Bw => {
                (selected == (false, false, true), "relations")
            }
            RecurseFilter::Bn => (
                !types.node && (types.way || types.relation),
                "ways or relations",
            ),
        };
        if types.area || types.derived || !ok {
            return self.err(format!("A recursion of type '{name}' produces {result}."));
        }
        Ok(())
    }

    fn recurse_arguments(
        &mut self,
        kind: RecurseFilter,
        types: &Types,
        line: usize,
    ) -> Result<Filter> {
        let input = self.input_set()?;
        let (mut role, mut positions, mut count) = (None, None, None);
        if matches!(kind, RecurseFilter::WayCnt | RecurseFilter::WayLink) {
            count = Some(self.way_count(line)?);
        } else if self.eat_p(":") {
            let mut vals = self.comma_list(Self::text_or_negative)?;
            if self.recurse_uses_role(kind, types)? {
                // Only the first role is used, as in C++.
                role = Some(vals.swap_remove(0));
            } else {
                positions = Some(self.positions(line, &vals)?);
            }
        }
        Ok(Filter::Recurse {
            kind,
            input,
            role,
            positions,
            count,
        })
    }

    fn recurse_uses_role(&self, kind: RecurseFilter, types: &Types) -> Result<bool> {
        if kind == RecurseFilter::Bn && types.way && types.relation {
            return self.err("A recursion of type 'bn' cannot have restrictions.");
        }
        Ok(kind == RecurseFilter::R || types.relation)
    }

    fn way_count(&mut self, line: usize) -> Result<(u32, u32)> {
        // `:l`, `:l-u` or `:l-`; without a range nothing matches.
        if !self.eat_p(":") {
            return Ok((1, 0));
        }
        let lower = atoll(&self.text("Value")?);
        let upper = if !self.eat_p("-") {
            lower
        } else if self.is_p(")") {
            u32::MAX as i64
        } else {
            atoll(&self.text("Value")?)
        };
        if lower <= 0 {
            return self.static_err(line, "lower must be an integer greater or equal 1");
        }
        if upper < lower {
            return self.static_err(line, "upper must be an integer greater or equal lower");
        }
        Ok((
            lower.min(u32::MAX as i64) as u32,
            upper.min(u32::MAX as i64) as u32,
        ))
    }

    fn positions(&self, line: usize, vals: &[String]) -> Result<Vec<i64>> {
        let mut ps = Vec::with_capacity(vals.len());
        for v in vals {
            match atoll(v) {
                0 => return self.static_err(line, format!("Invalid pos '{v}' in positions list.")),
                p => ps.push(p),
            }
        }
        Ok(ps)
    }

    fn make_entries(&mut self, convert: bool) -> Result<Vec<MakeEntry>> {
        let ctx = if convert { ECtx::Elem } else { ECtx::Set };
        let mut out: Vec<MakeEntry> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        if self.is_p(";") || self.is_p("->") {
            return Ok(out);
        }
        loop {
            let line = self.line();
            let entry = self.make_entry(ctx, convert, line)?;
            if let MakeKey::Tag(k) | MakeKey::Remove(k) = &entry.key {
                if k.is_empty() {
                    return self.static_err(line, "For the statement \"set-prop\" in mode \"keytype\"=\"tag\", the attribute \"k\" must be nonempty.");
                }
                if !seen.insert(k.clone()) {
                    return self.static_err(
                        line,
                        format!("A key cannot be added twice to an element: \"{k}\""),
                    );
                }
            }
            out.push(entry);
            if !self.eat_p(",") {
                break;
            }
        }
        Ok(out)
    }

    fn make_entry(&mut self, ctx: ECtx, convert: bool, line: usize) -> Result<MakeEntry> {
        if self.eat_p("!") {
            return Ok(MakeEntry {
                key: MakeKey::Remove(self.text("Key")?),
                value: None,
            });
        }
        let key = self.property_key(convert, line)?;
        self.expect_p("=")?;
        let ty = if key == MakeKey::Geom {
            Ty::Geom
        } else {
            Ty::Str
        };
        Ok(MakeEntry {
            key,
            value: Some(self.rhs(ctx, ty, ty.name())?),
        })
    }

    fn property_key(&mut self, convert: bool, line: usize) -> Result<MakeKey> {
        match self.peek() {
            Tok::P("::") => {
                self.next();
                self.special_property(convert, line)
            }
            Tok::Word(_) if matches!(self.peek_at(1), Tok::P("::")) => {
                let from = self.ident("Variable")?;
                self.next();
                Ok(MakeKey::Generic { from: Some(from) })
            }
            _ => self.property_tag(line),
        }
    }

    fn special_property(&mut self, convert: bool, line: usize) -> Result<MakeKey> {
        if self.is_p("=") {
            if !convert {
                return self.static_err(
                    line,
                    "The generic tag set property can only be called from convert",
                );
            }
            return Ok(MakeKey::Generic { from: None });
        }
        match self.ident("Key")?.as_str() {
            "id" => Ok(MakeKey::Id),
            "geom" => Ok(MakeKey::Geom),
            _ => self.static_err(
                line,
                "The only allowed special properties are \"id\" and \"geometry\"",
            ),
        }
    }

    fn property_tag(&mut self, line: usize) -> Result<MakeKey> {
        let key = self.text("Key")?;
        match self.peek() {
            Tok::P("=") => Ok(MakeKey::Tag(key)),
            Tok::P(":" | "-" | ".") => self.static_err(line, format!("if special character \"{}\" is present in property name then the property name must be in quotes", self.found())),
            _ => self.static_err(line, "To set a property it must have a value to the right of the equal sign"),
        }
    }

    // --- Expressions (lowest precedence first); all binary operators are
    // left-associative, including the ternary.

    pub fn expr(&mut self) -> Result<Expr> {
        self.expr_depth += 1;
        if self.expr_depth > MAX_EXPR_DEPTH {
            return self.err(format!(
                "Expressions are limited to {MAX_EXPR_DEPTH} nested levels"
            ));
        }
        let r = self.expr_inner();
        self.expr_depth -= 1;
        r
    }

    /// An expression evaluated in context `ctx` that must have type `t`;
    /// `expectation` names the accepted types in the error.
    fn typed(&mut self, ctx: ECtx, t: Ty, expectation: &str) -> Result<Expr> {
        let saved = std::mem::replace(&mut self.ectx, ctx);
        let e = self.expr();
        self.ectx = saved;
        let e = e?;
        self.want(&e, t, expectation)?;
        Ok(e)
    }

    /// The value of a `make`/`convert` property. When it fails, C++ adds a
    /// second error for the property (one message per line here).
    fn rhs(&mut self, ctx: ECtx, t: Ty, expectation: &str) -> Result<Expr> {
        self.typed(ctx, t, expectation).map_err(|e| {
            anyhow::anyhow!(
                "{e}\nline {}: parse error: Property assignment needs a right-hand-side value",
                self.line()
            )
        })
    }

    /// C++ static check of an evaluator's type.
    fn want(&self, e: &Expr, t: Ty, expectation: &str) -> Result<()> {
        let got = ty_of(e);
        if got != t {
            return self.static_err(self.line(), format!("Evaluator for {expectation} expected, but function \"{}\" is an evaluator for {}.", eval_name(e), got.name()));
        }
        Ok(())
    }

    /// Arguments parsed in another context.
    fn args_in(&mut self, ctx: ECtx) -> Result<Vec<Expr>> {
        let saved = std::mem::replace(&mut self.ectx, ctx);
        let r = self.args();
        self.ectx = saved;
        r
    }

    /// C++ check that a function can evaluate an element or member here.
    fn check_context(&self, name: &str) -> Result<()> {
        if MEMBER_FUNCS.contains(&name) && self.ectx != ECtx::Member {
            return self.err(format!(
                "{name}(...) must be called in a context where it can evaluate an element's member"
            ));
        }
        if ELEM_FUNCS.contains(&name) && self.ectx == ECtx::Set {
            let shown = if name == "t" { "" } else { name };
            return self.err(format!(
                "{shown}(...) must be called in a context where it can evaluate an element"
            ));
        }
        Ok(())
    }

    fn expr_inner(&mut self) -> Result<Expr> {
        let mut c = self.or_expr()?;
        while self.eat_p("?") {
            let dc = self.depth;
            let a = self.or_expr()?;
            let da = self.depth;
            if !self.eat_p(":") {
                return self
                    .err("Operator \"?\" must have a \":\" operator as right-hand-side argument");
            }
            let b = self.or_expr()?;
            self.want(&c, Ty::Str, "string")?;
            let t = ty_of(&a);
            self.want(&b, t, t.name())?;
            self.grow(dc.max(da))?;
            c = Expr::Ternary(Box::new(c), Box::new(a), Box::new(b));
        }
        Ok(c)
    }

    fn or_expr(&mut self) -> Result<Expr> {
        let mut l = self.and_expr()?;
        while self.eat_p("||") {
            let dl = self.depth;
            let r = self.and_expr()?;
            l = self.binary(BinOp::Or, l, dl, r)?;
        }
        Ok(l)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let mut l = self.eq_expr()?;
        while self.eat_p("&&") {
            let dl = self.depth;
            let r = self.eq_expr()?;
            l = self.binary(BinOp::And, l, dl, r)?;
        }
        Ok(l)
    }

    fn eq_expr(&mut self) -> Result<Expr> {
        let mut l = self.rel_expr()?;
        loop {
            let op = if self.eat_p("==") {
                BinOp::Eq
            } else if self.eat_p("!=") {
                BinOp::Ne
            } else {
                break;
            };
            let dl = self.depth;
            let r = self.rel_expr()?;
            l = self.binary(op, l, dl, r)?;
        }
        Ok(l)
    }

    fn rel_expr(&mut self) -> Result<Expr> {
        let mut l = self.add_expr()?;
        loop {
            let op = if self.eat_p("<=") {
                BinOp::Le
            } else if self.eat_p(">=") {
                BinOp::Ge
            } else if self.eat_p("<") {
                BinOp::Lt
            } else if self.eat_p(">") {
                BinOp::Gt
            } else {
                break;
            };
            let dl = self.depth;
            let r = self.add_expr()?;
            l = self.binary(op, l, dl, r)?;
        }
        Ok(l)
    }

    /// Prefix minus binds like binary `+`/`-`: `-a*b` = `-(a*b)`, `-a+b` = `(-a)+b`.
    fn add_expr(&mut self) -> Result<Expr> {
        let mut l = if self.eat_p("-") {
            let e = self.add_operand()?;
            self.unary(UnOp::Neg, e)?
        } else {
            self.mul_expr()?
        };
        loop {
            let op = if self.eat_p("+") {
                BinOp::Add
            } else if self.eat_p("-") {
                BinOp::Sub
            } else if let Tok::Num(n) = self.peek().clone() {
                // `3-5` lexes as `3` `-5`: split back into a subtraction.
                if let Some(rest) = n.strip_prefix('-') {
                    self.toks[self.pos].tok = Tok::Num(rest.to_string());
                    BinOp::Sub
                } else {
                    break;
                }
            } else {
                break;
            };
            let dl = self.depth;
            let r = self.mul_expr()?;
            l = self.binary(op, l, dl, r)?;
        }
        Ok(l)
    }

    /// Operators take strings.
    /// `dl`: the height of `l`; `r` is the expression parsed last.
    fn binary(&mut self, op: BinOp, l: Expr, dl: usize, r: Expr) -> Result<Expr> {
        self.want(&l, Ty::Str, "string")?;
        self.want(&r, Ty::Str, "string")?;
        self.grow(dl)?;
        Ok(Expr::Binary(op, Box::new(l), Box::new(r)))
    }

    fn unary(&mut self, op: UnOp, e: Expr) -> Result<Expr> {
        self.want(&e, Ty::Str, "string")?;
        self.grow(0)?;
        Ok(Expr::Unary(op, Box::new(e)))
    }

    /// A node over the expression parsed last and others of height `other`
    /// at most: its height becomes the height of the expression parsed last.
    fn grow(&mut self, other: usize) -> Result<()> {
        self.depth = self.depth.max(other) + 1;
        if self.depth > MAX_EXPR_HEIGHT {
            return self.err(format!(
                "Expressions are limited to {MAX_EXPR_HEIGHT} nested operators"
            ));
        }
        Ok(())
    }

    fn add_operand(&mut self) -> Result<Expr> {
        let mut negs = 0;
        while self.eat_p("-") {
            negs += 1;
            if negs > MAX_EXPR_DEPTH {
                return self.err(format!(
                    "Expressions are limited to {MAX_EXPR_DEPTH} nested levels"
                ));
            }
        }
        let mut e = self.mul_expr()?;
        for _ in 0..negs {
            e = self.unary(UnOp::Neg, e)?;
        }
        Ok(e)
    }

    fn mul_expr(&mut self) -> Result<Expr> {
        let mut l = self.unary_expr()?;
        loop {
            let op = if self.eat_p("*") {
                BinOp::Mul
            } else if self.eat_p("/") {
                BinOp::Div
            } else if self.is_p("%") {
                return self.err("\"%\" cannot be used as binary operator");
            } else {
                break;
            };
            let dl = self.depth;
            let r = self.unary_expr()?;
            l = self.binary(op, l, dl, r)?;
        }
        Ok(l)
    }

    fn unary_expr(&mut self) -> Result<Expr> {
        if self.eat_p("!") {
            // `!!x` is a C++ parse error; `!a.f()` would bind `!` to the set
            // name in C++, which is never what is meant.
            if self.is_p("!") {
                return self.err("\"!\" cannot be used as binary operator");
            }
            if matches!(self.peek(), Tok::Word(_)) && matches!(self.peek_at(1), Tok::P(".")) {
                return self.err(
                    "Put parentheses around a set function after \"!\", e.g. !(a.count(nodes))",
                );
            }
            let e = self.primary()?;
            return self.unary(UnOp::Not, e);
        }
        self.primary()
    }

    fn args(&mut self) -> Result<Vec<Expr>> {
        self.expect_p("(")?;
        let mut args = Vec::new();
        if self.eat_p(")") {
            self.depth = 1;
            return Ok(args);
        }
        let mut deepest = 0;
        loop {
            args.push(self.expr()?);
            deepest = deepest.max(self.depth);
            if !self.eat_p(",") {
                break;
            }
        }
        self.expect_p(")")?;
        // the call or aggregator over its arguments
        self.depth = 0;
        self.grow(deepest)?;
        Ok(args)
    }

    fn primary(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Tok::Str(s) | Tok::Num(s) => {
                self.next();
                self.leaf(Expr::Lit(s))
            }
            Tok::P("(") => self.parentheses(),
            Tok::P("::") => self.generic(),
            Tok::Word(w) => {
                self.next();
                self.word_expr(w)
            }
            _ => self.no_operand(),
        }
    }

    /// An expression without others in it.
    fn leaf(&mut self, e: Expr) -> Result<Expr> {
        self.depth = 1;
        Ok(e)
    }

    fn parentheses(&mut self) -> Result<Expr> {
        self.next();
        if self.is_p(")") {
            return self.static_err(self.line(), "Empty parentheses cannot be evaluated.");
        }
        let e = self.expr()?;
        self.expect_p(")")?;
        Ok(e)
    }

    fn generic(&mut self) -> Result<Expr> {
        self.next();
        if let Some(w) = self.peek_word() {
            return self.err(format!(
                "\"::\" cannot be used as unary operator; use {w}() instead of ::{w}"
            ));
        }
        self.leaf(Expr::Generic)
    }

    /// The expression that starts with the word `w`, which is read already.
    fn word_expr(&mut self, w: String) -> Result<Expr> {
        match self.peek() {
            Tok::P("[") if w == "t" => self.tag_value(),
            Tok::P("(") => self.call(w),
            Tok::P(".") if matches!(self.peek_at(1), Tok::Word(_)) => self.set_expr(w),
            // C++ takes a word that strtod reads whole ("nan", "Inf",
            // "Infinity") as a number constant.
            _ if crate::exec::eval::num::dbl(&w).is_some() => self.leaf(Expr::Lit(w)),
            _ => bail!(
                "line {}: parse error: Put quotation marks around \"{w}\" if it should be a constant and not a tag evaluation.",
                self.line()
            ),
        }
    }

    /// `t[...]` from the bracket on.
    fn tag_value(&mut self) -> Result<Expr> {
        self.check_context("t")?;
        self.next();
        let k = self.expr()?;
        self.want(&k, Ty::Str, "string")?;
        self.expect_p("]")?;
        self.grow(0)?;
        Ok(match k {
            Expr::Lit(s) => Expr::Tag(s),
            other => Expr::Call("t".into(), vec![other]),
        })
    }

    /// A function or an aggregator from its parenthesis on.
    fn call(&mut self, name: String) -> Result<Expr> {
        if AGGREGATORS.contains(&name.as_str()) {
            return self.aggregator(None, name);
        }
        self.check_context(&name)?;
        let args = match name.as_str() {
            "is_tag"
            | "count_members"
            | "count_distinct_members"
            | "count_by_role"
            | "count_distinct_by_role" => self.literal_args(&name)?,
            _ => self.call_args(&name)?,
        };
        Ok(Expr::Call(name, args))
    }

    fn aggregator(&mut self, set: Option<String>, name: String) -> Result<Expr> {
        let args = self.agg_args(&name)?;
        Ok(Expr::Agg { set, name, args })
    }

    /// Literal arguments; bare words are allowed.
    fn literal_args(&mut self, name: &str) -> Result<Vec<Expr>> {
        self.expect_p("(")?;
        let mut args = Vec::new();
        while !self.is_p(")") {
            args.push(Expr::Lit(self.text("Value")?));
            if !self.eat_p(",") {
                break;
            }
        }
        self.expect_p(")")?;
        if args.is_empty() && matches!(name, "count_by_role" | "count_distinct_by_role") {
            return self.err(format!(
                "{name}() must have the name of the wanted role as argument"
            ));
        }
        self.depth = 2;
        Ok(args)
    }

    fn call_args(&mut self, name: &str) -> Result<Vec<Expr>> {
        let line = self.line();
        let member = matches!(name, "per_member" | "per_vertex");
        let args = if member {
            self.args_in(ECtx::Member)?
        } else {
            self.args()?
        };
        check_call(line, name, args.len())?;
        self.want_all(
            &args,
            if matches!(name, "center" | "trace" | "hull" | "lstr" | "poly") {
                Ty::Geom
            } else {
                Ty::Str
            },
        )?;
        Ok(args)
    }

    fn want_all(&self, args: &[Expr], t: Ty) -> Result<()> {
        args.iter().try_for_each(|a| self.want(a, t, t.name()))
    }

    /// `set.property` or `set.aggregator(...)` from the dot on.
    fn set_expr(&mut self, set: String) -> Result<Expr> {
        self.next();
        let name = self.ident("Keyword")?;
        if !self.is_p("(") {
            return self.leaf(Expr::SetProp { set, prop: name });
        }
        if !AGGREGATORS.contains(&name.as_str()) {
            return self.static_err(self.line(), format!("{name}(...) cannot have an input set"));
        }
        self.aggregator(Some(set).filter(|s| s != "_"), name)
    }

    /// The error for a token that cannot start an expression.
    fn no_operand(&self) -> Result<Expr> {
        // `.a.count(nodes)`: C++ reads it as a set that never exists (count 0,
        // keys empty), whatever `a` holds. The dot is a mistake for `a.count(nodes)`.
        if let (Tok::P("."), Tok::Word(name), Tok::P(".")) =
            (self.peek(), self.peek_at(1), self.peek_at(2))
        {
            let prop = match (self.peek_at(3), self.peek_at(4)) {
                (Tok::Word(w), Tok::P("(")) => format!("{w}(...)"),
                (Tok::Word(w), _) => w.clone(),
                _ => String::new(),
            };
            return self.err(format!("Write {name}.{prop} instead of .{name}.{prop}; inside an expression a set name comes without the dot."));
        }
        self.err(format!("Operator expected, but \"{}\"found.", self.found()))
    }

    /// Aggregator arguments; `count(nodes)` takes a bare type word.
    fn agg_args(&mut self, name: &str) -> Result<Vec<Expr>> {
        if name == "count" {
            self.expect_p("(")?;
            let w = self.ident("Keyword")?;
            if !matches!(
                w.as_str(),
                "nodes" | "ways" | "relations" | "deriveds" | "nwr" | "nw" | "wr" | "nr"
            ) {
                // C++ reports this one as a parse error.
                bail!(
                    "line {}: parse error: \"count\" accepts only one of \"nodes\", \"ways\", \"relations\", \"deriveds\", \"nwr\", \"nw\", \"wr\", or \"nr\" as type argument.",
                    self.line()
                );
            }
            self.expect_p(")")?;
            self.depth = 2;
            return Ok(vec![Expr::Lit(w)]);
        }
        let args = self.args_in(ECtx::Elem)?;
        if args.is_empty() {
            return self.static_err(self.line(), format!("{name}(...) needs an argument"));
        }
        self.want_all(&args, if name == "gcat" { Ty::Geom } else { Ty::Str })?;
        Ok(args)
    }
}

/// C `atoll`: leading whitespace, optional sign, digits; 0 if none.
fn atoll(s: &str) -> i64 {
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let mut v: i64 = 0;
    for c in digits.bytes().take_while(|c| c.is_ascii_digit()) {
        v = v.saturating_mul(10).saturating_add((c - b'0') as i64);
    }
    if neg { -v } else { v }
}

/// Function names and arities as the C++ evaluator factories check them.
fn check_call(line: usize, name: &str, n: usize) -> Result<()> {
    let need = match name {
        "number" | "is_number" | "suffix" | "abs" | "date" | "is_date" | "lrs_min" | "lrs_max"
        | "center" | "trace" | "hull" | "per_member" | "per_vertex" => 1,
        "pt" | "lrs_in" | "lrs_isect" | "lrs_union" => 2,
        "lstr" | "poly" | "id" | "type" | "version" | "timestamp" | "changeset" | "uid"
        | "user" | "keys" | "lat" | "lon" | "is_closed" | "length" | "area_size" | "geom"
        | "count_tags" | "pos" | "mtype" | "ref" | "role" | "angle" => 0,
        _ => bail!("line {line}: parse error: Function \"{name}\" not known"),
    };
    if n < need {
        match (name, need) {
            ("per_member" | "per_vertex", _) => {
                bail!("line {line}: parse error: {name}(...) must have one or more arguments")
            }
            (_, 2) => bail!("line {line}: parse error: {name}(...) needs two arguments"),
            _ => bail!("line {line}: parse error: {name}(...) needs an argument"),
        }
    }
    if need > 0 && n > need {
        bail!("line {line}: parse error: \",\" cannot be used as binary operator");
    }
    Ok(())
}

/// Time the regular expressions of one query may take to compile while it
/// is parsed. A large one (`\w{250}`: 250 Unicode classes) takes 0.04 s,
/// the word searches of clients with 60 classes 0.02 s; a query can hold
/// 60,000 of them per MB, and nothing else stops the parser.
const REGEX_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

impl Parser {
    fn check_regex(&mut self, line: usize, re: &str, flags: Flags) -> Result<()> {
        #[cfg(test)]
        let budget = tests::REGEX_BUDGET_MS
            .get()
            .map_or(REGEX_BUDGET, std::time::Duration::from_millis);
        #[cfg(not(test))]
        let budget = REGEX_BUDGET;
        if self.regex_time > budget {
            bail!(
                "line {line}: static error: The regular expressions of this query take too long to compile."
            );
        }
        let start = std::time::Instant::now();
        let ok = crate::exec::filter::compile_regex(re, flags).is_ok();
        self.regex_time += start.elapsed();
        if !ok {
            bail!("line {line}: static error: Invalid regular expression: \"{re}\"");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Operator chains nest without parentheses: `1+1+...` with 200,000
    /// terms overflowed the stack of the query thread (the process aborts).
    #[test]
    fn last_output_mode_wins() {
        for mode in ["ids", "skel", "body", "tags", "meta"] {
            for (words, count) in [
                (format!("count {mode}"), false),
                (format!("{mode} count"), true),
            ] {
                let script = parse(&format!("out {words} qt center noids;")).unwrap();
                let StmtKind::Out { opts, .. } = &script.stmts[0].kind else {
                    panic!()
                };
                assert_eq!(opts.count, count, "{words}");
                assert!(opts.noids);
                assert_eq!(opts.geom, GeomMode::Center);
                assert_eq!(opts.order, Order::Quadtile);
            }
        }
    }

    #[test]
    fn expression_height_is_limited() {
        let chain = |op: &str, n: usize| format!("make x v=1{};out;", format!("{op}1").repeat(n));
        for op in ["+", "-", "*", "/", "||", "&&", "==", "<", "?1:"] {
            assert!(parse(&chain(op, 1000)).is_ok(), "{op}");
            let e = parse(&chain(op, 1024)).unwrap_err().to_string();
            assert!(
                e.contains("Expressions are limited to 1024 nested operators"),
                "{op}: {e}"
            );
            assert!(parse(&chain(op, 300_000)).is_err(), "{op}");
        }
        // a chain inside calls and parentheses counts with them
        let inner = format!("1{}", "+1".repeat(1000));
        assert!(parse(&format!("make x v=number(({inner}));out;")).is_ok());
        assert!(parse(&format!("make x v=number(abs(suffix(number(abs(suffix(number(abs(suffix(number(abs(suffix(number(abs(suffix(number(abs(suffix(number(abs(suffix(number(abs(suffix({inner})))))))))))))))))))))))));out;")).is_err());
        assert!(parse(&format!("node(1)(if:{inner});out;")).is_ok());
        assert!(parse(&format!("node(1)(if:{inner}+1{});out;", "+1".repeat(30))).is_err());
        // arguments side by side do not add up
        let args = vec![inner.as_str(); 40].join(",1),pt(");
        assert!(parse(&format!("make x ::geom=lstr(pt({args},1));out;")).is_ok());
        assert!(parse(&format!("make x v={};out;", "-".repeat(200) + "1")).is_ok());
    }

    #[test]
    fn setting_errors_follow_syntax_checks() {
        for (q, expected) in [
            ("[bogus:x y];", "']' expected"),
            ("[bogus:x];", "Unknown attribute"),
            ("[maxsize:1 bad];", "element-limit"),
            ("[timeout:1 bad];", "timeout"),
            ("[bbox:91,0,1];", "four comma-separated"),
            ("[diff:x y];", "',' or ']' expected"),
        ] {
            let error = parse(q).unwrap_err().to_string();
            assert!(error.contains(expected), "{q}: {error}");
        }
    }

    #[test]
    fn statement_prefixes_and_line_numbers() {
        let s = parse(".a->.b;\n.b out\nids;").unwrap();
        assert!(matches!(&s.stmts[0].kind, StmtKind::Item { set } if set == "a"));
        assert_eq!(s.stmts[0].into, "b");
        assert!(matches!(&s.stmts[1].kind, StmtKind::Out { input, .. } if input == "b"));
        assert_eq!(s.stmts[1].line, 3);

        for (q, error) in [
            (
                ".a foreach{}",
                "line 1: parse error: ';' expected - 'foreach' found.",
            ),
            (
                "._ make x;",
                "line 1: static error: Unknown attribute \"from\" in element \"make\".",
            ),
            (
                "timeline(bad,0)\nout;",
                "line 2: parse error: ';' expected - 'out' found.",
            ),
        ] {
            assert_eq!(parse(q).unwrap_err().to_string(), error, "{q}");
        }
    }

    #[test]
    fn parses_basic_query() {
        let s =
            parse("[out:json][timeout:25];node[amenity=cafe](50.6,7.0,50.8,7.3)->.a;.a out body;")
                .unwrap();
        assert_eq!(s.settings.out, OutFormat::Json);
        assert_eq!(s.settings.timeout, 25);
        assert_eq!(s.stmts.len(), 2);
        match &s.stmts[0].kind {
            StmtKind::Query { types, filters } => {
                assert!(types.node);
                assert_eq!(
                    filters[0],
                    Filter::Eq("amenity".into(), vec!["cafe".into()])
                );
                assert!(matches!(filters[1], Filter::BBox(_)));
            }
            _ => panic!(),
        }
        assert_eq!(s.stmts[0].into, "a");
    }

    fn filter_of(q: &str) -> Filter {
        let s = parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        match &s.stmts[0].kind {
            StmtKind::Query { filters, .. } => filters[0].clone(),
            _ => panic!("{q}"),
        }
    }

    #[test]
    fn recurse_arguments() {
        for (arg, want) in [
            ("", (1, 0)),
            (":2", (2, 2)),
            (":2-4", (2, 4)),
            (":2-", (2, u32::MAX)),
        ] {
            let f = filter_of(&format!("node(way_cnt.a{arg});out;"));
            assert_eq!(
                f,
                Filter::Recurse {
                    kind: RecurseFilter::WayCnt,
                    input: "a".into(),
                    count: Some(want),
                    role: None,
                    positions: None,
                }
            );
        }
        assert_eq!(
            filter_of("node(w:1,-1);out;"),
            Filter::Recurse {
                kind: RecurseFilter::W,
                input: "_".into(),
                count: None,
                role: None,
                positions: Some(vec![1, -1]),
            }
        );
        assert_eq!(
            filter_of("way(r.a:outer,inner);out;"),
            Filter::Recurse {
                kind: RecurseFilter::R,
                input: "a".into(),
                count: None,
                role: Some("outer".into()),
                positions: None,
            }
        );
        assert_eq!(
            filter_of("node(<.a);out;"),
            Filter::RecurseOp(RecurseOp::Up)
        );
    }

    #[test]
    fn paren_filter_errors_keep_their_lines() {
        for (q, want) in [
            ("node();", "line 0: parse error: Unknown query clause"),
            (
                "way(\nw\n);",
                "line 3: parse error: A recursion of type 'w' produces nodes.",
            ),
            (
                "way\n(bn:\nx);",
                "line 2: static error: Invalid pos 'x' in positions list.",
            ),
            (
                "node\n(way_link:\n3-2);",
                "line 2: static error: upper must be an integer greater or equal lower",
            ),
            (
                "node(1,2\n);",
                "line 2: parse error: bbox requires four arguments",
            ),
            (
                "node(around:-1,2);",
                "line 1: parse error: around requires an odd number of arguments",
            ),
        ] {
            assert_eq!(parse(q).unwrap_err().to_string(), want, "{q}");
        }
    }

    #[test]
    fn value_lists() {
        let eq = |vs: &[&str]| Filter::Eq("k".into(), vs.iter().map(|v| v.to_string()).collect());
        for (f, want) in [
            ("[k=b|a|c]", eq(&["a", "b", "c"])),
            ("[ k = b | a ]", eq(&["a", "b"])),
            ("[k=a|b|a]", eq(&["a", "b"])),
            (
                "[k=\"a b\"|c|'d|e'|1.5|-2|-.5]",
                eq(&["-.5", "-2", "1.5", "a b", "c", "d|e"]),
            ),
            ("[k=\"a|b\"]", eq(&["a|b"])),
            ("[k=\"\"|a]", eq(&["", "a"])),
            ("[k=\"\"]", eq(&[""])),
            ("[k=\"\"|'']", eq(&[""])),
            ("[k ! = a|b]", eq(&["a", "b"])),
        ] {
            assert_eq!(filter_of(&format!("node{f};out;")), want, "{f}");
        }
        assert_eq!(
            filter_of("node[k!=b|a|b];out;"),
            Filter::Ne("k".into(), vec!["a".into(), "b".into()])
        );
        assert_eq!(
            filter_of("node[k!=\"\"];out;"),
            Filter::Ne("k".into(), vec!["".into()])
        );
        for (f, e) in [
            ("[k=]", "Value expected - ']' found."),
            ("[k!=]", "Value expected - ']' found."),
            ("[k=a|]", "Value expected - ']' found."),
            ("[k=|a]", "Value expected - '|' found."),
            ("[k=a| |b]", "Value expected - '|' found."),
            ("[k=a||b]", "']' expected - '||' found."),
            ("[k=a|b,i]", "']' expected - ',' found."),
            ("[k=a|b c]", "']' expected - 'c' found."),
            ("[k=a-b]", "']' expected - '-' found."),
            ("[k=a|b", "']' expected - ';' found."),
            (
                "[k|j=a]",
                "'!', '~', '=', '!=', or ']'  expected - '|' found.",
            ),
            ("[k~a|b]", "']' expected - '|' found."),
            ("[!k|j]", "']' expected - '|' found."),
            (
                "[\"\"=a|b]",
                "For the attribute \"k\" of the element \"has-kv\" the only allowed values are non-empty strings.",
            ),
        ] {
            let got = parse(&format!("node{f};out;")).unwrap_err().to_string();
            assert!(got.ends_with(e), "{f}: {got}");
        }
        let xml =
            parse("<query type=\"node\"><has-kv k=\"k\" v=\"a|b\"/></query><print/>").unwrap();
        assert!(
            matches!(&xml.stmts[0].kind, StmtKind::Query { filters, .. } if filters[0] == eq(&["a|b"]))
        );
        assert_eq!(
            filter_of("<query type=\"node\"><has-kv k=\"k\" v=\"\"/></query><print/>"),
            Filter::HasKey("k".into())
        );
    }

    #[test]
    fn tag_filter_error_order() {
        for (q, expected) in [
            (r#"node[""~"("];"#, "Invalid regular expression"),
            (r#"node[~""~"("];"#, "non-empty strings"),
            (r#"node[~"("!~"("];"#, "cannot be combined with negation"),
            (r#"node[""=];"#, "Value expected"),
        ] {
            let error = parse(q).unwrap_err().to_string();
            assert!(error.contains(expected), "{q}: {error}");
        }
    }

    #[test]
    fn no_key_matches() {
        for f in ["[!~\"^name\"]", "[ ! ~ '^name' ]"] {
            assert_eq!(
                filter_of(&format!("node{f};out;")),
                Filter::NotKeyRegex("^name".into()),
                "{f}"
            );
        }
        for (f, e) in [
            (
                "[!~\"\"]",
                "For the attribute \"k\" of the element \"has-kv\" the only allowed values are non-empty strings.",
            ),
            ("[!~\"(\"]", "Invalid regular expression: \"(\""),
            ("[!~\"^name\",i]", "']' expected - ',' found."),
            ("[!~\"^name\"~\"x\"]", "']' expected - '~' found."),
        ] {
            let got = parse(&format!("node{f};out;")).unwrap_err().to_string();
            assert!(got.ends_with(e), "{f}: {got}");
        }
    }

    #[test]
    fn errors_say_what_is_wrong() {
        for (q, want) in [
            ("", "encoding error: Your input is empty."),
            ("[out;json];out;", "':' expected - ';' found."),
            (
                "[foo:1];out;",
                "Unknown attribute \"foo\" in element \"osm-script\".",
            ),
            (
                "[bbox:1,2,3,4,5];out;",
                "A bounding box needs four comma-separated values.",
            ),
            (
                "[out:csv(::id \"x\")];out;",
                "')' expected - '\"x\"' found.",
            ),
            (
                "foreach node(1);out;",
                "'(' or '{' expected - 'node' found.",
            ),
            (
                "complete { node(1);",
                "'}' expected - 'end of input' found. Unexpected end of input.",
            ),
            (
                "(node(1);",
                "')' expected - 'end of input' found. Unexpected end of input.",
            ),
            (
                "timeline(node,1,0);out;",
                "For the attribute \"version\" of the element \"timeline\" the only allowed values are positive integers.",
            ),
            (
                "is_in(47,200);out;",
                "For the attribute \"lon\" of the element \"coord-query\" the only allowed values are floats between -180.0 and 180.0.",
            ),
            (
                "make;",
                "The attribute type must be set to a nonempty string.",
            ),
            (
                "convert x a;out;",
                "To set a property it must have a value to the right of the equal sign",
            ),
            (
                "compare(delta:);out;",
                "Evaluator expected, but empty token found.",
            ),
            (
                "compare(delta:1,2);out;",
                "\",\" cannot be used as binary operator",
            ),
            (
                "(node(1); - out;);out;",
                "Element \"print\" cannot be subelement of element \"difference\".",
            ),
            (
                "(node(1); - retro(\"2020-01-01T00:00:00Z\") { node(1); };);out;",
                "Element \"retro\" cannot be subelement of element \"difference\".",
            ),
            (
                "(node(1); - node(2); - node(3););out;",
                "difference always requires two operands",
            ),
            (
                "node(1);out quirks;",
                "For the attribute \"mode\" of the element \"print\" the only allowed values are \"ids_only\", \"skeleton\", \"body\", \"tags\",  \"count\", or \"meta\".",
            ),
            ("node(1);out {;", "Invalid parameter for print: \"{\""),
            (
                "node[~\"a\"=\"b\"];out;",
                "A regular expression for a key can only be combined with a regular expression as value criterion",
            ),
            (
                "node[!\"\"];out;",
                "For the attribute \"k\" of the element \"has-kv\" the only allowed values are non-empty strings.",
            ),
            (
                "node(id:-1);out;",
                "For the attribute \"ref\" of the element \"id-query\" the only allowed values are positive integers.",
            ),
            ("node(foo:1);out;", "Unknown query clause"),
            ("node(user:);out;", "Value expected - ')' found."),
            (
                "node(user_touched);out;",
                "Exactly one of the two attributes \"name\" and \"uid\" must be set.",
            ),
            (
                "node(uid_touched:0);out;",
                "Exactly one of the two attributes \"name\" and \"uid\" must be set.",
            ),
            (
                "node(uid_touched:1,);out;",
                "Exactly one of the two attributes \"name\" and \"uid\" must be set.",
            ),
            ("node(user_touched:a,[);out;", "Value expected - '[' found."),
            (
                "node(changed:);out;",
                "Date required after \"changed\" with colon",
            ),
            (
                "node(changed,\"2020-01-01T00:00:00Z\");out;",
                "Unexpected token \",\" after \"changed\"",
            ),
            (
                "node(changed:\"2020-01-01T00:00:00Z\",);out;",
                "Unexpected token \",\" after \"changed\"",
            ),
            (
                "node(changed:\"2020-01-01T00:00:00Z\",\"2020-01-02T00:00:00Z\",\"2020-01-03T00:00:00Z\");out;",
                "Unexpected token \",\" after \"changed\"",
            ),
            (
                "node(changed:\"2020-01-01T00:00:00Z\",\"2020\");out;",
                "The attribute \"until\" must contain a timestamp exactly in the form \"yyyy-mm-ddThh:mm:ssZ\".",
            ),
            (
                "node(way_cnt:0);out;",
                "lower must be an integer greater or equal 1",
            ),
            (
                "node(way_cnt:2-1);out;",
                "upper must be an integer greater or equal lower",
            ),
            (
                "wr(bn:\"a\");out;",
                "A recursion of type 'bn' cannot have restrictions.",
            ),
            (
                "make x a=::id;out;",
                "\"::\" cannot be used as unary operator; use id() instead of ::id",
            ),
            (
                "node(1);make x a=_.lat();out;",
                "lat(...) cannot have an input set",
            ),
            ("make x a=u();out;", "u(...) needs an argument"),
            ("make x a=number();out;", "number(...) needs an argument"),
            (
                "make x a=number(1,2);out;",
                "\",\" cannot be used as binary operator",
            ),
            (
                "node[a=\"\\u0001\"];out;",
                "Invalid UTF-8 character (value below 32) in escape sequence.",
            ),
        ] {
            let got = parse(q).map(|_| ()).expect_err(q).to_string();
            assert!(got.lines().next().unwrap().ends_with(want), "{q}: {got}");
        }
        assert!(
            parse("/* a\nb */ node(1;")
                .unwrap_err()
                .to_string()
                .starts_with("line 2: ")
        );
    }

    /// Type errors name the evaluator as Overpass API does (docs/spec/evaluators.md).
    #[test]
    fn type_errors_name_the_evaluator() {
        for (expr, name) in [
            ("1", "fixed"),
            ("t[\"k\"]", "value"),
            ("::", "generic"),
            ("_.val", "set-key"),
            ("is_tag(\"k\")", "is-tag"),
            ("count_tags()", "prop-count"),
            ("is_closed()", "is-closed"),
            ("area_size()", "area-size"),
            ("per_member(1)", "per-member"),
            ("per_vertex(1)", "per-vertex"),
            ("is_number(1)", "is-number"),
            ("is_date(1)", "is-date"),
            ("lrs_in(1,1)", "lrs-in"),
            ("u(1)", "union"),
            ("set(1)", "set"),
            ("min(1)", "min"),
            ("max(1)", "umax"),
            ("sum(1)", "sum"),
            ("count(nodes)", "set-count"),
            ("!1", "not"),
            ("-t[\"k\"]", "negate"),
            ("1||1", "or"),
            ("1&&1", "and"),
            ("1==1", "equal"),
            ("1!=1", "not-equal"),
            ("1<1", "less"),
            ("1<=1", "less-equal"),
            ("1>1", "greater"),
            ("1>=1", "greater-equal"),
            ("1+1", "plus"),
            ("1 - 1", "minus"),
            ("3-1", "minus"),
            ("1*1", "times"),
            ("1/1", "divided-by"),
            ("1?1:1", "ternary"),
        ] {
            let got = parse(&format!("node(1);convert x ::geom={expr};out;"))
                .unwrap_err()
                .to_string();
            assert!(got.contains(&format!("Evaluator for geometry expected, but function \"eval-{name}\" is an evaluator for string.")), "{expr}: {got}");
        }
        for (expr, name) in [
            ("geom()", "geometry"),
            ("pt(1,1)", "point"),
            ("lstr(geom())", "linestring"),
            ("poly(geom())", "polygon"),
            ("hull(geom())", "hull"),
            ("gcat(geom())", "geom-concat"),
        ] {
            let got = parse(&format!("node(1);convert x a={expr};out;"))
                .unwrap_err()
                .to_string();
            assert!(got.contains(&format!("Evaluator for string expected, but function \"eval-{name}\" is an evaluator for geometry.")), "{expr}: {got}");
        }
    }

    fn around_of(q: &str) -> (f64, Vec<(f64, f64)>) {
        match filter_of(q) {
            Filter::Around { radius, points, .. } => (radius, points),
            f => panic!("{q}: {f:?}"),
        }
    }

    #[test]
    fn only_numbers_are_coordinates() {
        assert_eq!(
            around_of("node(around:\"100\",47.37,\" 8.54\");out;"),
            (100.0, vec![(47.37, 8.54)])
        );
        assert_eq!(
            filter_of("node(47.3,\"8.5\",'47.31',8.51);out;"),
            Filter::BBox(BBox {
                south: 47.3,
                west: 8.5,
                north: 47.31,
                east: 8.51
            })
        );
        assert_eq!(
            parse("[bbox:\"47.3\",-8.5,47.31,8.51];node;out;")
                .unwrap()
                .settings
                .bbox,
            Some(BBox {
                south: 47.3,
                west: -8.5,
                north: 47.31,
                east: 8.51
            })
        );
        for (q, found) in [
            ("node(around:50,\nLAT,LON);out;", "LAT"),
            ("node(around:50,\n47.37,-LON);out;", "LON"),
            ("node(around:\nRADIUS,47.37,8.54);out;", "RADIUS"),
            ("node(around:\nnull);out;", "null"),
            ("node(around:\ninf,47.37,8.54);out;", "inf"),
            ("node(around:\n1e400,47.37,8.54);out;", "1e400"),
            ("node(around:\n\"50m\",47.37,8.54);out;", "50m"),
            ("node(around:\n\"\",47.37,8.54);out;", ""),
            ("node(around:50,47.37,\n\"8.54abc\");out;", "8.54abc"),
            ("node(47.3,\nNaN,47.31,8.51);out;", "NaN"),
            ("node(47.3,8.5,47.31,\n\"undefined\");out;", "undefined"),
            ("is_in(\nNone,8.54);out;", "None"),
            ("is_in(47.37,\n\"nan\");out;", "nan"),
            ("node(1);out geom(47.3,8.5,\nN,8.51);", "N"),
            ("[bbox:47.3,\nW,47.31,8.51];node;out;", "W"),
        ] {
            assert_eq!(
                parse(q).unwrap_err().to_string(),
                format!("line 2: parse error: Number expected - '{found}' found."),
                "{q}"
            );
        }
        for q in [
            "node(around:50m,47.37,8.54);out;",
            "node(LAT,LON,47.31,8.51);out;",
            "node(poly:\"47 8 47 LON 48 9\");out;",
            "node(id:abc);out;",
            "node(uid:abc);out;",
        ] {
            assert!(parse(q).is_err(), "{q}");
        }
    }

    #[test]
    fn nan_and_inf_words_are_numbers_in_evaluators() {
        for q in [
            "node(1)(if:NaN==1);out;",
            "make x a=inf+1,b=Infinity,c=-nan;out;",
        ] {
            assert!(parse(q).is_ok(), "{q}");
        }
        for q in [
            "node(1)(if:infx>1);out;",
            "node(1)(if:nanny);out;",
            "node(1)(if:abc==1);out;",
        ] {
            assert!(
                parse(q)
                    .unwrap_err()
                    .to_string()
                    .contains("Put quotation marks"),
                "{q}"
            );
        }
    }

    #[test]
    fn make_and_convert_keys() {
        for q in ["make x a=1,!a;", "node(1); convert x !a,a=2;"] {
            assert!(
                parse(q)
                    .unwrap_err()
                    .to_string()
                    .contains("A key cannot be added twice"),
                "{q}"
            );
        }
        let msg = "line 1: static error: For the statement \"set-prop\" in mode \"keytype\"=\"tag\", the attribute \"k\" must be nonempty.";
        for q in [
            "make x \"\"=1;out;",
            "make x a=1,\"\"=2;out;",
            "node(1);convert x \"\"=t[\"a\"];out;",
            "node(1);convert x ::=::,!\"\";out;",
        ] {
            assert_eq!(parse(q).unwrap_err().to_string(), msg, "{q}");
        }
        assert!(parse("make x \" \"=1;out;").is_ok());
    }

    /// Inputs that overflowed the stack of the query thread (the process
    /// aborts) are parse errors, on a thread with a stack of 2 MB; the
    /// tallest and longest inputs that pass parse there too.
    #[test]
    fn deep_inputs_are_rejected_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(|| {
                let n = 300_000;
                for q in [
                    format!("make x a=1{};out;", "+1".repeat(n)),
                    format!("make x a=1{};out;", "?1:1".repeat(n)),
                    format!("node(1)(if:1{});out;", "&&1".repeat(n)),
                    format!("node(1)(if:1{});out;", "||1==1".repeat(n)),
                    format!("make x a={}1;out;", "!".repeat(n)),
                    format!("make x a={}1;out;", "-".repeat(n)),
                    format!("make x a={}1;out;", "!-".repeat(n)),
                    format!("make x a={}1{};out;", "(".repeat(n), ")".repeat(n)),
                    format!("make x a={}1{};out;", "number(".repeat(n), ")".repeat(n)),
                    format!("make x a={}1{};out;", "u(".repeat(n), ")".repeat(n)),
                    format!("make x a={}\"k\"{};out;", "t[".repeat(n), "]".repeat(n)),
                    format!("if({}1{}){{out;}}", "(".repeat(n), ")".repeat(n)),
                    format!("for(1{}){{out;}}", "+1".repeat(n)),
                    format!("{}node(1);{}out;", "(".repeat(n), ");".repeat(n)),
                    format!("{}out;{}", "foreach{".repeat(n), "}".repeat(n)),
                    format!("{}out;{}", "if(1){".repeat(n), "}".repeat(n)),
                    format!("{}out;{}", "complete{".repeat(n), "}".repeat(n)),
                    "<union>".repeat(n),
                    format!("{}{}", "<union>".repeat(n), "</union>".repeat(n)),
                    "<a>".repeat(2 * n),
                    format!("<osm-script>{}</osm-script>", "<foreach>".repeat(n)),
                    format!("<query type=\"node\">{}", "<query type=\"node\">".repeat(n)),
                ] {
                    assert!(parse(&q).is_err(), "{}", &q[..40]);
                }
                // the tallest that pass
                for q in [
                    format!("make x a=1{};out;", "+1".repeat(1000)),
                    format!("node(1)(if:1{});out;", "?1:1".repeat(1000)),
                    format!("make x a={}1{};out;", "(".repeat(250), ")".repeat(250)),
                    format!("make x a={}1{};out;", "-(".repeat(120), ")".repeat(120)),
                    format!("{}node(1);{}out;", "(".repeat(500), ");".repeat(500)),
                    format!(
                        "{}<id-query type=\"node\" ref=\"1\"/>{}",
                        "<union>".repeat(500),
                        "</union>".repeat(500)
                    ),
                ] {
                    assert!(parse(&q).is_ok(), "{}", &q[..40]);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Long queries of the ordinary kind parse as before.
    #[test]
    fn long_queries_still_parse() {
        let poly: String = (0..20_000)
            .map(|i| {
                format!(
                    "{:.5} {:.5} ",
                    46.0 + (i % 100) as f64 * 0.001,
                    7.0 + (i / 100) as f64 * 0.001
                )
            })
            .collect();
        let ids: String = (1..=9000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let words: String = (0..2000)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join("|");
        for q in [
            format!("[out:json];way(poly:\"{}\");out geom;", poly.trim_end()),
            format!("({});out;", (0..5000).map(|i| format!("node[amenity=cafe]({},7,{},8);", 46 + i % 2, 47 + i % 2)).collect::<String>()),
            format!("node(id:{ids});out;"),
            format!("node[name~\"^({words})$\",i](46,7,47,8);out;"),
            format!("node(46,7,47,8)(if:{});out;", (0..500).map(|i| format!("t[\"k{i}\"]==\"{i}\"")).collect::<Vec<_>>().join("||")),
            format!("node(46,7,47,8)(if:{});out;", (0..300).map(|i| format!("(t[\"k{i}\"]==\"{i}\"&&is_tag(\"x\"))")).collect::<Vec<_>>().join("||")),
            format!("make x {};out;", (0..2000).map(|i| format!("k{i}=count(nodes)+{i}")).collect::<Vec<_>>().join(",")),
            format!("node(around:100,{});out;", (0..3000).map(|i| format!("46.{:04},7.{:04}", i, i)).collect::<Vec<_>>().join(",")),
            format!("<osm-script><union>{}</union><print/></osm-script>", "<query type=\"node\"><has-kv k=\"amenity\" v=\"cafe\"/><bbox-query s=\"46\" w=\"7\" n=\"47\" e=\"8\"/></query>\n".repeat(2000)),
            format!("{}out;", "node(1)->.a;foreach.a{out;}if(count(nodes)>0){out;}".repeat(800)),
        ] {
            if let Err(e) = parse(&q) {
                panic!("{}: {e}", &q[..60]);
            }
        }
    }

    #[test]
    fn csv_fields_are_limited() {
        let q = |n: usize| format!("[out:csv({}::id)];node(1);out;", "a,".repeat(n - 1));
        assert!(parse(&q(10_000)).is_ok());
        assert_eq!(
            parse(&q(10_001)).unwrap_err().to_string(),
            "line 1: static error: The CSV format takes at most 10000 fields."
        );
        assert!(parse(&q(400_000)).is_err());
    }

    #[test]
    fn parses_union_difference_recurse() {
        let s = parse("(way(1); - node(2););(node(1);way(2););>;._;<<->.x;").unwrap();
        assert!(matches!(s.stmts[0].kind, StmtKind::Difference(..)));
        assert!(matches!(s.stmts[1].kind, StmtKind::Union(_)));
        assert!(matches!(
            s.stmts[2].kind,
            StmtKind::Recurse {
                op: RecurseOp::Down,
                ..
            }
        ));
        assert_eq!(s.stmts[4].into, "x");
    }

    #[test]
    fn parses_expressions() {
        let s = parse("node(1)(if: t[\"a\"] == \"b\" && number(t[\"c\"]) > 3);make x n=count(nodes), v=u(t[\"k\"]), w=a.u(id());").unwrap();
        assert_eq!(s.stmts.len(), 2);
        let s = parse("make x v=1?2:3?4:5;").unwrap();
        match &s.stmts[0].kind {
            StmtKind::Make { entries, .. } => assert!(
                matches!(entries[0].value, Some(Expr::Ternary(ref c, _, _)) if matches!(**c, Expr::Ternary(..)))
            ),
            _ => panic!(),
        }
    }

    #[test]
    fn set_name_with_a_dot_in_an_expression() {
        for (q, want) in [
            (
                "make x n=.a.count(nodes);",
                "line 1: parse error: Write a.count(...) instead of .a.count(...);",
            ),
            (
                "node(1)->.c;\nif (.c.count(deriveds) == 0) { make x n=1; }",
                "line 2: parse error: Write c.count(...) instead of .c.count(...);",
            ),
            (
                "make x n=.a.val;",
                "line 1: parse error: Write a.val instead of .a.val;",
            ),
        ] {
            let e = parse(q).unwrap_err().to_string();
            assert!(e.starts_with(want), "{q}: {e}");
        }
        // without the second dot the old message stands
        assert!(
            parse("make x n=.a;")
                .unwrap_err()
                .to_string()
                .contains("Operator expected, but \".\"found.")
        );
        assert!(parse("make x n=a.count(nodes);").is_ok());
    }

    #[test]
    fn regex_escapes_decode_like_cpp() {
        let s = parse(r#"node["name"~"^\\d+$",i];"#).unwrap();
        match &s.stmts[0].kind {
            StmtKind::Query { filters, .. } => assert_eq!(
                filters[0],
                Filter::Regex {
                    key: "name".into(),
                    re: r"^\d+$".into(),
                    flags: Flags {
                        ci: true,
                        accents: false
                    },
                    neg: false
                }
            ),
            _ => panic!(),
        }
    }

    #[test]
    fn quirks() {
        assert!(parse("node;").is_err());
        assert!(parse("[bbox:1,2,3,4];node;").is_ok());
        for (v, seconds) in [("010", 10), ("08", 8), (r#""0x10""#, 16), ("01k", 1000)] {
            assert_eq!(
                parse(&format!("[timeout:{v}];node(1);"))
                    .unwrap()
                    .settings
                    .timeout,
                seconds,
                "{v}"
            );
        }
        assert!(parse("[timeout:00];node(1);").is_err());
        assert_eq!(
            parse("[maxsize:010Mi];node(1);").unwrap().settings.maxsize,
            Some(10 << 20)
        );
        assert_eq!(
            parse(r#"<osm-script timeout="010"/>"#)
                .unwrap()
                .settings
                .timeout,
            10
        );
        assert_eq!(
            parse("[maxsize:2Mi];node(1);").unwrap().settings.maxsize,
            Some(2 << 20)
        );
        // An empty XML script is valid, as in C++ (an empty result).
        assert!(parse("<osm-script/>").unwrap().stmts.is_empty());
        let s = parse("node[a!~b];").unwrap();
        match &s.stmts[0].kind {
            StmtKind::Query { filters, .. } => {
                assert!(matches!(filters[0], Filter::Regex { neg: true, .. }))
            }
            _ => panic!(),
        }
    }

    thread_local! {
        /// The time regular expressions may take to compile, in place of `REGEX_BUDGET`.
        pub(super) static REGEX_BUDGET_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    }

    /// A query can hold tens of thousands of regular expressions that take
    /// 0.04 s each to compile; the parser stops when they took 5 s.
    #[test]
    fn regex_compile_time_is_limited() {
        let q = |n: usize| {
            format!(
                "node(1){};out;",
                (0..n)
                    .map(|i| format!("[k{i}~\"\\\\w{{250}}\"]"))
                    .collect::<String>()
            )
        };
        assert!(parse(&q(3)).is_ok());
        REGEX_BUDGET_MS.set(Some(20));
        let e = parse(&q(200)).unwrap_err().to_string();
        REGEX_BUDGET_MS.set(None);
        assert_eq!(
            e,
            "line 1: static error: The regular expressions of this query take too long to compile."
        );
    }

    /// With `,i` a letter becomes a class: this one fits the size limit of a
    /// regular expression without the flag only.
    #[test]
    fn regexes_are_checked_with_their_flags() {
        assert!(parse("node[name~\"k{300000}\"];out;").is_ok());
        let e = parse("node[name~\"k{300000}\",i];out;")
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "line 1: static error: Invalid regular expression: \"k{300000}\""
        );
    }
}

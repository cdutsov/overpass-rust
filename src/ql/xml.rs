//! The Overpass XML query language, translated to Overpass QL.
//!
//! Both languages build the same statements in C++, so an `<osm-script>` is
//! rewritten element by element into QL text and parsed by the QL parser.
//! Each statement is placed on the line C++ reports for it, so runtime and
//! static errors name the same line. Covered: `query` with `has-kv`,
//! `bbox-query`, `around`, `polygon-query`, `item`, `recurse`, `id-query`,
//! `area-query`, `newer`, `user`, `pivot`; the standalone forms of those;
//! `union`, `difference`, `print`, `foreach`, `coord-query`,
//! `map-to-area`, and the `osm-script` settings. Evaluators (`make`,
//! `convert`, `eval-*`, `if`, `for`, `complete`) are rejected.

use anyhow::{Result, bail};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

struct El {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<El>,
    /// Line as C++ counts it (see `line_offset`).
    line: usize,
}

impl El {
    fn attr(&self, k: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
    }
    /// A set attribute, `_` when empty or absent.
    fn set(&self, k: &str) -> &str {
        self.attr(k).filter(|s| !s.is_empty()).unwrap_or("_")
    }
    fn into(&self) -> String {
        match self.set("into") {
            "_" => String::new(),
            s => format!("->.{s}"),
        }
    }
    fn err<T>(&self, msg: impl std::fmt::Display) -> Result<T> {
        bail!("line {}: static error: {msg}", self.line)
    }
    fn allowed<T>(&self, attr: &str, values: &str) -> Result<T> {
        self.err(format!("For the attribute \"{attr}\" of the element \"{}\" the only allowed values are {values}.", self.name))
    }
}

/// A QL string literal.
fn lit(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The number C's `strtod` reads at the start of `v` (0 if none), as QL text.
fn fnum(v: &str) -> String {
    let t = v.trim_start();
    let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
    let Some((_, len)) = crate::exec::eval::num::decimal_prefix(unsigned) else {
        return "0".into();
    };
    let sign_len = t.len() - unsigned.len();
    t[..sign_len + len].trim_start_matches('+').to_owned()
}

/// The integer C's `atoll` reads at the start of `v` (0 if none).
fn inum(v: &str) -> String {
    let t = v.trim_start();
    let neg = t.starts_with('-');
    let digits: String = t
        .trim_start_matches(['+', '-'])
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    match (digits.is_empty(), neg) {
        (true, _) => "0".into(),
        (false, true) => format!("-{digits}"),
        (false, false) => digits,
    }
}

/// Lines C++ adds before the query: an XML declaration unless the query has
/// one, and an `<osm-script>` start tag unless the query has that root.
fn line_offset(src: &str) -> usize {
    let t = src.trim_start();
    let decl = t.starts_with("<?xml");
    let body = if decl {
        t.find("?>").map(|i| t[i + 2..].trim_start()).unwrap_or("")
    } else {
        t
    };
    usize::from(!decl) + usize::from(!body.starts_with("<osm-script"))
}

/// Deepest nesting of elements: more than the QL parser takes as nested
/// statements (1023; a `union` counts two levels there).
const MAX_DEPTH: usize = 1024;

/// Parse into elements, with expat's messages for the common errors. An
/// unfinished document is closed at its end, as C++ runs what it read.
fn parse_tree(src: &str) -> Result<Vec<El>> {
    let src = src.trim_start();
    let offset = line_offset(src);
    let decl = src.starts_with("<?xml");
    let has_root = usize::from(!decl) == offset;
    let mut line_at = xml_lines(src, offset);
    let mut reader = Reader::from_str(src);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<El> = vec![El {
        name: String::new(),
        attrs: vec![],
        children: vec![],
        line: 1,
    }];

    loop {
        let line = line_at(reader.buffer_position() as usize);
        let event = reader.read_event().map_err(|e| xml_error(e, line))?;
        if matches!(event, Event::Eof) {
            break;
        }
        if matches!(event, Event::Start(_) | Event::Empty(_)) {
            check_root(&stack, has_root, line)?;
        }
        read_element(&mut stack, event, line)?;
    }
    while stack.len() > 1 {
        let el = stack.pop().unwrap();
        stack.last_mut().unwrap().children.push(el);
    }
    Ok(stack.pop().unwrap().children)
}

fn read_element(stack: &mut Vec<El>, event: Event, line: usize) -> Result<()> {
    match event {
        Event::Start(b) => {
            // Both stmt and check_sets recurse over the elements.
            if stack.len() > MAX_DEPTH {
                bail!("line {line}: parse error: Nesting of statements is limited to 1023 levels")
            }
            stack.push(xml_element(&b, line)?);
        }
        Event::Empty(b) => {
            stack
                .last_mut()
                .unwrap()
                .children
                .push(xml_element(&b, line)?);
        }
        Event::End(_) => {
            let el = stack.pop().unwrap();
            stack.last_mut().unwrap().children.push(el);
        }
        Event::Text(t) => check_text(&t, line)?,
        _ => {}
    }
    Ok(())
}

fn check_root(stack: &[El], has_root: bool, line: usize) -> Result<()> {
    if has_root && stack.len() == 1 && !stack[0].children.is_empty() {
        bail!("line {line}: parse error: junk after document element");
    }
    Ok(())
}

fn xml_error(e: quick_xml::Error, line: usize) -> anyhow::Error {
    let msg = match e {
        quick_xml::Error::IllFormed(_) => "mismatched tag",
        quick_xml::Error::Escape(_) => "undefined entity",
        _ => "not well-formed (invalid token)",
    };
    anyhow::anyhow!("line {line}: parse error: {msg}")
}

fn check_text(t: &quick_xml::events::BytesText, line: usize) -> Result<()> {
    if t.unescape().is_err() {
        bail!("line {line}: parse error: undefined entity");
    }
    if !t.iter().all(|b| b.is_ascii_whitespace()) {
        bail!("line {line}: parse error: not well-formed (invalid token)");
    }
    Ok(())
}

fn xml_element(b: &BytesStart, line: usize) -> Result<El> {
    let mut attrs = Vec::new();
    for a in b.attributes() {
        let a = a.map_err(|_| {
            anyhow::anyhow!("line {line}: parse error: not well-formed (invalid token)")
        })?;
        let v = a
            .unescape_value()
            .map_err(|_| anyhow::anyhow!("line {line}: parse error: undefined entity"))?;
        attrs.push((
            String::from_utf8_lossy(a.key.as_ref()).into_owned(),
            v.into_owned(),
        ));
    }
    Ok(El {
        name: String::from_utf8_lossy(b.name().as_ref()).into_owned(),
        attrs,
        children: vec![],
        line,
    })
}

fn xml_lines(src: &str, offset: usize) -> impl FnMut(usize) -> usize + '_ {
    // The reader stands before the whitespace that precedes an element.
    // Positions only grow: the line breaks are counted once.
    let (mut counted, mut breaks) = (0usize, 0usize);
    move |pos: usize| {
        let b = src.as_bytes();
        let mut p = pos.min(b.len());
        while p < b.len() && b[p].is_ascii_whitespace() {
            p += 1;
        }
        if p > counted {
            breaks += b[counted..p].iter().filter(|c| **c == b'\n').count();
            counted = p;
        }
        breaks + 1 + offset
    }
}

/// Set names are copied into the QL text: only QL identifiers pass.
fn check_sets(e: &El) -> Result<()> {
    if e.name != "osm-script" {
        for (k, v) in &e.attrs {
            let is_set = matches!(k.as_str(), "into" | "set" | "from");
            let ok = v.is_empty()
                || (v
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
            if is_set && !ok {
                return e.err(format!("For the attribute \"{k}\" of the element \"{}\" the only allowed values are set names.", e.name));
            }
        }
    }
    e.children.iter().try_for_each(check_sets)
}

/// Translate an XML query into Overpass QL.
pub fn to_ql(src: &str) -> Result<String> {
    let top = parse_tree(src)?;
    top.iter().try_for_each(check_sets)?;
    let wrapped;
    let script = match top.as_slice() {
        [e] if e.name == "osm-script" => e,
        _ => {
            wrapped = El {
                name: "osm-script".into(),
                attrs: vec![],
                children: top,
                line: 1,
            };
            &wrapped
        }
    };
    let mut ql = Ql {
        text: settings(script)?,
        ..Default::default()
    };
    stmts(&script.children, &mut ql)?;
    Ok(ql.text)
}

fn settings(s: &El) -> Result<String> {
    let mut out = String::new();
    for (k, v) in &s.attrs {
        match k.as_str() {
            "output" => out.push_str(&output_setting(s, v)?),
            "output-config" | "name" => {}
            "augmented" => check_augmented(s, v)?,
            "timeout" => out.push_str(&format!("[timeout:{}]", inum(v))),
            "element-limit" => out.push_str(&format!("[maxsize:{}]", inum(v))),
            "bbox" => {
                let p: Vec<String> = v.split(',').map(fnum).collect();
                if p.len() == 4 {
                    out.push_str(&format!("[bbox:{}]", p.join(",")));
                }
            }
            "date" if s.attr("from").is_none() => out.push_str(&format!("[date:{}]", lit(v))),
            "date" => {}
            "from" => out.push_str(&diff_setting(s, v)),
            other => {
                return s.err(format!(
                    "Unknown attribute \"{other}\" in element \"osm-script\"."
                ));
            }
        }
    }
    if !out.is_empty() {
        out.push(';');
    }
    Ok(out)
}

fn output_setting(s: &El, v: &str) -> Result<String> {
    Ok(match v {
        "xml" | "json" | "pbf" => format!("[out:{v}]"),
        "csv" => format!("[out:csv({})]", s.attr("output-config").unwrap_or("::id")),
        other => return s.err(format!("Unknown output format: {other}")),
    })
}

fn check_augmented(s: &El, v: &str) -> Result<()> {
    if v != "deletions" && !v.is_empty() {
        return s
            .err("The only allowed values for \"augmented\" are an empty value or \"deletions\".");
    }
    if s.attr("from").is_none_or(str::is_empty) {
        return s
            .err("The attribute \"augmented\" can only be set if the attribute \"from\" is set.");
    }
    Ok(())
}

fn diff_setting(s: &El, v: &str) -> String {
    let kind = if s.attr("augmented").is_some() {
        "adiff"
    } else {
        "diff"
    };
    match s.attr("date") {
        Some(d) => format!("[{kind}:{},{}]", lit(v), lit(d)),
        None => format!("[{kind}:{}]", lit(v)),
    }
}

/// The QL text with its count of line breaks, kept while the text grows.
#[derive(Default)]
struct Ql {
    text: String,
    /// Bytes of `text` whose line breaks are in `breaks`.
    counted: usize,
    breaks: usize,
}

impl Ql {
    fn push(&mut self, c: char) {
        self.text.push(c);
    }
    fn push_str(&mut self, s: &str) {
        self.text.push_str(s);
    }
}

/// Pad with newlines so that the next statement starts on `line`.
fn to_line(ql: &mut Ql, line: usize) {
    ql.breaks += ql.text.as_bytes()[ql.counted..]
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    for _ in ql.breaks + 1..line {
        ql.text.push('\n');
        ql.breaks += 1;
    }
    ql.counted = ql.text.len();
}

const QUERY_TYPES: &str =
    "\"node\", \"way\", \"relation\", \"nwr\", \"nw\", \"wr\", \"nr\", or \"area\"";
const RECURSE_TYPES: &str = "\"relation-relation\", \"relation-backwards\",\"relation-way\", \"relation-node\", \"way-node\", \"way-relation\",\"node-relation\", \"node-way\", \"down\", \"down-rel\", \"up\", or \"up-rel\"";

/// One statement.
fn stmt(e: &El, ql: &mut Ql) -> Result<()> {
    to_line(ql, e.line);
    match e.name.as_str() {
        "union" => {
            ql.push('(');
            stmts(&e.children, ql)?;
            ql.push_str(&format!("){};", e.into()));
        }
        "difference" => {
            let [from, without] = e.children.as_slice() else {
                return e.err("A difference statement needs exactly two substatements.");
            };
            ql.push('(');
            stmt(from, ql)?;
            ql.push_str(" - ");
            stmt(without, ql)?;
            ql.push_str(&format!("){};", e.into()));
        }
        "foreach" => {
            let into = e
                .attr("into")
                .filter(|i| !i.is_empty())
                .map(|i| format!("->.{i}"))
                .unwrap_or_default();
            ql.push_str(&format!("foreach.{}{into}{{", e.set("from")));
            stmts(&e.children, ql)?;
            ql.push('}');
        }
        _ => ql.push_str(&single_stmt(e)?),
    }
    Ok(())
}

fn stmts(list: &[El], ql: &mut Ql) -> Result<()> {
    list.iter().try_for_each(|e| stmt(e, ql))
}

/// A statement without statements inside.
fn single_stmt(e: &El) -> Result<String> {
    match e.name.as_str() {
        "query" => query(e),
        "item" => item(e),
        "print" => print(e),
        "coord-query" => Ok(coord_query(e)),
        "map-to-area" => Ok(format!(".{} map_to_area{};", e.set("from"), e.into())),
        "recurse" => recurse(e),
        "id-query" => id_query(e),
        // Standalone criteria select nodes, as in C++.
        "bbox-query" | "around" | "polygon-query" | "area-query" | "newer" | "user" | "pivot" => {
            select(e, "node")
        }
        _ => unsupported(e),
    }
}

fn query(e: &El) -> Result<String> {
    let ty = match e.attr("type").unwrap_or("") {
        "node" => "node",
        "way" => "way",
        "relation" => "rel",
        t @ ("nwr" | "nw" | "wr" | "nr" | "area") => t,
        _ => return e.allowed("type", QUERY_TYPES),
    };
    let mut items = String::new();
    let mut filters = String::new();
    for c in &e.children {
        if c.name == "item" {
            items.push_str(&format!(".{}", c.set("set")));
        } else {
            filters.push_str(&criterion(c)?);
        }
    }
    Ok(format!("{ty}{items}{filters}{};", e.into()))
}

/// `set` is input and output at once; otherwise `from` and `into`.
fn item(e: &El) -> Result<String> {
    let given = |k: &str| e.attr(k).filter(|v| !v.is_empty());
    let (from, into) = match given("set") {
        Some(_) if given("from").or(given("into")).is_some() => {
            return e.err("The attribute \"set\" of the element \"item\" can only be set if the attributes \"from\" and \"into\" are both empty.");
        }
        Some(s) => (s, s),
        None => (e.set("from"), e.set("into")),
    };
    Ok(format!(".{from}->.{into};"))
}

fn print(e: &El) -> Result<String> {
    let mode = match e.attr("mode").unwrap_or("body") {
        "ids_only" => "ids",
        "skeleton" => "skel",
        m @ ("body" | "tags" | "meta" | "count") => m,
        _ => {
            return e.allowed(
                "mode",
                "\"ids_only\", \"skeleton\", \"body\", \"tags\",  \"count\", or \"meta\"",
            );
        }
    };
    let order = match e.attr("order").unwrap_or("id") {
        "id" => "",
        "quadtile" => " qt",
        _ => return e.allowed("order", "\"id\" or \"quadtile\""),
    };
    let limit = e
        .attr("limit")
        .filter(|l| !l.is_empty())
        .map(|l| format!(" {}", inum(l)))
        .unwrap_or_default();
    Ok(format!(
        ".{} out {mode}{}{order}{limit};",
        e.set("from"),
        print_geometry(e)?
    ))
}

fn print_geometry(e: &El) -> Result<String> {
    Ok(match e.attr("geometry").unwrap_or("skeleton") {
        "skeleton" => String::new(),
        "full" => match (e.attr("s"), e.attr("w"), e.attr("n"), e.attr("e")) {
            (Some(s), Some(w), Some(n), Some(x)) => {
                format!(" geom({},{},{},{})", fnum(s), fnum(w), fnum(n), fnum(x))
            }
            _ => " geom".into(),
        },
        "bounds" => " bb".into(),
        "center" => " center".into(),
        _ => {
            return e.allowed(
                "geometry",
                "\"skeleton\", \"full\", \"bounds\", or \"center\"",
            );
        }
    })
}

fn coord_query(e: &El) -> String {
    match (e.attr("lat"), e.attr("lon")) {
        (Some(lat), Some(lon)) => format!("is_in({},{}){};", fnum(lat), fnum(lon), e.into()),
        _ => format!(".{} is_in{};", e.set("from"), e.into()),
    }
}

fn recurse(e: &El) -> Result<String> {
    let op = match e.attr("type").unwrap_or("") {
        "down" => ">",
        "down-rel" => ">>",
        "up" => "<",
        "up-rel" => "<<",
        t => return select(e, recurse_kind(e, t)?.0),
    };
    Ok(format!(".{} {op}{};", e.set("from"), e.into()))
}

fn id_query(e: &El) -> Result<String> {
    let ty = match e.attr("type").unwrap_or("") {
        "node" => "node",
        "way" => "way",
        "relation" => "rel",
        "area" => "area",
        _ => return e.allowed("type", "\"node\", \"way\", \"relation\", or \"area\""),
    };
    select(e, ty)
}

/// Elements of a QL type that meet the criterion `e`.
fn select(e: &El, ty: &str) -> Result<String> {
    Ok(format!("{ty}{}{};", criterion(e)?, e.into()))
}

fn unsupported(e: &El) -> Result<String> {
    match e.name.as_str() {
        "make" | "convert" | "if" | "for" | "complete" | "localize" | "timeline" | "retro"
        | "compare" | "changed" => e.err(format!(
            "The XML element \"{}\" is not supported by this server; please use Overpass QL.",
            e.name
        )),
        other => e.err(format!("Unknown tag \"{other}\" in line {}.", e.line)),
    }
}

/// QL type and filter word of a `recurse` type between element kinds.
fn recurse_kind(e: &El, t: &str) -> Result<(&'static str, &'static str)> {
    Ok(match t {
        "way-node" => ("node", "w"),
        "relation-node" => ("node", "r"),
        "relation-way" => ("way", "r"),
        "relation-relation" => ("rel", "r"),
        "node-way" => ("way", "bn"),
        "node-relation" => ("rel", "bn"),
        "way-relation" => ("rel", "bw"),
        "relation-backwards" => ("rel", "br"),
        _ => return e.allowed("type", RECURSE_TYPES),
    })
}

/// A query clause.
fn criterion(c: &El) -> Result<String> {
    Ok(match c.name.as_str() {
        "has-kv" => return has_kv(c),
        "id-query" => {
            if c.attr("lower").is_some() || c.attr("upper").is_some() {
                return c.err("id-query with lower and upper is not supported by this server.");
            }
            format!("({})", inum(c.attr("ref").unwrap_or("")))
        }
        "newer" => format!("(newer:{})", lit(c.attr("than").unwrap_or(""))),
        "user" => return user_filter(c),
        "pivot" => format!("(pivot.{})", c.set("from")),
        "recurse" => return recurse_filter(c),
        "item" => format!(".{}", c.set("set")),
        _ => return spatial_filter(c),
    })
}

fn recurse_filter(c: &El) -> Result<String> {
    let (_, word) = recurse_kind(c, c.attr("type").unwrap_or(""))?;
    let role = match c.attr("role") {
        Some(r) => format!(":{}", lit(r)),
        None => String::new(),
    };
    Ok(format!("({word}.{}{role})", c.set("from")))
}

fn user_filter(c: &El) -> Result<String> {
    let touched = if c.attr("criterion") == Some("touched") {
        "_touched"
    } else {
        ""
    };
    Ok(match (c.attr("name"), c.attr("uid")) {
        (Some(n), _) => format!("(user{touched}:{})", lit(n)),
        (None, Some(u)) => format!("(uid{touched}:{})", inum(u)),
        _ => return c.err("Element \"user\" needs \"name\" or \"uid\"."),
    })
}

fn has_kv(c: &El) -> Result<String> {
    let not = c.attr("modv") == Some("not");
    let ci = if c.attr("case") == Some("ignore") {
        ",i"
    } else {
        ""
    };
    let regk = c.attr("regk").filter(|s| !s.is_empty());
    let regv = c.attr("regv").filter(|s| !s.is_empty());
    match (regk, regv) {
        (Some(rk), Some(rv)) => Ok(format!("[~{}~{}{ci}]", lit(rk), lit(rv))),
        (Some(_), None) => c.err(concat!(
            "In the element \"has-kv\" regular expressions on keys must be combined ",
            "with a regular expression on the value."
        )),
        (None, rv) => {
            let k = lit(c.attr("k").unwrap_or(""));
            let neg = if not { "!" } else { "" };
            if let Some(rv) = rv {
                return Ok(format!("[{k}{neg}~{}{ci}]", lit(rv)));
            }
            // Without a value modv does not apply.
            Ok(match c.attr("v").filter(|v| !v.is_empty()) {
                Some(v) => format!("[{k}{neg}={}]", lit(v)),
                None => format!("[{k}]"),
            })
        }
    }
}

fn spatial_filter(c: &El) -> Result<String> {
    Ok(match c.name.as_str() {
        "bbox-query" => format!(
            "({},{},{},{})",
            fnum(c.attr("s").unwrap_or("")),
            fnum(c.attr("w").unwrap_or("")),
            fnum(c.attr("n").unwrap_or("")),
            fnum(c.attr("e").unwrap_or(""))
        ),
        "around" => {
            let r = fnum(c.attr("radius").unwrap_or(""));
            match (c.attr("lat"), c.attr("lon")) {
                (Some(lat), Some(lon)) => format!("(around:{r},{},{})", fnum(lat), fnum(lon)),
                _ => format!("(around.{}:{r})", c.set("from")),
            }
        }
        "polygon-query" => {
            let pts: Vec<String> = c
                .attr("bounds")
                .unwrap_or("")
                .split_whitespace()
                .map(fnum)
                .collect();
            format!("(poly:{})", lit(&pts.join(" ")))
        }
        "area-query" => match c.attr("ref").filter(|r| !r.is_empty()) {
            Some(r) => format!("(area:{})", inum(r)),
            None => format!("(area.{})", c.set("from")),
        },
        "make" | "convert" | "eval" | "changed" => {
            return c.err(format!(
                "The XML element \"{}\" is not supported by this server; please use Overpass QL.",
                c.name
            ));
        }
        other => return c.err(format!("Unknown tag \"{other}\" in line {}.", c.line)),
    })
}

#[cfg(test)]
mod tests {
    use super::to_ql;

    /// Nesting 200,000 deep overflowed the stack (`stmt` recurses), and
    /// the line of every element was counted from the start of the text:
    /// 1 MB of `<print/>` took 45 s.
    #[test]
    fn deep_and_long_documents() {
        let e = crate::ql::parse(&"<union>".repeat(300_000))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("Nesting of statements is limited to 1023 levels"),
            "{e}"
        );
        let e = crate::ql::parse(&format!(
            "{}{}",
            "<union>".repeat(1000),
            "</union>".repeat(1000)
        ))
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("Nesting of statements is limited to 1023 levels"),
            "{e}"
        );
        assert!(
            crate::ql::parse(&format!(
                "{}<id-query type=\"node\" ref=\"1\"/>{}",
                "<union>".repeat(100),
                "</union>".repeat(100)
            ))
            .is_ok()
        );
        let start = std::time::Instant::now();
        let long = format!("<osm-script>{}</osm-script>", "<print/>\n".repeat(120_000));
        let script = crate::ql::parse(&long).unwrap();
        assert_eq!(script.stmts.len(), 120_000);
        assert_eq!(script.stmts[119_999].line, 120_001);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        // lines as before: one statement per line of the document
        assert_eq!(
            to_ql("<osm-script>\n<print/>\n\n<print/><print/>\n</osm-script>").unwrap(),
            "\n\n._ out body;\n\n._ out body;._ out body;"
        );
    }

    fn check(xml: &str, ql: &str) {
        assert_eq!(to_ql(xml).unwrap(), ql);
        crate::ql::parse(xml).unwrap();
    }

    #[test]
    fn number_prefix() {
        for (text, want) in [
            (" +.2E-3x", ".2E-3"),
            ("-1.e+2", "-1.e+2"),
            ("12e-λ", "12"),
            ("-.e1", "0"),
            ("++1", "0"),
        ] {
            assert_eq!(super::fnum(text), want);
        }
    }

    #[test]
    fn diff_settings_in_any_order() {
        for attrs in [
            r#"from="2020-01-01T00:00:00Z" date="2021-01-01T00:00:00Z" augmented="deletions""#,
            r#"augmented="deletions" date="2021-01-01T00:00:00Z" from="2020-01-01T00:00:00Z""#,
        ] {
            check(
                &format!("<osm-script {attrs}><print/></osm-script>"),
                r#"[adiff:"2020-01-01T00:00:00Z","2021-01-01T00:00:00Z"];
._ out body;"#,
            );
        }
        assert!(to_ql(r#"<osm-script augmented="deletions"/>"#).is_err());
    }

    #[test]
    fn translates_common_queries() {
        // C++ counts a declaration line and an <osm-script> line before a
        // one-line query: its statements are on line 2 (3 without root).
        check(
            r#"<osm-script output="json" timeout="25"><query type="node"><has-kv k="amenity" v="cafe"/><bbox-query s="1" w="2" n="3" e="4"/></query><print/></osm-script>"#,
            "[out:json][timeout:25];\nnode[\"amenity\"=\"cafe\"](1,2,3,4);._ out body;",
        );
        check(
            r#"<union><query type="way"><has-kv k="highway" regv="^(primary|secondary)$" case="ignore"/><bbox-query s="1" w="2" n="3x" e="4"/></query><recurse type="way-node"/></union><print mode="meta" geometry="center" order="quadtile" limit="5"/>"#,
            "\n\n(way[\"highway\"~\"^(primary|secondary)$\",i](1,2,3,4);node(w._););._ out meta center qt 5;",
        );
        check(
            "<?xml version=\"1.0\"?>\n<osm-script>\n<query type=\"relation\" into=\"r\"><has-kv k=\"route\" v=\"bus\"/><around radius=\"100\" lat=\"1.5\" lon=\"2.5\"/></query>\n<difference into=\"d\"><recurse type=\"relation-way\" from=\"r\"/><query type=\"way\"><item set=\"r\"/><has-kv k=\"name\" modv=\"not\"/></query></difference>\n<print from=\"d\" mode=\"ids_only\"/></osm-script>",
            "\n\nrel[\"route\"=\"bus\"](around:100,1.5,2.5)->.r;\n(way(r.r); - way.r[\"name\"];)->.d;\n.d out ids;",
        );
        check(
            r#"<item set="a"/><print from="a"/>"#,
            "\n\n.a->.a;.a out body;",
        );
    }

    #[test]
    fn rejects_injection_and_unsupported() {
        assert!(to_ql(r#"<osm-script><make type="x"/></osm-script>"#).is_err());
        assert!(
            to_ql(
                r#"<query type="node" into="a;out"><bbox-query s="1" w="2" n="3" e="4"/></query>"#
            )
            .is_err()
        );
        assert_eq!(
            to_ql(r#"<osm-script><bbox-query s="1;out;" w="2" n="3" e="4"/></osm-script>"#)
                .unwrap(),
            "\nnode(1,2,3,4);"
        );
        assert!(
            to_ql(r#"<query type="node"><has-kv k="a&quot;]" v="b"/></query><print/>"#).is_ok()
        );
        let e = to_ql(r#"<osm-script><print mode="ids"/></osm-script>"#)
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with(
                "line 2: static error: For the attribute \"mode\" of the element \"print\""
            ),
            "{e}"
        );
        let e = to_ql(r#"<osm-script></query></osm-script>"#)
            .unwrap_err()
            .to_string();
        assert_eq!(e, "line 2: parse error: mismatched tag");
    }
}

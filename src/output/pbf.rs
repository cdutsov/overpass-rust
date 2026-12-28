//! `[out:pbf]`: OSM PBF files (docs/spec/output.md §14). The field numbers are
//! those of `fileformat.proto` and `osmformat.proto`.

use super::flags::{META, TAGS};
use super::{Bounds, COPYRIGHT, GENERATOR, GeomOut, Item, MetaOut};
use crate::exec::fetch::{Interrupted, Limits};
use crate::model::{ElemType, Node, Tags};
use crate::ql::ast::{GeomMode, OutMode, OutOpts, Stmt, StmtKind};
use flate2::{Compression, write::ZlibEncoder};
use rustc_hash::FxHashMap;
use std::io::{self, Write};

/// Web servers compress `application/x-protobuf` a second time.
pub const CONTENT_TYPE: &str = "application/octet-stream";
/// Elements per block: some readers do not take more.
pub const BLOCK: usize = 8000;
/// Bytes per block before compression. The format recommends less than 16 MiB.
const BLOCK_BYTES: usize = 8 << 20;
/// Readers refuse blocks of this size.
const BLOB_MAX: usize = 32 << 20;
/// Blocks held in memory at a time.
const SECTION: usize = 16;
/// Level 6 takes 1.2 to 1.6 times as long for 1% less output.
const LEVEL: u32 = 3;

const TYPES: &str = "a PBF file holds nodes, ways and relations only";

fn unfit(o: &OutOpts) -> Option<(&'static str, &'static str)> {
    if o.count {
        return Some(("out count", TYPES));
    }
    if o.noids {
        return Some(("out noids", "the elements of a PBF file need their ids"));
    }
    match o.mode {
        OutMode::Ids => {
            return Some((
                "out ids",
                "the nodes of a PBF file need their coordinates, as with \"out skel\"",
            ));
        }
        OutMode::Tags => {
            return Some((
                "out tags",
                "the nodes of a PBF file need their coordinates, as with \"out body\"",
            ));
        }
        OutMode::Skel | OutMode::Body | OutMode::Meta => {}
    }
    let geom = match o.geom {
        GeomMode::None => return None,
        GeomMode::Geom => "out geom",
        GeomMode::Bb => "out bb",
        GeomMode::Center => "out center",
    };
    Some((
        geom,
        "a PBF file has the coordinates in its nodes; add them with \"(._;>;);\"",
    ))
}

fn message((what, why): (&str, &str)) -> String {
    format!("The selected output format does not support \"{what}\": {why}.")
}

/// The error is the line and the message of the first statement that does not fit.
pub fn check(stmts: &[Stmt]) -> Result<(), (usize, String)> {
    for s in stmts {
        match &s.kind {
            StmtKind::Out { opts, .. } => {
                if let Some(u) = unfit(opts) {
                    return Err((s.line, message(u)));
                }
            }
            StmtKind::Make { .. } => return Err((s.line, message(("make", TYPES)))),
            StmtKind::Convert { .. } => return Err((s.line, message(("convert", TYPES)))),
            StmtKind::Union(v) => check(v)?,
            StmtKind::Difference(a, b) => {
                check(std::slice::from_ref(a))?;
                check(std::slice::from_ref(b))?;
            }
            StmtKind::Foreach { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::Complete { body, .. }
            | StmtKind::Retro { body, .. }
            | StmtKind::Compare { body, .. } => check(body)?,
            StmtKind::If { then, els, .. } => {
                check(then)?;
                check(els)?;
            }
            StmtKind::Query { .. }
            | StmtKind::Recurse { .. }
            | StmtKind::Item { .. }
            | StmtKind::IsIn { .. }
            | StmtKind::MapToArea { .. }
            | StmtKind::Timeline { .. }
            | StmtKind::Unsupported(_) => {}
        }
    }
    Ok(())
}

pub fn no_place_for(what: &str) -> String {
    message((what, TYPES))
}

fn varint(b: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        b.push(v as u8 | 0x80);
        v >>= 7;
    }
    b.push(v as u8);
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn number(b: &mut Vec<u8>, field: u32, v: u64) {
    varint(b, (field as u64) << 3);
    varint(b, v);
}

fn data(b: &mut Vec<u8>, field: u32, v: &[u8]) {
    varint(b, (field as u64) << 3 | 2);
    varint(b, v.len() as u64);
    b.extend_from_slice(v);
}

/// `raw` holds the parts of one message.
fn blob(out: &mut Vec<u8>, kind: &str, raw: &[&[u8]]) -> io::Result<()> {
    let size: usize = raw.iter().map(|p| p.len()).sum();
    let mut z = ZlibEncoder::new(Vec::with_capacity(size / 2 + 64), Compression::new(LEVEL));
    for p in raw {
        z.write_all(p)?;
    }
    let z = z.finish()?;
    if size.max(z.len() + 64) >= BLOB_MAX {
        return Err(io::Error::other(format!(
            "an element takes {} MiB, more than a block of a PBF file can hold",
            size >> 20
        )));
    }
    let mut msg = Vec::with_capacity(16);
    number(&mut msg, 2, size as u64); // raw_size
    varint(&mut msg, 3 << 3 | 2); // zlib_data
    varint(&mut msg, z.len() as u64);
    let mut head = Vec::with_capacity(24);
    data(&mut head, 1, kind.as_bytes());
    number(&mut head, 3, (msg.len() + z.len()) as u64); // datasize
    out.extend_from_slice(&(head.len() as u32).to_be_bytes());
    out.extend_from_slice(&head);
    out.extend_from_slice(&msg);
    out.extend_from_slice(&z);
    Ok(())
}

/// String 0 is the empty one: in the tags of dense nodes, a 0 ends a node.
struct Strings {
    table: Vec<u8>,
    known: FxHashMap<Box<str>, u32>,
}

impl Default for Strings {
    fn default() -> Strings {
        let mut table = Vec::new();
        data(&mut table, 1, b"");
        Strings {
            table,
            known: FxHashMap::default(),
        }
    }
}

impl Strings {
    fn index(&mut self, s: &str) -> u64 {
        // never 0, not even for an empty string: a 0 ends the tags of a node
        if let Some(&n) = self.known.get(s) {
            return n as u64;
        }
        let n = self.known.len() as u32 + 1;
        self.known.insert(s.into(), n);
        data(&mut self.table, 1, s.as_bytes());
        n as u64
    }
}

#[derive(Default)]
struct Deltas {
    b: Vec<u8>,
    last: i64,
}

impl Deltas {
    fn push(&mut self, v: i64) {
        varint(&mut self.b, zigzag(v.wrapping_sub(self.last)));
        self.last = v;
    }
}

#[derive(Default)]
struct Dense {
    id: Deltas,
    lat: Deltas,
    lon: Deltas,
    tags: Vec<u8>,
    tagged: bool,
    version: Vec<u8>,
    time: Deltas,
    changeset: Deltas,
    uid: Deltas,
    user: Deltas,
}

impl Dense {
    fn add(&mut self, n: &Node, fl: u32, meta: Option<&MetaOut>, strings: &mut Strings) {
        self.id.push(n.id as i64);
        // 1e-7 degrees, the default granularity
        self.lat.push(n.pos.y as i64 - 910_000_000);
        self.lon.push(n.pos.ilon() as i64);
        if fl & TAGS != 0 {
            for (k, v) in &n.tags {
                varint(&mut self.tags, strings.index(k));
                varint(&mut self.tags, strings.index(v));
                self.tagged = true;
            }
        }
        self.tags.push(0);
        if let Some(m) = meta {
            varint(&mut self.version, m.meta.version as u64);
            self.time.push(m.meta.timestamp);
            self.changeset.push(m.meta.changeset as i64);
            self.uid.push(m.meta.uid as i64);
            self.user.push(strings.index(m.user.unwrap_or("")) as i64);
        }
    }

    fn message(&self, meta: bool) -> Vec<u8> {
        let mut b = Vec::new();
        data(&mut b, 1, &self.id.b);
        if meta {
            let mut info = Vec::new();
            for (field, v) in [
                (1, &self.version),
                (2, &self.time.b),
                (3, &self.changeset.b),
                (4, &self.uid.b),
                (5, &self.user.b),
            ] {
                data(&mut info, field, v);
            }
            data(&mut b, 5, &info);
        }
        data(&mut b, 8, &self.lat.b);
        data(&mut b, 9, &self.lon.b);
        if self.tagged {
            data(&mut b, 10, &self.tags);
        }
        b
    }
}

/// Nodes with and without meta data are apart: a column has a value for every node.
#[derive(Clone, Copy, PartialEq)]
enum Group {
    Nodes { meta: bool },
    Ways,
    Relations,
}

#[derive(Default)]
struct Block {
    strings: Strings,
    groups: Vec<u8>,
    open: Option<Group>,
    nodes: Dense,
    elems: Vec<u8>,
    len: usize,
    elem: Vec<u8>,
    array: Vec<u8>,
}

/// Upper bound of what an element adds to its block.
fn most_bytes(item: &Item, meta: Option<&MetaOut>) -> usize {
    // a number takes at most 10 bytes, one of 32 bits 5
    let tags = |t: &Tags| t.byte_len() + 22 * t.len();
    200 + meta.map_or(0, |m| m.user.map_or(0, str::len))
        + match item {
            Item::Node(n) => tags(&n.tags),
            Item::Way(w) => tags(&w.tags) + 10 * w.nodes.len(),
            Item::Relation(r) => {
                tags(&r.tags) + r.members.iter().map(|m| 22 + m.role.len()).sum::<usize>()
            }
            Item::Derived { .. } => 0,
        }
}

impl Block {
    fn add(&mut self, item: &Item, fl: u32, meta: Option<&MetaOut>) -> io::Result<()> {
        let meta = meta.filter(|_| fl & META != 0);
        self.len += 1;
        match item {
            Item::Node(n) => {
                self.open_group(Group::Nodes {
                    meta: meta.is_some(),
                });
                self.nodes.add(n, fl, meta, &mut self.strings);
            }
            Item::Way(w) => {
                self.open_group(Group::Ways);
                self.begin(w.id, &w.tags, fl, meta);
                let mut refs = Deltas {
                    b: std::mem::take(&mut self.array),
                    last: 0,
                };
                w.nodes.iter().for_each(|&n| refs.push(n as i64));
                self.array = refs.b;
                self.end_array(8);
                data(&mut self.elems, 3, &self.elem);
            }
            Item::Relation(r) => {
                self.open_group(Group::Relations);
                self.begin(r.id, &r.tags, fl, meta);
                for m in &r.members {
                    let role = self.strings.index(&m.role);
                    varint(&mut self.array, role);
                }
                self.end_array(8);
                let mut ids = Deltas {
                    b: std::mem::take(&mut self.array),
                    last: 0,
                };
                r.members.iter().for_each(|m| ids.push(m.id as i64));
                self.array = ids.b;
                self.end_array(9);
                for m in &r.members {
                    self.array.push(match m.mtype {
                        ElemType::Node => 0,
                        ElemType::Way => 1,
                        ElemType::Relation => 2,
                        ElemType::Area | ElemType::Derived => {
                            return Err(io::Error::other(no_place_for("areas")));
                        }
                    });
                }
                self.end_array(10);
                data(&mut self.elems, 4, &self.elem);
            }
            Item::Derived { .. } => return Err(io::Error::other(no_place_for("derived elements"))),
        }
        Ok(())
    }

    fn begin(&mut self, id: u64, tags: &Tags, fl: u32, meta: Option<&MetaOut>) {
        self.elem.clear();
        number(&mut self.elem, 1, id);
        if fl & TAGS != 0 {
            for (k, _) in tags {
                let k = self.strings.index(k);
                varint(&mut self.array, k);
            }
            self.end_array(2);
            for (_, v) in tags {
                let v = self.strings.index(v);
                varint(&mut self.array, v);
            }
            self.end_array(3);
        }
        if let Some(m) = meta {
            for (field, v) in [
                (1, m.meta.version as u64),
                (2, m.meta.timestamp as u64),
                (3, m.meta.changeset),
                (4, m.meta.uid as u64),
            ] {
                number(&mut self.array, field, v);
            }
            if let Some(u) = m.user {
                let u = self.strings.index(u);
                number(&mut self.array, 5, u);
            }
            self.end_array(4);
        }
    }

    fn end_array(&mut self, field: u32) {
        if !self.array.is_empty() {
            data(&mut self.elem, field, &self.array);
            self.array.clear();
        }
    }

    fn open_group(&mut self, g: Group) {
        if self.open != Some(g) {
            self.close_group();
            self.open = Some(g);
        }
    }

    fn close_group(&mut self) {
        match self.open.take() {
            None => {}
            Some(Group::Nodes { meta }) => {
                let mut g = Vec::new();
                data(&mut g, 2, &std::mem::take(&mut self.nodes).message(meta));
                data(&mut self.groups, 2, &g);
            }
            Some(Group::Ways | Group::Relations) => {
                data(&mut self.groups, 2, &self.elems);
                self.elems.clear();
            }
        }
    }

    fn finish(mut self, out: &mut Vec<u8>) -> io::Result<()> {
        self.close_group();
        let mut head = Vec::new();
        varint(&mut head, 1 << 3 | 2); // stringtable
        varint(&mut head, self.strings.table.len() as u64);
        blob(out, "OSMData", &[&head, &self.strings.table, &self.groups])
    }
}

#[derive(Default)]
pub struct File {
    pub time: Option<i64>,
    pub bbox: Option<Bounds>,
    pub limits: Limits,
    /// A PBF file does not have a place for a remark: the query ends with this error.
    pub failed: Option<String>,
    begun: bool,
    block: Block,
    bytes: usize,
}

impl File {
    fn begin(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        if std::mem::replace(&mut self.begun, true) {
            return Ok(());
        }
        let mut b = Vec::new();
        // not across the 180th meridian: readers take west for the lower bound
        if let Some((s, w, n, e)) = self.bbox.filter(|b| b.1 <= b.3) {
            let mut m = Vec::new();
            for (field, v) in [(1, w), (2, e), (3, n), (4, s)] {
                number(&mut m, field, zigzag((v * 1e9).round() as i64));
            }
            data(&mut b, 1, &m);
        }
        data(&mut b, 4, b"OsmSchema-V0.6");
        data(&mut b, 4, b"DenseNodes");
        data(&mut b, 16, GENERATOR.as_bytes());
        data(&mut b, 17, COPYRIGHT.as_bytes());
        if let Some(t) = self.time {
            number(&mut b, 32, t as u64);
        }
        blob(out, "OSMHeader", &[&b])
    }

    fn end_block(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        if self.block.len == 0 {
            return Ok(());
        }
        self.bytes = 0;
        std::mem::take(&mut self.block).finish(out)
    }

    pub fn add(
        &mut self,
        item: &Item,
        fl: u32,
        meta: Option<&MetaOut>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        self.begin(out)?;
        let bytes = most_bytes(item, meta);
        if self.block.len == BLOCK || self.bytes + bytes > BLOCK_BYTES {
            self.end_block(out)?;
        }
        self.bytes += bytes;
        self.block.add(item, fl, meta)
    }

    /// Encodes whole blocks in parallel. Returns the number of elements taken;
    /// the rest fits into one block.
    pub fn add_blocks(
        &mut self,
        list: &[(Item, GeomOut, Option<MetaOut>)],
        fl: u32,
        mut sink: impl FnMut(Vec<u8>) -> io::Result<()>,
    ) -> io::Result<usize> {
        let mut out = Vec::new();
        self.begin(&mut out)?;
        self.end_block(&mut out)?;
        sink(out)?;
        let (mut blocks, mut start, mut bytes) = (Vec::new(), 0, 0);
        for (i, (item, _, meta)) in list.iter().enumerate() {
            let b = most_bytes(item, meta.as_ref());
            if i > start && (i - start == BLOCK || bytes + b > BLOCK_BYTES) {
                blocks.push(&list[start..i]);
                (start, bytes) = (i, 0);
            }
            bytes += b;
        }
        if list.len() - start == BLOCK {
            blocks.push(&list[start..]);
            start = list.len();
        }
        let limits = &self.limits;
        for section in blocks.chunks(SECTION) {
            crate::exec::par_run(
                section,
                2,
                |elems| {
                    if limits.expired() {
                        return Err(io::Error::other(Interrupted));
                    }
                    let mut b = Block::default();
                    for (item, _, meta) in *elems {
                        b.add(item, fl, meta.as_ref())?;
                    }
                    let mut out = Vec::new();
                    b.finish(&mut out)?;
                    Ok(out)
                },
                &mut sink,
            )?;
        }
        Ok(start)
    }

    pub fn end(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        self.begin(out)?;
        self.end_block(out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::Printer;
    use super::super::flags::*;
    use super::*;
    use crate::geo::{Pt, Rect};
    use crate::model::*;
    use crate::ql::ast::OutFormat;
    use crate::update::pbf::read;
    use crate::update::{Change, Elem};
    use osmpbf::{BlobDecode, BlobReader};

    const BODY: u32 = ID | COORDS | NDS | MEMBERS | TAGS;
    const ALL: u32 = BODY | VERSION | META;

    type One = (Elem, Option<(Meta, Option<&'static str>)>);

    fn node(id: Id, lat: f64, lon: f64, tags: &[(&str, &str)]) -> Elem {
        Elem::Node(Node {
            id,
            pos: Pt::from_ll(lat, lon),
            tags: Tags::from_pairs(tags.iter().copied()),
            expires: NOW,
        })
    }

    fn way(id: Id, nodes: Vec<Id>, tags: &[(&str, &str)]) -> Elem {
        Elem::Way(Way {
            id,
            nodes,
            tags: Tags::from_pairs(tags.iter().copied()),
            bbox: Rect::EMPTY,
            missing: false,
            expires: NOW,
        })
    }

    fn relation(id: Id, members: Vec<(ElemType, Id, String)>, tags: &[(&str, &str)]) -> Elem {
        let members = members
            .into_iter()
            .map(|(mtype, id, role)| Member {
                mtype,
                id,
                role: role.into(),
            })
            .collect();
        Elem::Relation(Relation {
            id,
            members,
            tags: Tags::from_pairs(tags.iter().copied()),
            bbox: Rect::EMPTY,
            spatial: false,
            expires: NOW,
        })
    }

    fn meta(n: u64) -> Option<(Meta, Option<&'static str>)> {
        let user = ["anna", "böb <\"&>", "用户", "a\nb"][n as usize % 4];
        Some((
            Meta {
                version: 1 + n as u32 % 90,
                timestamp: 1_100_000_000 + n as i64 * 7919,
                changeset: n * n % 170_000_000,
                uid: (n * 31 % 20_000_000) as u32,
            },
            Some(user),
        ))
    }

    fn item(e: &Elem) -> Item<'_> {
        match e {
            Elem::Node(n) => Item::Node(n),
            Elem::Way(w) => Item::Way(w),
            Elem::Relation(r) => Item::Relation(r),
        }
    }

    /// `batch`: elements per print window, 0 for one by one.
    fn write(elems: &[One], fl: u32, batch: usize) -> io::Result<Vec<u8>> {
        let mut p = Printer::new(Vec::new(), OutFormat::Pbf);
        p.header("2026-12-22T08:00:00Z", None);
        let list: Vec<(Item, GeomOut, Option<MetaOut>)> = elems
            .iter()
            .map(|(e, m)| {
                (
                    item(e),
                    GeomOut::default(),
                    m.as_ref().map(|(meta, user)| MetaOut {
                        meta: *meta,
                        user: *user,
                    }),
                )
            })
            .collect();
        if batch == 0 {
            for (i, g, m) in &list {
                p.item(i, fl, g, m.as_ref())?;
            }
        } else {
            for win in list.chunks(batch) {
                p.items(win, fl)?;
            }
        }
        p.footer()?;
        Ok(p.w)
    }

    fn temp(bytes: &[u8]) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let f = std::env::temp_dir().join(format!(
            "pbf-output-{}-{}.osm.pbf",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&f, bytes).unwrap();
        f
    }

    fn read_back(bytes: &[u8]) -> Vec<Change> {
        let f = temp(bytes);
        let mut out = Vec::new();
        let h = read(&f, false, |c| {
            out.push(c);
            Ok(())
        })
        .unwrap();
        std::fs::remove_file(f).unwrap();
        assert_eq!(h.timestamp, parse_timestamp("2026-12-22T08:00:00Z"));
        assert!(h.sequence.is_none() && h.url.is_none());
        out
    }

    fn debug(e: &Elem) -> String {
        match e {
            Elem::Node(n) => format!("{n:?}"),
            Elem::Way(w) => format!("{w:?}"),
            Elem::Relation(r) => format!("{r:?}"),
        }
    }

    #[track_caller]
    fn assert_same(bytes: &[u8], elems: &[One]) {
        let got = read_back(bytes);
        assert_eq!(got.len(), elems.len());
        for (g, (e, m)) in got.iter().zip(elems) {
            assert_eq!(debug(&g.elem), debug(e));
            assert!(!g.delete);
            assert_eq!(g.meta, m.map(|m| m.0), "{}", debug(e));
            assert_eq!(
                g.user.as_deref().unwrap_or(""),
                m.and_then(|m| m.1).unwrap_or(""),
                "{}",
                debug(e)
            );
        }
    }

    /// Elements and bytes before compression of each block.
    fn blocks(bytes: &[u8]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut at = 0;
        let mut elements =
            BlobReader::new(bytes).filter_map(|b| match b.unwrap().decode().unwrap() {
                BlobDecode::OsmData(d) => Some(d.elements().count()),
                _ => None,
            });
        while at < bytes.len() {
            let field = |b: &[u8], want: u64| {
                let (mut i, mut found) = (0, 0);
                let varint = |i: &mut usize| {
                    let (mut v, mut s) = (0u64, 0);
                    loop {
                        let x = b[*i];
                        *i += 1;
                        v |= ((x & 0x7f) as u64) << s;
                        s += 7;
                        if x < 0x80 {
                            return v;
                        }
                    }
                };
                while i < b.len() {
                    let tag = varint(&mut i);
                    let v = varint(&mut i);
                    if tag >> 3 == want {
                        found = v as usize;
                    }
                    if tag & 7 == 2 {
                        i += v as usize;
                    }
                }
                found
            };
            let head = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            let size = field(&bytes[at + 4..at + 4 + head], 3);
            let start = at + 4 + head;
            let raw = field(&bytes[start..start + size], 2);
            if at > 0 {
                out.push((elements.next().unwrap(), raw));
            }
            at = start + size;
        }
        assert!(elements.next().is_none());
        out
    }

    #[test]
    fn elements_come_back_as_written() {
        let long = "ü".repeat(255);
        let elems: Vec<One> = vec![
            (
                node(
                    1,
                    47.3769,
                    8.5417,
                    &[
                        ("amenity", "cafe"),
                        ("name", "Café \"Zürich\"\n<&>"),
                        ("empty", ""),
                    ],
                ),
                meta(1),
            ),
            (node(12_345_678_901, -45.1234567, -12.7654321, &[]), meta(2)),
            (node(5, 90.0, 180.0, &[("k", "k")]), meta(3)),
            (node(6, -90.0, -180.0, &[("k\t", "\u{1}\u{7f}🚲")]), meta(4)),
            (node(7, 0.0, 179.9999999, &[(&long, &long)]), meta(5)),
            (
                node(8, -1e-7, -1e-7, &[("", "no key"), ("both", "")]),
                meta(6),
            ),
            (
                node(i64::MAX as u64, 89.9999999, -179.9999999, &[]),
                meta(7),
            ),
            (node(1, 47.3769, 8.5417, &[]), meta(8)),
            (node(2, 1.0, 2.0, &[("a", "b")]), None),
            (node(3, 1.0, 2.0, &[("a", "b")]), meta(9)),
            (
                node(4, 1.0, 2.0, &[]),
                Some((
                    Meta {
                        version: 3,
                        timestamp: 1_200_000_000,
                        changeset: 0,
                        uid: 0,
                    },
                    None,
                )),
            ),
            (
                way(
                    1,
                    vec![5, 6, 5, 1, i64::MAX as u64, 1],
                    &[("highway", "path"), ("name", "a=b,c")],
                ),
                meta(10),
            ),
            (way(2, vec![], &[]), None),
            (way(i64::MAX as u64, vec![1], &[]), meta(u32::MAX as u64)),
            (node(9, 1.0, 2.0, &[]), None),
            (
                relation(
                    1,
                    vec![
                        (ElemType::Way, 1, "outer".into()),
                        (ElemType::Node, i64::MAX as u64, "".into()),
                        (ElemType::Relation, 1, "ïnner ".into()),
                        (ElemType::Way, 1, "outer".into()),
                    ],
                    &[("type", "multipolygon")],
                ),
                meta(11),
            ),
            (relation(2, vec![], &[]), None),
            (
                relation(
                    3,
                    (0..40_000)
                        .map(|i| {
                            (
                                if i % 3 == 0 {
                                    ElemType::Node
                                } else {
                                    ElemType::Way
                                },
                                1_000_000 - i * 17,
                                format!("role {}", i % 5_000),
                            )
                        })
                        .collect(),
                    &[("route", "bus")],
                ),
                meta(12),
            ),
        ];
        for batch in [0, 1, 4, 100] {
            assert_same(&write(&elems, ALL, batch).unwrap(), &elems);
        }
        let without = |tags: bool| -> Vec<One> {
            elems
                .iter()
                .map(|(e, _)| {
                    let mut e = e.clone();
                    if !tags {
                        match &mut e {
                            Elem::Node(n) => n.tags.clear(),
                            Elem::Way(w) => w.tags.clear(),
                            Elem::Relation(r) => r.tags.clear(),
                        }
                    }
                    (e, None)
                })
                .collect()
        };
        assert_same(&write(&elems, BODY, 100).unwrap(), &without(true));
        assert_same(&write(&elems, BODY & !TAGS, 100).unwrap(), &without(false));
    }

    #[test]
    fn large_sets_in_blocks_of_8000() {
        let make = |i: u64| -> One {
            let name = format!("name {}", i * 7 % 5000);
            let tags = [("name", name.as_str()), ("n", "1")];
            (
                node(
                    i * 3 + 1,
                    (i % 1800) as f64 / 10.0 - 90.0,
                    (i % 3600) as f64 / 10.0 - 180.0,
                    &tags[..i as usize % 3],
                ),
                if i % 5000 == 4999 { None } else { meta(i) },
            )
        };
        let elems: Vec<One> = (0..41_000).map(make).collect();
        let sizes = |b: &[u8]| blocks(b).iter().map(|b| b.0).collect::<Vec<_>>();
        for (len, batch, want) in [
            (15_999, 64_000, vec![8000, 7999]),
            (16_000, 64_000, vec![8000, 8000]),
            (16_001, 64_000, vec![8000, 8000, 1]),
            (41_000, 64_000, vec![8000, 8000, 8000, 8000, 8000, 1000]),
            (41_000, 20_500, vec![8000, 8000, 4500, 8000, 8000, 4500]),
            (41_000, 9_000, vec![8000, 8000, 8000, 8000, 8000, 1000]),
            (17_000, 0, vec![8000, 8000, 1000]),
        ] {
            let b = write(&elems[..len], ALL, batch).unwrap();
            assert_eq!(sizes(&b), want, "{len} in windows of {batch}");
            assert_same(&b, &elems[..len]);
        }
    }

    #[test]
    fn blocks_end_by_size() {
        let ways: Vec<One> = (1..=18_000)
            .map(|i| {
                (
                    way(
                        i,
                        (0..if i % 1000 == 0 { 2_000 } else { 300 })
                            .map(|k| (i * 7_919_777 + k * 104_729_131) % 12_000_000_000)
                            .collect(),
                        &[],
                    ),
                    None,
                )
            })
            .collect();
        let roles: Vec<One> = (1..=12)
            .map(|i| {
                (
                    relation(
                        i,
                        (0..3000)
                            .map(|k| {
                                (
                                    ElemType::Way,
                                    (k * 7_919_777_777) % 12_000_000_000,
                                    format!("{i}/{k}/{}", "r".repeat(1000)),
                                )
                            })
                            .collect(),
                        &[],
                    ),
                    None,
                )
            })
            .collect();
        for (elems, batch) in [
            (&ways, 64_000),
            (&ways, 1_000),
            (&roles, 64_000),
            (&roles, 1),
        ] {
            let b = write(elems, BODY, batch).unwrap();
            let sizes = blocks(&b);
            assert!(sizes.len() > elems.len() / BLOCK + 1, "{sizes:?}");
            assert!(
                sizes
                    .iter()
                    .all(|&(n, raw)| n <= BLOCK && raw <= BLOCK_BYTES),
                "{sizes:?}"
            );
            assert_same(&b, elems);
        }
        let huge = |members: u64| -> One {
            (
                relation(
                    77,
                    (0..members)
                        .map(|k| (ElemType::Node, k, format!("{k}{}", "x".repeat(1000))))
                        .collect(),
                    &[],
                ),
                None,
            )
        };
        let elems = [ways[0].clone(), huge(15_000), ways[1].clone()];
        let b = write(&elems, BODY, 3).unwrap();
        assert_eq!(
            blocks(&b).iter().map(|b| b.0).collect::<Vec<_>>(),
            [1, 1, 1]
        );
        assert_same(&b, &elems);
        let err = write(&[huge(34_000)], BODY, 1).unwrap_err().to_string();
        assert!(
            err.contains("more than a block of a PBF file can hold"),
            "{err}"
        );
    }

    #[test]
    fn header_fields() {
        let header = |ts: &str, bbox: Option<Bounds>| {
            let mut p = Printer::new(Vec::new(), OutFormat::Pbf);
            p.header(ts, None);
            if let Some(b) = &bbox {
                p.global_bbox(b);
            }
            p.footer().unwrap();
            let mut blobs = BlobReader::new(&p.w[..]);
            let BlobDecode::OsmHeader(h) = blobs.next().unwrap().unwrap().decode().unwrap() else {
                panic!("not a header")
            };
            assert!(
                blobs.next().is_none(),
                "a query without results has the header only"
            );
            h
        };
        let h = header(
            "2026-12-22T08:00:00Z",
            Some((-47.13, -9.51, 47.1500001, 180.0)),
        );
        assert_eq!(h.required_features(), ["OsmSchema-V0.6", "DenseNodes"]);
        assert!(
            h.optional_features().is_empty(),
            "the elements are not sorted"
        );
        assert_eq!(h.writing_program(), Some(GENERATOR));
        assert_eq!(h.source(), Some(COPYRIGHT));
        assert_eq!(h.osmosis_replication_timestamp(), Some(1_797_926_400));
        let b = h.bbox().unwrap();
        for (got, want) in [
            (b.bottom, -47.13),
            (b.left, -9.51),
            (b.top, 47.1500001),
            (b.right, 180.0),
        ] {
            assert!((got - want).abs() < 1e-9, "{got} {want}");
        }
        let h = header("mock-up-init", Some((-20.0, 170.0, -10.0, -170.0)));
        assert!(h.bbox().is_none() && h.osmosis_replication_timestamp().is_none());
    }

    #[test]
    fn remark_leaves_the_file_out() {
        let mut p = Printer::new(Vec::new(), OutFormat::Pbf);
        p.header("2026-12-22T08:00:00Z", None);
        p.item(
            &item(&node(1, 1.0, 2.0, &[])),
            BODY,
            &GeomOut::default(),
            None,
        )
        .unwrap();
        p.remark("runtime error: first");
        p.remark("runtime error: second");
        p.footer().unwrap();
        assert_eq!(p.failure(), Some("runtime error: first"));
        assert!(p.w.is_empty());
    }

    #[test]
    fn limits_stop_large_sets() {
        let elems: Vec<One> = (1..=20_000)
            .map(|i| (node(i, 1.0, 2.0, &[]), None))
            .collect();
        let list: Vec<(Item, GeomOut, Option<MetaOut>)> = elems
            .iter()
            .map(|(e, _)| (item(e), GeomOut::default(), None))
            .collect();
        let mut p = Printer::new(Vec::new(), OutFormat::Pbf);
        p.set_limits(&Limits {
            deadline: Some(std::time::Instant::now()),
            ..Default::default()
        });
        std::thread::sleep(std::time::Duration::from_millis(2));
        let e = p.items(&list, BODY).unwrap_err();
        assert!(crate::exec::fetch::is_interrupted(&e.into()));
    }

    #[test]
    fn options_without_a_place_are_refused() {
        let ask = |q: &str| crate::ql::parse(q).map(|_| ()).map_err(|e| e.to_string());
        for (stmt, name) in [
            ("node(1);\nout ids;", "out ids"),
            ("node(1);\nout tags;", "out tags"),
            ("node(1);\nout meta noids;", "out noids"),
            ("node(1);\nout count;", "out count"),
            ("node(1);\nout geom;", "out geom"),
            ("node(1);\nout skel geom(1,2,3,4) 5;", "out geom"),
            ("node(1);\nout bb;", "out bb"),
            ("node(1);\nout meta center qt;", "out center"),
            ("node(1);\nmake x n=count(nodes);", "make"),
            ("node(1);\nconvert x ::id=id();", "convert"),
            ("(node(1);\nmake x n=1;);out;", "make"),
            ("(node(1); -\nconvert x n=1;);out;", "convert"),
            ("node(1);foreach{\nout ids;}", "out ids"),
            ("node(1);for (id()) {\nout ids;}", "out ids"),
            ("node(1);complete{\nout ids;}", "out ids"),
            ("if (1) { out; } else {\nout ids; }", "out ids"),
            ("retro (\"2020-01-01T00:00:00Z\") {\nout ids;}", "out ids"),
        ] {
            let want = format!(
                "line 2: static error: The selected output format does not support \"{name}\": "
            );
            let got = ask(&format!("[out:pbf];{stmt}")).unwrap_err();
            assert!(got.starts_with(&want), "{stmt}: {got}");
            assert_eq!(ask(&format!("[out:json];{stmt}")), Ok(()), "{stmt}");
        }
        for diff in ["diff", "adiff"] {
            assert_eq!(
                ask(&format!(
                    "[out:pbf][{diff}:\"2020-01-01T00:00:00Z\"];node(1);out;"
                ))
                .unwrap_err(),
                "line 1: static error: The selected output format does not support the diff or adiff mode."
            );
        }
        assert_eq!(
            ask("[out:pbf(lz4)];node(1);out;").unwrap_err(),
            "line 1: parse error: ']' expected - '(' found."
        );
        assert!(ask("<osm-script output=\"pbf\"><id-query type=\"node\" ref=\"1\"/><print mode=\"ids_only\"/></osm-script>").unwrap_err().contains("\"out ids\""));
        for q in [
            "out;",
            "out skel;",
            "out body qt 10;",
            "out meta asc;",
            "out;out skel;",
            "timeline(node,1);for(t[\"created\"]){retro(_.val){node(1);out meta;}}",
            "is_in(1,2);way(pivot);out;",
        ] {
            assert_eq!(ask(&format!("[out:pbf];node(1);{q}")), Ok(()), "{q}");
        }
    }
}

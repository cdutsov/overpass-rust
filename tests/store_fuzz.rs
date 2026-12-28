//! Run on its own (`cargo test --release --test store_fuzz -- --ignored`; about 10 s, under
//! 1 GB, at most 20,000 nodes and 45,000 changes a run). Random diffs against the store: a database that got its data through
//! many diffs must hold the same elements and index entries as one that
//! was loaded with the final state, and every table must agree with the
//! elements (id index, tag index, relation members, pending entries, boxes).
//! The areas built with the diffs must be those of a full build.

use heed::types::Bytes;
use overpass::geo::{Cell, Pt, Rect, anchor_cell};
use overpass::import::{ImportReport, apply_reader, import_file, update_files};
use overpass::model::*;
use overpass::store::codec::{self, Pick};
use overpass::store::{Db, tag_prefix};
use overpass::update::areas;
use std::collections::{BTreeMap, BTreeSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

type TagList = Vec<(String, String)>;

#[derive(Clone, Default)]
struct Model {
    /// (lat, lon) in 1e-7 degrees
    nodes: BTreeMap<u64, ((i64, i64), TagList)>,
    ways: BTreeMap<u64, (Vec<u64>, TagList)>,
    rels: BTreeMap<u64, (Vec<(u8, u64, String)>, TagList)>,
    versions: BTreeMap<(u8, u64), u32>,
    dead_nodes: Vec<u64>,
    next_id: u64,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn deg(v: i64) -> String {
    format!(
        "{}{}.{:07}",
        if v < 0 { "-" } else { "" },
        v.abs() / 10_000_000,
        v.abs() % 10_000_000
    )
}

fn tags_xml(t: &TagList) -> String {
    t.iter()
        .map(|(k, v)| format!("<tag k=\"{}\" v=\"{}\"/>", esc(k), esc(v)))
        .collect()
}

impl Model {
    fn version(&mut self, t: u8, id: u64) -> u32 {
        let v = self.versions.entry((t, id)).or_insert(0);
        *v += 1;
        *v
    }
    fn head(&mut self, t: u8, id: u64) -> String {
        let v = self.version(t, id);
        format!(
            "id=\"{id}\" version=\"{v}\" timestamp=\"2026-11-0{}T00:00:{:02}Z\" changeset=\"{}\" uid=\"{}\" user=\"u{}\"",
            1 + v % 9,
            id % 60,
            1000 + v,
            1 + id % 5,
            1 + id % 5
        )
    }
    fn node_xml(&mut self, id: u64) -> String {
        let h = self.head(0, id);
        let ((lat, lon), tags) = &self.nodes[&id];
        format!(
            "<node {h} lat=\"{}\" lon=\"{}\">{}</node>\n",
            deg(*lat),
            deg(*lon),
            tags_xml(tags)
        )
    }
    fn way_xml(&mut self, id: u64) -> String {
        let h = self.head(1, id);
        let (nodes, tags) = &self.ways[&id];
        let nds: String = nodes.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
        format!("<way {h}>{nds}{}</way>\n", tags_xml(tags))
    }
    fn rel_xml(&mut self, id: u64) -> String {
        let h = self.head(2, id);
        let (members, tags) = &self.rels[&id];
        let ms: String = members
            .iter()
            .map(|(t, r, role)| {
                format!(
                    "<member type=\"{}\" ref=\"{r}\" role=\"{}\"/>",
                    ["node", "way", "relation"][*t as usize],
                    esc(role)
                )
            })
            .collect();
        format!("<relation {h}>{ms}{}</relation>\n", tags_xml(tags))
    }
    /// The whole state as an OSM file (current versions, not counted again).
    fn osm(&self) -> String {
        let mut m = self.clone();
        let mut s = String::from("<osm version=\"0.6\">\n");
        for id in self.nodes.keys() {
            *m.versions.get_mut(&(0, *id)).unwrap() -= 1;
            s += &m.node_xml(*id);
        }
        for id in self.ways.keys() {
            *m.versions.get_mut(&(1, *id)).unwrap() -= 1;
            s += &m.way_xml(*id);
        }
        for id in self.rels.keys() {
            *m.versions.get_mut(&(2, *id)).unwrap() -= 1;
            s += &m.rel_xml(*id);
        }
        s + "</osm>\n"
    }
}

fn random_tags(r: &mut Rng) -> TagList {
    const KEYS: [&str; 8] = [
        "highway", "name", "building", "amenity", "note", "", "ref:é", "source",
    ];
    const VALS: [&str; 8] = [
        "yes",
        "residential",
        "a",
        "",
        "Zürich & <Bern>",
        "x\"y",
        "1",
        "café",
    ];
    let mut t: BTreeMap<String, String> = BTreeMap::new();
    let n = match r.below(10) {
        0..=3 => 0,
        4..=7 => 1,
        8 => 3,
        _ => 6,
    };
    for _ in 0..n {
        let k = KEYS[r.below(8) as usize].to_string();
        let v = match r.below(40) {
            0 => "long ".repeat(60 + r.below(3) as usize),
            1 => format!("v{}", r.below(1000)),
            _ => VALS[r.below(8) as usize].to_string(),
        };
        t.insert(k, v);
    }
    if r.chance(1) {
        t.insert("k".repeat(230), "x".into());
    }
    t.into_iter().collect()
}

fn random_pos(r: &mut Rng, near: bool) -> (i64, i64) {
    if near {
        return (
            470_000_000 + r.below(2_000_000) as i64,
            80_000_000 + r.below(3_000_000) as i64,
        );
    }
    match r.below(12) {
        0 => (900_000_000, 1_800_000_000),
        1 => (-900_000_000, -1_800_000_000),
        2 => (0, 0),
        3 => (-1, -1),
        4 => (
            r.below(1000) as i64 - 500,
            1_799_999_000 + r.below(1000) as i64,
        ),
        5 => (
            r.below(1000) as i64 - 500,
            -1_799_999_000 - r.below(1000) as i64,
        ),
        _ => (
            r.below(1_800_000_000) as i64 - 900_000_000,
            r.below(3_600_000_000) as i64 - 1_800_000_000,
        ),
    }
}

fn pick_key<V>(r: &mut Rng, m: &BTreeMap<u64, V>) -> Option<u64> {
    if m.is_empty() {
        return None;
    }
    let lo = *m.keys().next().unwrap();
    let hi = *m.keys().next_back().unwrap();
    let x = lo + r.below(hi - lo + 1);
    m.range(x..).next().map(|e| *e.0)
}

fn random_way_nodes(r: &mut Rng, m: &Model) -> Vec<u64> {
    let n = match r.below(20) {
        0 => 0,
        1 => 1,
        2 => 200,
        // more than a chunk holds
        3 if r.chance(10) => 12_000,
        _ => 2 + r.below(12),
    };
    let start = pick_key(r, &m.nodes).unwrap_or(1);
    let mut out = Vec::new();
    for i in 0..n {
        out.push(match r.below(40) {
            // a node far away, a node that never existed, a deleted node
            0 => pick_key(r, &m.nodes).unwrap_or(1),
            1 => 900_000_000 + r.below(50),
            2 if !m.dead_nodes.is_empty() => {
                m.dead_nodes[r.below(m.dead_nodes.len() as u64) as usize]
            }
            _ => start + i,
        });
    }
    if n > 2 && r.chance(30) {
        out.push(out[0]);
    }
    out
}

fn random_members(r: &mut Rng, m: &Model) -> Vec<(u8, u64, String)> {
    const ROLES: [&str; 4] = ["", "outer", "inner", "stop & go"];
    let n = match r.below(10) {
        0 => 0,
        1 => 60,
        2 if r.chance(10) => 5000,
        _ => 1 + r.below(8),
    };
    let mut out = Vec::new();
    for _ in 0..n {
        let role = ROLES[r.below(4) as usize].to_string();
        let e = match r.below(20) {
            0..=5 => (0, pick_key(r, &m.nodes).unwrap_or(1)),
            6..=15 => (1, pick_key(r, &m.ways).unwrap_or(1)),
            16 => (2, pick_key(r, &m.rels).unwrap_or(1)),
            17 => (0, 900_000_000 + r.below(50)),
            18 => (1, 900_000_000 + r.below(50)),
            _ => (2, 900_000_000 + r.below(50)),
        };
        out.push((e.0, e.1, role));
    }
    if n > 0 && r.chance(20) {
        out.push(out[0].clone());
    }
    out
}

/// Members and tags, for some relations those of an area.
fn random_relation(r: &mut Rng, m: &Model) -> (Vec<(u8, u64, String)>, TagList) {
    if r.chance(60) {
        return (random_members(r, m), random_tags(r));
    }
    let mut rings = BTreeSet::new();
    for _ in 0..20 {
        if let Some(id) = pick_key(r, &m.ways) {
            let nodes = &m.ways[&id].0;
            if nodes.len() > 3 && nodes.first() == nodes.last() {
                rings.insert(id);
            }
        }
    }
    (
        rings
            .into_iter()
            .take(3)
            .map(|id| (1, id, "outer".into()))
            .collect(),
        vec![("postal_code".into(), format!("{}", r.below(9)))],
    )
}

fn initial(r: &mut Rng, nodes: u64) -> Model {
    let mut m = Model::default();
    for id in 1..=nodes {
        let near = id % 20 != 0;
        // ids in spatial order, so that ways of neighbouring ids are small
        let pos = if near {
            (
                470_000_000 + (id / 150) as i64 * 13_000 + r.below(9000) as i64,
                80_000_000 + (id % 150) as i64 * 19_000 + r.below(9000) as i64,
            )
        } else {
            random_pos(r, false)
        };
        m.nodes.insert(id, (pos, random_tags(r)));
        m.version(0, id);
    }
    m.next_id = nodes + 1;
    for _ in 0..nodes / 8 {
        let id = m.next_id;
        m.next_id += 1;
        let w = (random_way_nodes(r, &m), random_tags(r));
        m.ways.insert(id, w);
        m.version(1, id);
    }
    for _ in 0..nodes / 60 {
        let id = m.next_id;
        m.next_id += 1;
        let rel = random_relation(r, &m);
        m.rels.insert(id, rel);
        m.version(2, id);
    }
    m
}

/// One random diff; the model is changed with it.
fn random_diff(r: &mut Rng, m: &mut Model, ops: usize) -> String {
    let mut s = String::from("<osmChange version=\"0.6\">\n");
    for _ in 0..ops {
        let op = r.below(100);
        match op {
            0..=29 => {
                // move a node a little, or far
                let Some(id) = pick_key(r, &m.nodes) else {
                    continue;
                };
                let n = m.nodes.get_mut(&id).unwrap();
                let (far, near) = (r.chance(10), r.chance(50));
                n.0 = if far {
                    random_pos(r, near)
                } else {
                    (
                        (n.0.0 + r.below(40_000) as i64 - 20_000).clamp(-900_000_000, 900_000_000),
                        (n.0.1 + r.below(40_000) as i64 - 20_000)
                            .clamp(-1_800_000_000, 1_800_000_000),
                    )
                };
                s += &format!("<modify>{}</modify>\n", m.node_xml(id));
            }
            30..=39 => {
                let Some(id) = pick_key(r, &m.nodes) else {
                    continue;
                };
                m.nodes.get_mut(&id).unwrap().1 = random_tags(r);
                s += &format!("<modify>{}</modify>\n", m.node_xml(id));
            }
            40..=49 => {
                let id = m.next_id;
                m.next_id += 1;
                let near = r.chance(85);
                m.nodes.insert(id, (random_pos(r, near), random_tags(r)));
                s += &format!("<create>{}</create>\n", m.node_xml(id));
            }
            50..=57 => {
                let Some(id) = pick_key(r, &m.nodes) else {
                    continue;
                };
                m.nodes.remove(&id);
                m.dead_nodes.push(id);
                let h = m.head(0, id);
                // deleted nodes come with or without a position
                s += &if r.chance(50) {
                    format!("<delete><node {h}/></delete>\n")
                } else {
                    format!("<delete><node {h} lat=\"0\" lon=\"0\"/></delete>\n")
                };
            }
            58..=62 => {
                // a deleted node comes back
                if m.dead_nodes.is_empty() {
                    continue;
                }
                let id = m
                    .dead_nodes
                    .swap_remove(r.below(m.dead_nodes.len() as u64) as usize);
                if m.nodes.contains_key(&id) {
                    continue;
                }
                let near = r.chance(85);
                m.nodes.insert(id, (random_pos(r, near), random_tags(r)));
                s += &format!("<modify>{}</modify>\n", m.node_xml(id));
            }
            63..=67 => {
                let id = m.next_id;
                m.next_id += 1;
                let w = (random_way_nodes(r, m), random_tags(r));
                m.ways.insert(id, w);
                s += &format!("<create>{}</create>\n", m.way_xml(id));
            }
            68..=75 => {
                let Some(id) = pick_key(r, &m.ways) else {
                    continue;
                };
                let nodes = random_way_nodes(r, m);
                m.ways.get_mut(&id).unwrap().0 = nodes;
                s += &format!("<modify>{}</modify>\n", m.way_xml(id));
            }
            76..=79 => {
                let Some(id) = pick_key(r, &m.ways) else {
                    continue;
                };
                m.ways.get_mut(&id).unwrap().1 = random_tags(r);
                s += &format!("<modify>{}</modify>\n", m.way_xml(id));
            }
            80..=83 => {
                let Some(id) = pick_key(r, &m.ways) else {
                    continue;
                };
                m.ways.remove(&id);
                let h = m.head(1, id);
                s += &format!("<delete><way {h}/></delete>\n");
            }
            84..=86 => {
                let id = m.next_id;
                m.next_id += 1;
                let rel = random_relation(r, m);
                m.rels.insert(id, rel);
                s += &format!("<create>{}</create>\n", m.rel_xml(id));
            }
            87..=91 => {
                let Some(id) = pick_key(r, &m.rels) else {
                    continue;
                };
                let rel = random_relation(r, m);
                m.rels.insert(id, rel);
                s += &format!("<modify>{}</modify>\n", m.rel_xml(id));
            }
            92..=93 => {
                let Some(id) = pick_key(r, &m.rels) else {
                    continue;
                };
                m.rels.remove(&id);
                let h = m.head(2, id);
                s += &format!("<delete><relation {h}/></delete>\n");
            }
            94..=96 => {
                // a deleted way id comes back as a new way
                let id = 1 + r.below(m.next_id);
                if m.ways.contains_key(&id) || m.nodes.contains_key(&id) && r.chance(50) {
                    continue;
                }
                let w = (random_way_nodes(r, m), random_tags(r));
                m.ways.insert(id, w);
                s += &format!("<modify>{}</modify>\n", m.way_xml(id));
            }
            _ => {
                // the same content again with a new version
                let Some(id) = pick_key(r, &m.ways) else {
                    continue;
                };
                s += &format!("<modify>{}</modify>\n", m.way_xml(id));
            }
        }
    }
    s + "</osmChange>\n"
}

/// What a database holds, decoded.
#[derive(Default, PartialEq)]
struct Dump {
    nodes: BTreeMap<u64, String>,
    ways: BTreeMap<u64, String>,
    rels: BTreeMap<u64, String>,
    meta: BTreeMap<(u8, u64), String>,
    ids: BTreeSet<(u8, u64, Cell)>,
    tags: BTreeSet<(u8, Vec<u8>, Cell, u64)>,
    members: BTreeSet<(u8, u64, u64)>,
    pending: BTreeSet<(u64, u64)>,
}

fn raw(env: &heed::Env, name: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let txn = env.read_txn().unwrap();
    let db: heed::Database<Bytes, Bytes> = env.open_database(&txn, Some(name)).unwrap().unwrap();
    db.iter(&txn)
        .unwrap()
        .map(|e| e.map(|(k, v)| (k.to_vec(), v.to_vec())).unwrap())
        .collect()
}

fn key_of(k: &[u8]) -> (Cell, u64) {
    assert_eq!(k.len(), 13, "chunk key");
    (
        Cell::from_bytes(&k[..5]),
        u64::from_be_bytes(k[5..].try_into().unwrap()),
    )
}

/// Read every table of the database at `path` (not open elsewhere in this
/// process) and check that the tables agree with each other.
fn dump(path: &Path, label: &str) -> Dump {
    let env = unsafe {
        heed::EnvOpenOptions::new()
            .map_size(1 << 36)
            .max_dbs(32)
            .open(path)
            .unwrap()
    };
    let mut d = Dump::default();
    let mut errors: Vec<String> = Vec::new();
    let mut err = |s: String| {
        if errors.len() < 40 {
            errors.push(s);
        }
    };
    let mut node_pos: BTreeMap<u64, Pt> = BTreeMap::new();
    let mut way_box: BTreeMap<u64, (Rect, bool)> = BTreeMap::new();
    let mut ways: Vec<Way> = Vec::new();
    let mut rels: Vec<Relation> = Vec::new();
    let mut from_data_ids: BTreeSet<(u8, u64, Cell)> = BTreeSet::new();
    let mut from_data_tags: BTreeSet<(u8, Vec<u8>, Cell, u64)> = BTreeSet::new();
    for (t, p) in ["n", "w", "r"].iter().enumerate() {
        let t = t as u8;
        let chunks = raw(&env, &format!("{p}_data"));
        for (i, (k, v)) in chunks.iter().enumerate() {
            let lo = key_of(k);
            let hi = chunks.get(i + 1).map(|c| key_of(&c.0));
            // (cell, id, tags, text)
            let elems: Vec<(Cell, u64, Tags, String)> = match t {
                0 => codec::decode_nodes(v, Pick::All, true)
                    .unwrap()
                    .into_iter()
                    .map(|n| {
                        node_pos.insert(n.id, n.pos);
                        (n.cell(), n.id, n.tags.clone(), format!("{n:?}"))
                    })
                    .collect(),
                1 => codec::decode_ways(v, Pick::All, true)
                    .unwrap()
                    .into_iter()
                    .map(|w| {
                        way_box.insert(w.id, (w.bbox, !w.missing));
                        ways.push(w.clone());
                        (w.cell(), w.id, w.tags.clone(), format!("{w:?}"))
                    })
                    .collect(),
                _ => codec::decode_relations(v, Pick::All, true)
                    .unwrap()
                    .into_iter()
                    .map(|r| {
                        rels.push(r.clone());
                        (r.cell(), r.id, r.tags.clone(), format!("{r:?}"))
                    })
                    .collect(),
            };
            if elems.is_empty() {
                err(format!("{label}: empty {p} chunk {lo:?}"));
            }
            let mut prev = None;
            for (cell, id, tags, text) in elems {
                let key = (cell, id);
                if key < lo || hi.is_some_and(|h| key >= h) || prev.is_some_and(|p| p >= key) {
                    err(format!(
                        "{label}: {p} {id} at {cell:?} out of place in chunk {lo:?}..{hi:?}"
                    ));
                }
                prev = Some(key);
                let m = match t {
                    0 => &mut d.nodes,
                    1 => &mut d.ways,
                    _ => &mut d.rels,
                };
                if m.insert(id, text).is_some() {
                    err(format!("{label}: {p} {id} stored twice"));
                }
                from_data_ids.insert((t, id, cell));
                for (tk, tv) in tags.iter() {
                    from_data_tags.insert((t, tag_prefix(tk, tv), cell, id));
                }
            }
        }
        let metas = raw(&env, &format!("{p}_meta"));
        for (i, (k, v)) in metas.iter().enumerate() {
            let lo = key_of(k);
            let hi = metas.get(i + 1).map(|c| key_of(&c.0));
            let recs = overpass::store::decode_meta_chunk(v).unwrap();
            if recs.is_empty() {
                err(format!("{label}: empty {p} meta chunk {lo:?}"));
            }
            let mut prev = None;
            for m in recs {
                let key = (m.cell, m.id);
                if key < lo || hi.is_some_and(|h| key >= h) || prev.is_some_and(|p| p >= key) {
                    err(format!(
                        "{label}: {p} meta {} out of place in chunk {lo:?}..{hi:?}",
                        m.id
                    ));
                }
                prev = Some(key);
                if !from_data_ids.contains(&(t, m.id, m.cell)) {
                    err(format!(
                        "{label}: {p} meta {} at {:?} without its element",
                        m.id, m.cell
                    ));
                }
                if d.meta.insert((t, m.id), format!("{:?}", m.meta)).is_some() {
                    err(format!("{label}: {p} meta {} stored twice", m.id));
                }
            }
        }
        for (k, v) in raw(&env, &format!("{p}_ids")) {
            let bucket = u64::from_be_bytes(k[..].try_into().unwrap());
            let entries = codec::decode_id_bucket(&v).unwrap();
            if entries.is_empty() {
                err(format!("{label}: empty {p} id bucket {bucket}"));
            }
            for (lo, cell) in entries {
                d.ids
                    .insert((t, bucket << codec::ID_BUCKET_BITS | lo as u64, cell));
            }
        }
        let entries = raw(&env, &format!("{p}_tags"));
        for (i, (k, v)) in entries.iter().enumerate() {
            let (prefix, base) = (&k[..k.len() - 5], Cell::from_bytes(&k[k.len() - 5..]));
            let next = entries
                .get(i + 1)
                .filter(|n| n.0.len() == k.len() && n.0[..k.len() - 5] == *prefix)
                .map(|n| Cell::from_bytes(&n.0[k.len() - 5..]));
            let groups = codec::decode_tag_entry(base, v).unwrap();
            if groups.is_empty() {
                err(format!(
                    "{label}: empty {p} tag entry {:?}",
                    String::from_utf8_lossy(k)
                ));
            }
            let mut prev = None;
            for (cell, ids) in groups {
                if cell < base
                    || next.is_some_and(|n| cell >= n)
                    || prev.is_some_and(|p| p >= cell)
                    || ids.is_empty()
                    || ids.windows(2).any(|w| w[0] >= w[1])
                {
                    err(format!(
                        "{label}: {p} tag entry {:?}: group {cell:?} {ids:?} out of place ({base:?}..{next:?})",
                        String::from_utf8_lossy(prefix)
                    ));
                }
                prev = Some(cell);
                for id in ids {
                    d.tags.insert((t, prefix.to_vec(), cell, id));
                }
            }
        }
    }
    for (k, v) in raw(&env, "relmembers") {
        let bucket = u64::from_be_bytes(k[1..].try_into().unwrap());
        let entries = codec::decode_member_bucket(&v).unwrap();
        if entries.is_empty() || entries.windows(2).any(|w| w[0] >= w[1]) {
            err(format!(
                "{label}: member bucket {}/{bucket} empty or not sorted",
                k[0]
            ));
        }
        for (lo, rel) in entries {
            d.members.insert((k[0], bucket << 8 | lo as u64, rel));
        }
    }
    for (k, _) in raw(&env, "pending") {
        d.pending.insert((
            u64::from_be_bytes(k[..8].try_into().unwrap()),
            u64::from_be_bytes(k[8..].try_into().unwrap()),
        ));
    }
    // the tables against the elements
    let report = |what: &str, a: Vec<String>, b: Vec<String>, err: &mut dyn FnMut(String)| {
        for x in a.iter().take(5) {
            err(format!("{label}: {what}: only in the index: {x}"));
        }
        for x in b.iter().take(5) {
            err(format!("{label}: {what}: missing in the index: {x}"));
        }
    };
    report(
        "id index",
        d.ids
            .difference(&from_data_ids)
            .map(|x| format!("{x:?}"))
            .collect(),
        from_data_ids
            .difference(&d.ids)
            .map(|x| format!("{x:?}"))
            .collect(),
        &mut err,
    );
    report(
        "tag index",
        d.tags
            .difference(&from_data_tags)
            .map(|x| format!("{:?} {:?} {}", String::from_utf8_lossy(&x.1), x.2, x.3))
            .collect(),
        from_data_tags
            .difference(&d.tags)
            .map(|x| format!("{:?} {:?} {}", String::from_utf8_lossy(&x.1), x.2, x.3))
            .collect(),
        &mut err,
    );
    let mut want_members = BTreeSet::new();
    for r in &rels {
        for m in &r.members {
            want_members.insert((m.mtype.code(), m.id, r.id));
        }
    }
    report(
        "relation members",
        d.members
            .difference(&want_members)
            .map(|x| format!("{x:?}"))
            .collect(),
        want_members
            .difference(&d.members)
            .map(|x| format!("{x:?}"))
            .collect(),
        &mut err,
    );
    let mut want_pending = BTreeSet::new();
    for w in &ways {
        let mut b = Rect::EMPTY;
        let mut missing = false;
        for n in &w.nodes {
            match node_pos.get(n) {
                Some(p) => b.extend(*p),
                None => {
                    missing = true;
                    want_pending.insert((*n, w.id));
                }
            }
        }
        if b != w.bbox || missing != w.missing {
            err(format!(
                "{label}: way {}: stored box {:?} missing={}, nodes give {b:?} missing={missing}",
                w.id, w.bbox, w.missing
            ));
        }
    }
    report(
        "pending",
        d.pending
            .difference(&want_pending)
            .map(|x| format!("{x:?}"))
            .collect(),
        want_pending
            .difference(&d.pending)
            .map(|x| format!("{x:?}"))
            .collect(),
        &mut err,
    );
    for r in &rels {
        let mut b = Rect::EMPTY;
        let mut spatial = false;
        for m in &r.members {
            match m.mtype {
                ElemType::Node => {
                    if let Some(p) = node_pos.get(&m.id) {
                        b.extend(*p);
                        spatial = true;
                    }
                }
                ElemType::Way => {
                    if let Some((wb, complete)) = way_box.get(&m.id) {
                        b.union(wb);
                        spatial |= *complete && !wb.is_empty();
                    }
                }
                _ => {}
            }
        }
        if b != r.bbox || spatial != r.spatial {
            err(format!(
                "{label}: relation {}: stored box {:?} spatial={}, members give {b:?} spatial={spatial}",
                r.id, r.bbox, r.spatial
            ));
        }
        if r.cell() != anchor_cell(&b) {
            err(format!("{label}: relation {}: cell", r.id));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    d
}

fn compare<K: Ord + std::fmt::Debug, V: PartialEq + std::fmt::Debug>(
    what: &str,
    a: &BTreeMap<K, V>,
    b: &BTreeMap<K, V>,
    out: &mut Vec<String>,
) {
    let mut n = 0;
    for (k, v) in a {
        if b.get(k) != Some(v) && n < 5 {
            n += 1;
            out.push(format!(
                "{what} {k:?}:\n  one: {v:?}\n  other: {:?}",
                b.get(k)
            ));
        }
    }
    for k in b.keys().filter(|k| !a.contains_key(k)).take(5) {
        out.push(format!("{what} {k:?}: only in the other"));
    }
}

fn compare_sets<K: Ord + std::fmt::Debug>(
    what: &str,
    a: &BTreeSet<K>,
    b: &BTreeSet<K>,
    out: &mut Vec<String>,
) {
    for k in a.difference(b).take(5) {
        out.push(format!("{what} {k:?}: only in one"));
    }
    for k in b.difference(a).take(5) {
        out.push(format!("{what} {k:?}: only in the other"));
    }
}

fn same(a: &Dump, b: &Dump, what: &str) {
    let mut out = Vec::new();
    compare("node", &a.nodes, &b.nodes, &mut out);
    compare("way", &a.ways, &b.ways, &mut out);
    compare("relation", &a.rels, &b.rels, &mut out);
    compare("meta", &a.meta, &b.meta, &mut out);
    compare_sets("id index", &a.ids, &b.ids, &mut out);
    compare_sets("tag index", &a.tags, &b.tags, &mut out);
    compare_sets("member", &a.members, &b.members, &mut out);
    compare_sets("pending", &a.pending, &b.pending, &mut out);
    assert!(out.is_empty(), "{what}:\n{}", out.join("\n"));
}

/// The sorted lines of the area tables in `dbdump`.
fn stored_areas(db: &Db) -> Vec<String> {
    let mut lines = Vec::new();
    db.dump_lines(&mut |l| {
        if l.starts_with("a ") {
            lines.push(l)
        }
    })
    .unwrap();
    lines.sort_unstable();
    lines
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fuzz-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(seed: u64, nodes: u64, rounds: usize, ops: usize) {
    let mut r = Rng(seed);
    let d = dir(&format!("{seed}"));
    let mut m = initial(&mut r, nodes);
    let f = d.join("start.osm");
    std::fs::write(&f, m.osm()).unwrap();
    // incremental: bulk import of the start, then the diffs, up to three in a transaction
    {
        let db = Db::open(&d.join("inc")).unwrap();
        import_file(&db, &f, &mut ImportReport::default()).unwrap();
        areas::make_areas(&db).unwrap();
        let mut round = 0;
        while round < rounds {
            let mut t = db.write().unwrap();
            let mut rep = ImportReport::default();
            for _ in 0..1 + r.below(3) {
                let n = 1 + r.below(ops as u64) as usize;
                let diff = random_diff(&mut r, &mut m, n);
                apply_reader(&mut t, BufReader::new(diff.as_bytes()), &mut rep).unwrap();
                assert!(rep.skipped.is_empty(), "{:?}", rep.skipped);
                round += 1;
            }
            areas::update(&mut t, &rep.touched_relations).unwrap();
            t.commit().unwrap();
        }
    }
    {
        let db = Db::open(&d.join("inc")).unwrap();
        let with_diffs = stored_areas(&db);
        areas::make_areas(&db).unwrap();
        // hardly any way is complete in a database that starts empty
        let n = with_diffs
            .iter()
            .filter(|l| l.starts_with("a data "))
            .count();
        assert!(nodes == 0 || n > 10, "{n} areas");
        assert!(
            with_diffs == stored_areas(&db),
            "seed {seed}: areas after {rounds} diffs and after a full build"
        );
    }
    let inc = dump(&d.join("inc"), "incremental");
    // the final state: bulk import, and applied as changes to an empty database
    let f = d.join("end.osm");
    std::fs::write(&f, m.osm()).unwrap();
    {
        let db = Db::open(&d.join("bulk")).unwrap();
        import_file(&db, &f, &mut ImportReport::default()).unwrap();
        let db = Db::open(&d.join("applied")).unwrap();
        update_files(
            &db,
            std::slice::from_ref(&f),
            None,
            &mut ImportReport::default(),
        )
        .unwrap();
    }
    let bulk = dump(&d.join("bulk"), "bulk");
    let applied = dump(&d.join("applied"), "applied");
    assert_eq!(bulk.nodes.len(), m.nodes.len());
    assert_eq!(bulk.ways.len(), m.ways.len());
    assert_eq!(bulk.rels.len(), m.rels.len());
    same(
        &bulk,
        &applied,
        &format!("seed {seed}: bulk import and the same file applied as changes"),
    );
    same(
        &applied,
        &inc,
        &format!("seed {seed}: final state and the database after {rounds} diffs"),
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "run on its own: cargo test --release --test store_fuzz -- --ignored"]
fn diffs_give_the_database_of_the_final_state() {
    for seed in [1, 2, 3] {
        run(0x9E37_79B9_7F4A_7C15 ^ seed, 20_000, 30, 1500);
    }
}

#[test]
#[ignore = "run on its own: cargo test --release --test store_fuzz -- --ignored"]
fn many_small_diffs() {
    run(77, 3000, 300, 40);
}

#[test]
#[ignore = "run on its own: cargo test --release --test store_fuzz -- --ignored"]
fn diffs_into_an_empty_database() {
    run(5, 0, 60, 300);
}

//! Building DB areas, equivalent to running the C++ rules script
//! `rules/areas.osm3s` with `osm3s_query --rules` (docs/spec/areas.md §3).

use crate::exec::areageom::{self, Blocks, IC};
use crate::exec::fetch::{Fetch, required_keys};
use crate::exec::filter::TagFilter;
use crate::geo::{Cell, Pt, Rect, cpp_calc_index, cpp_index_order};
use crate::model::*;
use crate::bulk::{Append, Appender, Records as Sorted};
use crate::sorter::Sorter;
use crate::store::codec::{self, Pick, TagTest};
use crate::store::{Db, Kind, Raw, Snapshot, Table};
use anyhow::Result;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::sync::Mutex;

#[derive(Default, Debug)]
pub struct AreaReport {
    pub candidates: usize,
    pub created: usize,
    /// Candidates that did not give an area this time (an open ring while a
    /// border is being edited) and keep the area of the last build, as C++
    /// does. Counted in `created` too.
    pub kept: usize,
    pub remarks: Vec<String>,
}

/// The relation selections of `rules/areas.osm3s`.
fn rules() -> Vec<Vec<TagFilter>> {
    let has = |k: &str| TagFilter::HasKey(k.into());
    let eq = |k: &str, v: &str| TagFilter::Eq(k.into(), v.into());
    vec![
        vec![eq("type", "multipolygon"), has("name")],
        vec![eq("type", "boundary"), has("name")],
        vec![has("admin_level"), has("name")],
        vec![has("postal_code")],
        vec![has("addr:postcode")],
    ]
}

fn ic(p: crate::geo::Pt) -> IC {
    (p.y, p.ilon())
}

/// Bounding rectangle of the used block tiles.
fn tiles_rect(used: &[u32]) -> Rect {
    let mut r = Rect::EMPTY;
    for &t in used {
        let (s, w) = areageom::tile_sw(t);
        let p0 = crate::geo::Pt::from_ilat_ilon(s, w);
        r.extend(p0);
        r.extend(crate::geo::Pt { y: p0.y.saturating_add(0xfffff), x: p0.x.saturating_add(0xfffff) });
    }
    r
}

/// Most candidate relations whose areas are computed before they go to the
/// sorters; they are read from short-lived snapshots (`build_group`), so that
/// a long run does not pin old pages that concurrent updates have freed.
const GROUP: usize = 4000;

/// Most member ways of the candidates of a group, unless it is one
/// candidate. A group holds its ways, their node positions and geometries
/// and the records that wait for the sorters at once, and that memory is not
/// part of the budget of the sorters; the first candidates in index order
/// are the largest relations (countries and states), which would come 4000
/// at once. A chunk that two groups need is read by both: on Germany, groups
/// of 16000, 32000 and 64000 ways took 4.9, 4.2 and 3.8 s, with the anon
/// peak of the process at 0.66-0.94 GB (0.46-0.49 GB when every part read
/// its own ways and nodes, in 7.3 s).
const GROUP_WAYS: usize = 32_000;

/// Compute all areas from the current data and replace the stored ones
/// (areas whose relation is deleted or no longer qualifies disappear; a
/// relation that qualifies but does not give an area keeps its stored one). The computation
/// reads short-lived snapshots; the results go through external sorters
/// and are written in one short transaction at the end.
pub fn make_areas(db: &Db) -> Result<AreaReport> {
    let tmp = crate::bulk::default_tmp(db.path()).with_file_name("areas-tmp");
    make_areas_with(db, &tmp, 256 << 20)
}

pub fn make_areas_with(db: &Db, tmp: &std::path::Path, memory: usize) -> Result<AreaReport> {
    let mut report = AreaReport::default();
    std::fs::create_dir_all(tmp)?;
    let mut data = Sorter::new(tmp, "area-data", memory * 4 / 10);
    let mut ids_s = Sorter::new(tmp, "area-ids", memory / 10);
    let mut tags = Sorter::new(tmp, "area-tags", memory / 10);
    let mut blocks_s = Sorter::new(tmp, "area-blocks", memory * 4 / 10);
    // The candidates are independent of each other: a group is computed on a
    // pool of its own, as large as the pool of a query (`--threads`; the
    // server answers queries meanwhile), and the results go to the sorters
    // in candidate order. One thread: a group is computed on this thread.
    // Each phase of a group (relations, ways, node positions, geometry) is
    // spread over the pool, so that every chunk is read once per group and
    // not once per part of it.
    let threads = crate::exec::threads();
    let pool = if threads > 1 { rayon::ThreadPoolBuilder::new().num_threads(threads).build().ok() } else { None };
    let threads = if pool.is_some() { threads } else { 1 };
    let on_pool = |f: &(dyn Fn() -> Result<Vec<Built>> + Sync)| match &pool {
        Some(pool) => pool.install(f),
        None => f(),
    };
    let (base, order) = match &pool {
        Some(pool) => pool.install(|| consistent(threads, |n| candidates(db, n))),
        None => consistent(1, |n| candidates(db, n)),
    }?;
    report.candidates = order.len();
    for group in runs(&order, GROUP, GROUP_WAYS) {
        let built = on_pool(&|| consistent(threads, |n| build_group(db, group, n)))?;
        for b in built {
            report.remarks.extend(b.remarks);
            let Some(r) = b.recs else { continue };
            report.kept += b.kept as usize;
            report.created += 1;
            data.push(&crate::store::chunk_key(r.cell, r.id), &r.data)?;
            ids_s.push(&r.id.to_be_bytes(), &r.cell.to_bytes())?;
            for t in &r.tags {
                tags.push(t, &[])?;
            }
            for (k, v) in &r.blocks {
                blocks_s.push(k, v)?;
            }
        }
    }
    drop(pool);
    let mut txn = db.write()?;
    for t in [Raw::Chunks(Table::Data(Kind::Area)), Raw::Chunks(Table::Meta(Kind::Area)), Raw::Ids(Kind::Area), Raw::Tags(Kind::Area), Raw::AreaBlocks] {
        txn.clear(t)?;
    }
    // One transaction: with a commit in between, queries would read area
    // tables that are empty or half written.
    let mut app = Appender::one_transaction(txn);
    write_tables(&mut app, &mut ids_s.finish()?, &mut data.finish()?, &mut tags.finish()?, &mut blocks_s.finish()?)?;
    app.txn().set_info("area_base", &base)?;
    app.commit()?;
    let _ = std::fs::remove_dir(tmp);
    Ok(report)
}

/// Append the area tables from records sorted by key (ids, data, tags,
/// blocks) to empty tables.
fn write_tables(app: &mut impl Append, ids: &mut impl Sorted, data: &mut impl Sorted, tags: &mut impl Sorted, blocks: &mut impl Sorted) -> Result<()> {
    crate::bulk::write_ids(app, Kind::Area, ids)?;
    crate::bulk::write_chunks(app, Table::Data(Kind::Area), data, crate::bulk::area_from)?;
    crate::bulk::write_tags(app, Raw::Tags(Kind::Area), tags)?;
    while let Some((k, v)) = blocks.next()? {
        app.append(Raw::AreaBlocks, k, v)?;
    }
    Ok(())
}

/// Whether a relation with these tags is a candidate of the rules.
pub fn is_candidate(tags: &Tags) -> bool {
    rules().iter().any(|rule| rule.iter().all(|t| t.matches(tags)))
}

/// The keys of which a candidate has at least one (a cheap test before
/// `is_candidate`).
pub const CANDIDATE_KEYS: [&str; 4] = ["type", "admin_level", "postal_code", "addr:postcode"];

/// A member way of candidate relations as `build` reads it: its C++ index,
/// its first and last node (None: fewer than two nodes) and its geometry
/// (None: a node is missing).
pub struct AreaWay {
    pub id: Id,
    pub idx: u32,
    pub ends: Option<(Id, Id)>,
    pub geom: Option<Vec<IC>>,
}

impl AreaWay {
    /// The way `id` with index `idx`, nodes `nodes` and their positions.
    pub fn new(id: Id, idx: u32, nodes: &[Id], pos: impl Iterator<Item = Option<Pt>>) -> AreaWay {
        let ends = (nodes.len() >= 2).then(|| (nodes[0], nodes[nodes.len() - 1]));
        AreaWay { id, idx, ends, geom: pos.map(|p| p.map(ic)).collect() }
    }
}

/// The area tables built from data in memory: records sorted by key.
#[derive(Default)]
pub struct AreaTables {
    pub report: AreaReport,
    ids: Vec<(Vec<u8>, Vec<u8>)>,
    data: Vec<(Vec<u8>, Vec<u8>)>,
    tags: Vec<(Vec<u8>, Vec<u8>)>,
    blocks: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Records of a list sorted by key, as `Records`.
struct ListRecs<'a>(std::slice::Iter<'a, (Vec<u8>, Vec<u8>)>);

impl Sorted for ListRecs<'_> {
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        Ok(self.0.next().map(|(k, v)| (&k[..], &v[..])))
    }
}

/// The areas of the candidate relations `rels` (any order) from their member
/// ways `ways` (any order, each once), as `make_areas` builds them in a
/// database without stored areas; on the current rayon pool. The in-memory
/// import uses it with the data it holds.
pub fn build_tables(rels: Vec<Relation>, mut ways: Vec<AreaWay>) -> AreaTables {
    ways.par_sort_unstable_by_key(|w| w.id);
    let built: Vec<Built> = rels
        .par_iter()
        .with_max_len(1)
        .map(|rel| {
            let mut b = Built::default();
            if let Some((area, blocks)) = build(rel, &ways, &mut b.remarks) {
                b.recs = Some(records(&area, &blocks));
            }
            b
        })
        .collect();
    drop(ways);
    let mut t = AreaTables::default();
    t.report.candidates = rels.len();
    for b in built {
        t.report.remarks.extend(b.remarks);
        let Some(r) = b.recs else { continue };
        t.report.created += 1;
        t.data.push((crate::store::chunk_key(r.cell, r.id).to_vec(), r.data));
        t.ids.push((r.id.to_be_bytes().to_vec(), r.cell.to_bytes().to_vec()));
        t.tags.extend(r.tags.into_iter().map(|k| (k, Vec::new())));
        t.blocks.extend(r.blocks);
    }
    for l in [&mut t.ids, &mut t.data, &mut t.tags, &mut t.blocks] {
        l.par_sort_unstable();
    }
    t
}

impl AreaTables {
    /// Append the tables to the empty area tables (directly, or through
    /// the queue to the writing thread of an import).
    pub fn write(&self, app: &mut impl Append) -> Result<()> {
        write_tables(app, &mut ListRecs(self.ids.iter()), &mut ListRecs(self.data.iter()), &mut ListRecs(self.tags.iter()), &mut ListRecs(self.blocks.iter()))
    }
}

/// A candidate relation: its place in the C++ order (index order), its id
/// and the number of its member ways.
type Candidate = (u64, Id, usize);

/// Most candidates of a part, the unit in which a group builds its areas
/// once the ways and nodes are read.
const PART: usize = 32;

/// Most member ways of the candidates of a part, unless it is one candidate:
/// the work for a candidate grows with them, and a group waits for its
/// longest part.
const PART_WAYS: usize = 512;

/// `cands` cut into runs of at most `max` candidates with at most `max_ways`
/// member ways; a candidate with more is a run of its own.
fn runs(cands: &[Candidate], max: usize, max_ways: usize) -> Vec<&[Candidate]> {
    let mut out = Vec::new();
    let (mut start, mut ways) = (0, 0);
    for (i, c) in cands.iter().enumerate() {
        if i > start && (i - start >= max || ways + c.2 > max_ways) {
            out.push(&cands[start..i]);
            (start, ways) = (i, 0);
        }
        ways += c.2;
    }
    if start < cands.len() {
        out.push(&cands[start..]);
    }
    out
}

/// What one candidate gives: its remarks and the records of its area.
#[derive(Default)]
struct Built {
    remarks: Vec<String>,
    /// The area is the stored one of the last build.
    kept: bool,
    recs: Option<Records>,
}

/// The records of an area for the sorters of the area tables.
struct Records {
    id: Id,
    cell: crate::geo::Cell,
    data: Vec<u8>,
    tags: Vec<Vec<u8>>,
    /// Key and value per block tile.
    blocks: Vec<(Vec<u8>, Vec<u8>)>,
}

fn records(area: &Area, blocks: &Blocks) -> Records {
    let cell = area.cell();
    let tags = area.tags.iter().map(|(k, v)| crate::bulk::tag_record(k, v, cell, area.id)).collect();
    let blocks = blocks
        .iter()
        .map(|(tile, bs)| {
            let mut k = tile.to_be_bytes().to_vec();
            k.extend_from_slice(&(area.id as u32).to_be_bytes());
            (k, codec::encode_area_blocks(bs))
        })
        .collect();
    Records { id: area.id, cell, data: crate::bulk::area_record(area), tags, blocks }
}

/// A commit came in while a group was read on several snapshots.
#[derive(Debug)]
struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the database changed while a group of areas was read")
    }
}

impl std::error::Error for Changed {}

/// Read snapshots for the threads of the pool that see the same data as
/// the main snapshot of a group (the same number of commits, as
/// `Snapshot::sibling` checks); opened as the threads ask for them and kept
/// until the group is done. A transaction is used by one thread at a time.
struct Readers<'e> {
    db: &'e Db,
    commits: Option<String>,
    spare: Mutex<Vec<Snapshot<'e>>>,
    /// Pieces of work run on the pool; else all of it on the main snapshot.
    par: bool,
    threads: usize,
}

impl<'e> Readers<'e> {
    fn new(db: &'e Db, main: &Snapshot<'e>, threads: usize) -> Result<Readers<'e>> {
        Ok(Readers { db, commits: main.info("commits")?, spare: Mutex::new(Vec::new()), par: threads > 1, threads })
    }

    /// `work` over `items` in pieces of about `piece`, on the pool, each on
    /// a snapshot of its own; or at once on `main`.
    fn each<T: Sync, U: Send>(&self, main: &Snapshot<'e>, items: &[T], piece: usize, work: impl Fn(&Snapshot<'e>, &[T]) -> Result<Vec<U>> + Sync) -> Result<Vec<U>> {
        Ok(concat(self.pieces(main, items, piece, work)?))
    }

    /// `each` with the results of the pieces apart, so that the caller can
    /// free the input before it joins them.
    fn pieces<T: Sync, U: Send>(&self, main: &Snapshot<'e>, items: &[T], piece: usize, work: impl Fn(&Snapshot<'e>, &[T]) -> Result<Vec<U>> + Sync) -> Result<Vec<Vec<U>>> {
        if !self.par || items.len() <= piece {
            return Ok(vec![work(main, items)?]);
        }
        items
            .par_chunks(piece)
            .map(|c| {
                let next = self.spare.lock().unwrap_or_else(|e| e.into_inner()).pop();
                let snap = match next {
                    Some(s) => s,
                    None => {
                        let s = self.db.snapshot()?;
                        if s.info("commits")? != self.commits {
                            return Err(Changed.into());
                        }
                        s
                    }
                };
                let r = work(&snap, c);
                self.spare.lock().unwrap_or_else(|e| e.into_inner()).push(snap);
                r
            })
            .collect()
    }

    /// A piece size for `n` items: a few pieces per thread, not tiny ones.
    fn piece(&self, n: usize) -> usize {
        n.div_ceil(self.threads * 4).max(1024)
    }

    /// The elements of `kind` with the given ids (sorted, unique) as `decode`
    /// gives them from a chunk and the ids wanted of it. The cells are looked
    /// up in slices of ids, and the chunks in slices of (cell, id): a chunk
    /// is read once, or twice where a slice ends in it. The results come in
    /// pieces (`concat` joins them); each list is freed before the next one
    /// is joined, which matters for the millions of nodes of a group.
    fn read<T: Send>(&self, main: &Snapshot<'e>, kind: Kind, ids: Vec<Id>, decode: impl Fn(&[u8], &[Id]) -> Result<Vec<T>> + Sync) -> Result<Vec<Vec<T>>> {
        let cells = self.pieces(main, &ids, self.piece(ids.len()), |s, ids| Ok(s.cells_of(kind, ids)?.into_iter().map(|(id, c)| (c, id)).collect()))?;
        drop(ids);
        let mut pairs: Vec<(Cell, Id)> = concat(cells);
        if self.par {
            pairs.par_sort_unstable();
        } else {
            pairs.sort_unstable();
        }
        self.pieces(main, &pairs, self.piece(pairs.len()), |s, pairs| {
            let mut out = Vec::new();
            for (v, want) in s.chunks_at(kind, pairs.to_vec())? {
                out.extend(decode(v, &want)?);
            }
            Ok(out)
        })
    }
}

/// The lists of `parts` in one, each freed as soon as it is copied.
fn concat<T>(parts: Vec<Vec<T>>) -> Vec<T> {
    let mut out = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    for p in parts {
        out.extend(p);
    }
    out
}

/// `f` on `threads` threads of the current pool; once more when an update
/// came in while it read on several snapshots (`Changed`), then on this
/// thread alone, on one snapshot.
fn consistent<T>(threads: usize, f: impl Fn(usize) -> Result<T>) -> Result<T> {
    if threads > 1 {
        for _ in 0..2 {
            match f(threads) {
                Err(e) if e.is::<Changed>() => {}
                r => return r,
            }
        }
    }
    f(1)
}

/// The id of `osm_base` and the candidate relations in C++ order (index
/// order, then id), each with the number of its member ways.
fn candidates(db: &Db, threads: usize) -> Result<(String, Vec<Candidate>)> {
    let snap = db.snapshot()?;
    let readers = Readers::new(db, &snap, threads)?;
    let f = Fetch::new(&snap);
    // Per id: the place in the order and the number of member ways. The
    // relations that fail a rule are not decoded whole (most multipolygons
    // have no name).
    let mut found: FxHashMap<Id, (u64, usize)> = FxHashMap::default();
    let any = |_: &[u8]| true;
    for rule in rules() {
        let mut pairs = f.tag_candidates(Kind::Relation, &rule[0], None)?;
        pairs.sort_unstable();
        let keep = |tags: &Tags| rule.iter().all(|t| t.matches(tags));
        let keys = required_keys(rule.iter());
        let test = TagTest { chunk: &any, keep: &keep, keys: &keys, key_tests: &[], refs: None };
        let rels = readers.each(&snap, &pairs, readers.piece(pairs.len()), |s, pairs| {
            let mut out = Vec::new();
            for (v, want) in s.chunks_at(Kind::Relation, pairs.to_vec())? {
                out.extend(codec::decode_relations_where(v, Pick::Ids(&want), test)?.into_iter().map(|r| {
                    let (a, b) = cpp_index_order(r.idx);
                    (r.id, ((a as u64) << 32 | b as u64, r.members.iter().filter(|m| m.mtype == ElemType::Way).count()))
                }));
            }
            Ok(out)
        })?;
        found.extend(rels);
    }
    let mut order: Vec<Candidate> = found.into_iter().map(|(id, (at, ways))| (at, id, ways)).collect();
    order.sort_unstable();
    Ok((snap.info("osm_base")?.unwrap_or_default(), order))
}

/// Node positions by id: sorted, with the place of the first node of every
/// block of 2^POS_BLOCK ids, so that a lookup searches a few nodes. Blocks
/// are larger where the ids are spread far (ids go up to 2^63), so that
/// there are not more blocks than nodes.
struct Positions {
    nodes: Vec<(Id, Pt)>,
    /// Block size: 2^shift ids.
    shift: u32,
    /// The first block.
    base: u64,
    /// Per block from `base`, the place of its first node; one more at the end.
    start: Vec<u32>,
}

const POS_BLOCK: u32 = 16;

impl Positions {
    fn new(mut nodes: Vec<(Id, Pt)>, par: bool) -> Positions {
        if par {
            nodes.par_sort_unstable_by_key(|n| n.0);
        } else {
            nodes.sort_unstable_by_key(|n| n.0);
        }
        let (first, last) = (nodes.first().map_or(0, |n| n.0), nodes.last().map_or(0, |n| n.0));
        let mut shift = POS_BLOCK;
        while shift < 63 && ((last - first) >> shift) as usize > nodes.len() {
            shift += 1;
        }
        let (base, last) = (first >> shift, last >> shift);
        let mut start = Vec::with_capacity((last - base + 2) as usize);
        let mut i = 0;
        for b in base..=last + 1 {
            while i < nodes.len() && nodes[i].0 >> shift < b {
                i += 1;
            }
            start.push(i as u32);
        }
        Positions { nodes, shift, base, start }
    }

    fn get(&self, id: Id) -> Option<Pt> {
        let b = ((id >> self.shift).checked_sub(self.base)?) as usize;
        let (from, to) = (*self.start.get(b)? as usize, *self.start.get(b + 1)? as usize);
        let s = &self.nodes[from..to];
        s.binary_search_by_key(&id, |n| n.0).ok().map(|i| s[i].1)
    }
}

/// The areas of the candidates `group`, in their order, from one view of the
/// data: on `threads` threads of the current pool with sibling snapshots, or
/// on one snapshot on this thread.
fn build_group(db: &Db, group: &[Candidate], threads: usize) -> Result<Vec<Built>> {
    let snap = db.snapshot()?;
    let readers = Readers::new(db, &snap, threads)?;
    let mut ids: Vec<Id> = group.iter().map(|c| c.1).collect();
    ids.sort_unstable();
    let rels = concat(readers.read(&snap, Kind::Relation, ids, |v, want| codec::decode_relations(v, Pick::Ids(want), true))?);
    let mut way_ids: Vec<Id> = rels.iter().flat_map(|r| r.members.iter().filter(|m| m.mtype == ElemType::Way).map(|m| m.id)).collect();
    way_ids.sort_unstable();
    way_ids.dedup();
    let mut ways = concat(readers.read(&snap, Kind::Way, way_ids, |v, want| codec::decode_ways(v, Pick::Ids(want), false))?);
    ways.sort_unstable_by_key(|w| w.id);
    ways.dedup_by_key(|w| w.id);
    let mut node_ids: Vec<Id> = ways.iter().flat_map(|w| w.nodes.iter().copied()).collect();
    if readers.par {
        node_ids.par_sort_unstable();
    } else {
        node_ids.sort_unstable();
    }
    node_ids.dedup();
    let found = concat(readers.read(&snap, Kind::Node, node_ids, codec::decode_node_positions)?);
    let pos = Positions::new(found, readers.par);
    // The geometry of every way once (a border is a member of several
    // candidates); None when a node is missing.
    let area_way = |w: &Way| AreaWay::new(w.id, w.idx, &w.nodes, w.nodes.iter().map(|n| pos.get(*n)));
    let ways: Vec<AreaWay> = if readers.par { ways.par_iter().map(area_way).collect() } else { ways.iter().map(area_way).collect() };
    drop(pos);
    let mut by_id: FxHashMap<Id, Relation> = rels.into_iter().map(|r| (r.id, r)).collect();
    // Per candidate in order: its relation (None: deleted since the
    // candidates were collected).
    let rels: Vec<Option<Relation>> = group.iter().map(|c| by_id.remove(&c.1)).collect();
    let build_one = |rel: &Option<Relation>| -> (Built, bool) {
        let mut b = Built::default();
        let Some(rel) = rel else { return (b, false) };
        match build(rel, &ways, &mut b.remarks) {
            Some((area, blocks)) => {
                b.recs = Some(records(&area, &blocks));
                (b, false)
            }
            None => (b, true),
        }
    };
    let mut built: Vec<(Built, bool)> = if readers.par {
        let mut parts = Vec::new();
        let mut at = 0;
        for p in runs(group, PART, PART_WAYS) {
            parts.push(&rels[at..at + p.len()]);
            at += p.len();
        }
        parts.par_iter().with_max_len(1).flat_map_iter(|p| p.iter().map(build_one).collect::<Vec<_>>()).collect()
    } else {
        rels.iter().map(build_one).collect()
    };
    let f = Fetch::new(&snap);
    let mut out = Vec::with_capacity(built.len());
    for (c, (mut b, failed)) in group.iter().zip(built.drain(..)) {
        if failed {
            if let Some((area, blocks)) = stored_area(&snap, &f, c.1)? {
                b.kept = true;
                b.recs = Some(records(&area, &blocks));
            }
        }
        out.push(b);
    }
    Ok(out)
}

/// The stored area of relation `rel_id` with its blocks. C++ replaces the area
/// of a relation only when `make-area` succeeds: a relation whose rings are
/// open at the time of the run keeps the area of the run before (2026-11-25:
/// China and India lost theirs for a day while their common border was being
/// edited during the build).
fn stored_area(snap: &crate::store::Snapshot, f: &Fetch, rel_id: Id) -> Result<Option<(Area, Blocks)>> {
    let id = (rel_id as u32).wrapping_add(3_600_000_000) as Id;
    let Some(area) = f.by_ids::<Area>(&[id])?.into_iter().next() else { return Ok(None) };
    let mut blocks = Blocks::new();
    for &tile in &area.used {
        if let Some(b) = snap.area_blocks(tile, id as u32)? {
            blocks.insert(tile, b);
        }
    }
    Ok(Some((area, blocks)))
}

/// The area of one candidate relation (C++ `make-area` of the rules), from
/// the ways of its group (sorted by id; a way without geometry, as a node is
/// missing, is left out of the rings).
fn build(rel: &Relation, ways: &[AreaWay], remarks: &mut Vec<String>) -> Option<(Area, Blocks)> {
    let mut way_ids: Vec<Id> = rel.members.iter().filter(|m| m.mtype == ElemType::Way).map(|m| m.id).collect();
    way_ids.sort_unstable();
    way_ids.dedup();
    // places in `ways` of the member ways found
    let mut found: Vec<usize> = way_ids.iter().filter_map(|id| ways.binary_search_by_key(id, |w| w.id).ok()).collect();
    // Parity check over all member ways (C++ check_node_parity).
    let mut odd: std::collections::BTreeSet<Id> = std::collections::BTreeSet::new();
    for w in found.iter().map(|&i| &ways[i]) {
        let Some((first, last)) = w.ends else { continue };
        for n in [first, last] {
            if !odd.remove(&n) {
                odd.insert(n);
            }
        }
    }
    let id = (rel.id as u32).wrapping_add(3_600_000_000) as Id;
    if let Some(n) = odd.iter().next() {
        remarks.push(format!("make-area: Node {n} is contained in an odd number of ways."));
        return None;
    }
    found.sort_by_key(|&i| (cpp_index_order(ways[i].idx), ways[i].id));
    let rings: Vec<Vec<IC>> = found.iter().filter_map(|&i| ways[i].geom.clone()).collect();
    let blocks = areageom::build_area(&rings)?;
    let used: Vec<u32> = blocks.keys().copied().collect();
    let idx = cpp_calc_index(&used);
    if idx == 0 {
        return None;
    }
    let bbox = tiles_rect(&used);
    Some((Area { id, tags: rel.tags.clone(), used, idx, bbox }, blocks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::codec::Pick;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Areas stored, and blocks found for the tiles they list.
    fn stored(db: &Db) -> (usize, usize) {
        let snap = db.snapshot().unwrap();
        let (mut areas, mut blocks) = (0, 0);
        for v in snap.all_chunks(Kind::Area).unwrap() {
            for a in codec::decode_areas(v, Pick::All).unwrap() {
                areas += 1;
                blocks += a.used.iter().filter(|t| snap.area_blocks(**t, a.id as u32).unwrap().is_some()).count();
            }
        }
        (areas, blocks)
    }

    /// Runs hold every candidate once, in order and within both limits; a
    /// candidate over the limit of ways is alone.
    #[test]
    fn runs_keep_order_and_limits() {
        let c: Vec<Candidate> = [3, 1, 9, 2, 2, 2, 0, 20, 1].iter().enumerate().map(|(i, w)| (i as u64, i as Id, *w)).collect();
        let r = runs(&c, 3, 6);
        assert_eq!(r.concat(), c);
        let ways: Vec<Vec<usize>> = r.iter().map(|p| p.iter().map(|c| c.2).collect()).collect();
        assert_eq!(ways, vec![vec![3, 1], vec![9], vec![2, 2, 2], vec![0], vec![20], vec![1]]);
        assert!(runs(&[], 3, 6).is_empty());
    }

    /// Positions find every node and no other id, also with ids spread up
    /// to 2^63 (the table stays as small as the nodes) and with no nodes.
    #[test]
    fn positions_find_nodes_at_any_spread() {
        let pt = |i: u64| Pt { y: i as u32, x: 7 * i as u32 };
        for ids in [vec![1u64, 2, 70_000, 70_001, 1 << 20], vec![3, 1 << 40, (1 << 62) + 5, i64::MAX as u64], vec![]] {
            let pos = Positions::new(ids.iter().rev().map(|&i| (i, pt(i % 1000))).collect(), false);
            assert!(pos.start.len() <= ids.len() + 3, "{} blocks for {} nodes", pos.start.len(), ids.len());
            for &i in &ids {
                assert_eq!(pos.get(i), Some(pt(i % 1000)), "{i}");
                assert_eq!(pos.get(i + 1).is_some(), ids.contains(&(i + 1)), "{}", i + 1);
            }
            assert_eq!(pos.get(0), None);
            assert_eq!(pos.get(u64::MAX), None);
        }
    }

    /// Pieces read on the pool see the data of the main snapshot; a commit
    /// in between is reported as `Changed`, and `consistent` then retries
    /// and ends on one thread.
    #[test]
    fn readers_report_a_commit_in_between() {
        let dir = std::env::temp_dir().join(format!("areas-readers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let node = |id: u32| format!(r#"<osmChange version="0.6"><create><node id="{id}" version="1" lat="47.0" lon="8.0"/></create></osmChange>"#);
        change(&db, &node(1));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let items: Vec<u32> = (0..64).collect();
        // a snapshot is not shared between threads: all of it on the pool
        pool.install(|| {
            let main = db.snapshot().unwrap();
            let same = Readers::new(&db, &main, 4).unwrap();
            assert_eq!(same.each(&main, &items, 1, |_, c| Ok(c.to_vec())).unwrap(), items);
            change(&db, &node(2));
            let late = Readers::new(&db, &main, 4).unwrap();
            let err = late.each(&main, &items, 1, |_, c| Ok(c.to_vec())).unwrap_err();
            assert!(err.is::<Changed>(), "{err}");
        });
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let n = consistent(4, |n| {
            calls.fetch_add(1, Ordering::Relaxed);
            if n > 1 { Err(Changed.into()) } else { Ok(n) }
        });
        assert_eq!((n.unwrap(), calls.load(Ordering::Relaxed)), (1, 3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `area` with `(pivot)` or a recursion clause gives no areas (it read
    /// every area of the database).
    #[test]
    fn area_statement_with_pivot_or_recursion_gives_no_areas() {
        let dir = std::env::temp_dir().join(format!("areas-pivot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/data/monaco.osm.gz");
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        make_areas(&db).unwrap();
        let types = |q: &str| -> Vec<String> {
            let p = match crate::exec::run(&db, &format!("[out:csv(::type;false)];{q}"), Vec::new(), &Default::default()) {
                Ok(p) => p,
                Err((_, e)) => panic!("{q}: {e}"),
            };
            String::from_utf8(p.w).unwrap().lines().map(String::from).collect()
        };
        // the closed ways with the tags and the areas of the database
        let areas = types("area[name];out ids;").iter().filter(|t| *t == "area").count();
        assert!(areas > 20, "{areas} areas");
        for q in ["area(pivot);out ids;", "area[name];area(pivot);out ids;", "area[name]->.a;area(pivot.a);out ids;", "rel[type];area(>);out ids;", "node[name];area(<);out ids;", "rel[type];area(<<);out ids;"] {
            let got = types(q);
            assert!(!got.iter().any(|t| t == "area"), "{q}: {} areas", got.len());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn change(db: &Db, xml: &str) {
        let mut t = db.write().unwrap();
        let mut r = crate::import::ImportReport::default();
        crate::import::apply_reader(&mut t, std::io::BufReader::new(xml.as_bytes()), &mut r).unwrap();
        t.commit().unwrap();
    }

    /// A relation whose ring is open at the time of a build keeps the area of
    /// the build before, as on C++; a deleted relation loses it.
    #[test]
    fn open_ring_keeps_the_last_area() {
        let dir = std::env::temp_dir().join(format!("areas-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let n = |id: u32, lat: f64, lon: f64| format!(r#"<node id="{id}" version="1" lat="{lat}" lon="{lon}"/>"#);
        let base = format!(
            r#"<osmChange version="0.6"><create>{}{}{}{}{}
<way id="11" version="1"><nd ref="1"/><nd ref="2"/><nd ref="3"/></way>
<way id="12" version="1"><nd ref="3"/><nd ref="4"/><nd ref="1"/></way>
<relation id="21" version="1"><member type="way" ref="11" role="outer"/><member type="way" ref="12" role="outer"/>
<tag k="type" v="boundary"/><tag k="boundary" v="administrative"/><tag k="name" v="Square"/></relation>
</create></osmChange>"#,
            n(1, 47.0, 8.0), n(2, 47.0, 8.1), n(3, 47.1, 8.1), n(4, 47.1, 8.0), n(5, 47.2, 8.2)
        );
        change(&db, &base);
        let first = make_areas(&db).unwrap();
        assert_eq!((first.created, first.kept), (1, 0));
        let full = stored(&db);
        assert!(full.0 == 1 && full.1 >= 1, "{full:?}");
        let is_in = |db: &Db| -> String {
            let p = crate::exec::run(db, "[out:csv(::id;false)];is_in(47.05,8.05);out ids;", Vec::new(), &Default::default()).map_err(|(_, e)| e).unwrap();
            String::from_utf8(p.w).unwrap()
        };
        assert_eq!(is_in(&db).trim(), "3600000021");
        // a mapper moves the end of way 12 to node 5: the ring is open
        change(&db, r#"<osmChange version="0.6"><modify><way id="12" version="2"><nd ref="3"/><nd ref="4"/><nd ref="5"/></way></modify></osmChange>"#);
        let second = make_areas(&db).unwrap();
        assert_eq!((second.created, second.kept), (1, 1));
        assert!(second.remarks.iter().any(|r| r.contains("odd number of ways")), "{:?}", second.remarks);
        assert_eq!(stored(&db), full);
        assert_eq!(is_in(&db).trim(), "3600000021");
        // the relation is deleted: its area goes
        change(&db, r#"<osmChange version="0.6"><delete><relation id="21" version="2"/></delete></osmChange>"#);
        let third = make_areas(&db).unwrap();
        assert_eq!((third.created, third.kept), (0, 0));
        assert_eq!(stored(&db), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn commits(db: &Db) -> u64 {
        db.snapshot().unwrap().info("commits").unwrap().unwrap().parse().unwrap()
    }

    /// The areas are replaced in one transaction: a query never sees the
    /// tables empty or half written, whatever their size.
    #[test]
    fn rebuild_is_one_transaction() {
        let dir = std::env::temp_dir().join(format!("areas-one-txn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/data/monaco.osm.gz");
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        make_areas(&db).unwrap();
        let full = stored(&db);
        assert!(full.0 > 20 && full.1 >= full.0, "{full:?}");
        // as if the area tables were larger than the checkpoint size of the appender (1 GiB)
        crate::bulk::CHECKPOINT_BYTES_TEST.set(Some(4096));
        let before = commits(&db);
        let stop = AtomicBool::new(false);
        let seen = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let mut seen = std::collections::BTreeSet::new();
                while !stop.load(Ordering::Relaxed) {
                    seen.insert(stored(&db));
                }
                seen
            });
            for _ in 0..3 {
                make_areas(&db).unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            reader.join().unwrap()
        });
        crate::bulk::CHECKPOINT_BYTES_TEST.set(None);
        assert_eq!(stored(&db), full);
        assert_eq!(commits(&db) - before, 3, "commits of 3 rebuilds");
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), vec![full], "what a reader saw during the rebuilds");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Bulk load of a history file (every version of every element, sorted by
//! type, id and version) into an empty database.
//!
//! The states of an element come from the functions the batched path uses
//! (`update::attic::{node_states, way_states, rel_states}`), so both paths
//! store the same. What ways need of their nodes over time goes to a lookup
//! file sorted by id (`NodeHistory`), read in id order for a whole batch of
//! ways; it is deleted when the ways are done. Relations read their node and
//! way members from the tables written by then. The current rows go through
//! the plain bulk loader, the attic tables through external sorters of their
//! own; every table is written once, in key order, and the sort runs give
//! their space back as they are read.

use crate::bulk::{
    Appender, BulkOptions, Loader, get_tags, node_record, put_tags, rel_record, split_key,
    tag_record, way_record, write_chunks, write_members, write_tags,
};
use crate::geo::{Cell, Pt};
use crate::model::*;
use crate::sorter::Sorter;
use crate::store::codec::{self, AtticBody, AtticRec, AtticState, Reader, Writer};
use crate::store::{Db, Kind, Raw, Table, chunk_key};
use crate::update::attic::{self, Placed, Spans};
use crate::update::{Change, Elem, Stored};
use anyhow::{Context, Result, bail};
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Node positions over time by node id.

/// Nodes per block of the table; the block index stays in memory.
const HISTORY_BLOCK: usize = 256;

/// The positions of the nodes over time, by id, for the ways. Most nodes
/// have one position that never ends (they never moved and were never
/// deleted); that position is all that `Spans::at` and `Spans::changes` can
/// tell of them, so the table holds it. The others point into a side file
/// of spans.
///
/// Table: blocks of up to `HISTORY_BLOCK` nodes, each
/// `varint(id - previous id) << 1 | spans`, for nodes with spans
/// `varint(side offset - side offset before)` and `zigzag(start of the
/// first span - the one before)`, then the (first) position as the
/// difference to the position before in the block (`zigzag(dy) zigzag(dx)`).
/// Side file: per node `varint(count)`, `varint(expires - from)` of the
/// first span (0: never ends), then per span after it `zigzag(from - end of
/// the span before)`, `varint(expires - from)` and the position as the
/// difference to the one before.
pub(crate) struct NodeHistory {
    path: PathBuf,
    out: Option<BufWriter<File>>,
    len: u64,
    /// (first id, offset) of each block.
    index: Vec<(Id, u64)>,
    block: Writer,
    in_block: usize,
    /// Id, position, side offset and span start of the node before.
    last: Option<(Id, Pt, u64, Stamp)>,
    side_path: PathBuf,
    side: Option<BufWriter<File>>,
    side_len: u64,
    map: Option<Mmap>,
    side_map: Option<Mmap>,
}

/// An entry of the table: one position that never ends, or the offset of
/// the spans in the side file.
#[derive(Clone, Copy)]
enum Entry {
    Always(Pt),
    /// Offset in the side file, start and position of the first span.
    At(u64, Stamp, Pt),
}

fn delta(w: &mut Writer, from: Pt, to: Pt) {
    w.zigzag(to.y as i64 - from.y as i64);
    w.zigzag(to.x as i64 - from.x as i64);
}

fn undelta(r: &mut Reader, from: Pt) -> Result<Pt> {
    let y = from.y as i64 + r.zigzag()?;
    let x = from.x as i64 + r.zigzag()?;
    Ok(Pt {
        y: u32::try_from(y)?,
        x: u32::try_from(x)?,
    })
}

const ORIGIN: Pt = Pt { y: 0, x: 0 };

impl NodeHistory {
    pub(crate) fn create(tmp: &Path, name: &str) -> Result<NodeHistory> {
        let path = tmp.join(format!("{name}.bin"));
        let side_path = tmp.join(format!("{name}-spans.bin"));
        let out = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        let side = File::create(&side_path)
            .with_context(|| format!("creating {}", side_path.display()))?;
        Ok(NodeHistory {
            path,
            out: Some(BufWriter::with_capacity(1 << 20, out)),
            len: 0,
            index: Vec::new(),
            block: Writer::new(),
            in_block: 0,
            last: None,
            side_path,
            side: Some(BufWriter::with_capacity(1 << 20, side)),
            side_len: 0,
            map: None,
            side_map: None,
        })
    }

    /// Store the spans of `id` (ids ascending; sorted, adjacent equal values
    /// merged, see `merge`).
    pub(crate) fn set(&mut self, id: Id, spans: &[(Stamp, Stamp, Pt)]) -> Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        if self.last.is_some_and(|l| id <= l.0) {
            bail!(
                "node {id} follows node {} in the node history",
                self.last.unwrap().0
            );
        }
        if self.in_block == HISTORY_BLOCK {
            self.end_block()?;
        }
        let (prev_id, prev_pt, prev_side, prev_from) = match self.last {
            Some(l) if self.in_block > 0 => l,
            _ => {
                self.index.push((id, self.len));
                (id, ORIGIN, 0, 0)
            }
        };
        let (mut side, mut from) = (prev_side, prev_from);
        let pt = spans[0].2;
        if spans.len() == 1 && spans[0].1 == NOW {
            self.block.varint((id - prev_id) << 1);
        } else {
            self.block.varint((id - prev_id) << 1 | 1);
            self.block.varint(self.side_len - prev_side);
            self.block.zigzag(spans[0].0.wrapping_sub(prev_from) as i64);
            (side, from) = (self.side_len, spans[0].0);
            let mut w = Writer::new();
            w.varint(spans.len() as u64);
            let span_len =
                |from: Stamp, expires: Stamp| if expires == NOW { 0 } else { expires - from };
            w.varint(span_len(spans[0].0, spans[0].1));
            for pair in spans.windows(2) {
                let ((_, end, p), (from, expires, value)) = (pair[0], pair[1]);
                w.zigzag(from.wrapping_sub(end) as i64);
                w.varint(span_len(from, expires));
                delta(&mut w, p, value);
            }
            self.side
                .as_mut()
                .context("node history is frozen")?
                .write_all(&w.buf)?;
            self.side_len += w.buf.len() as u64;
        }
        delta(&mut self.block, prev_pt, pt);
        self.in_block += 1;
        self.last = Some((id, pt, side, from));
        Ok(())
    }

    fn end_block(&mut self) -> Result<()> {
        self.out
            .as_mut()
            .context("node history is frozen")?
            .write_all(&self.block.buf)?;
        self.len += self.block.buf.len() as u64;
        self.block.buf.clear();
        self.in_block = 0;
        Ok(())
    }

    /// Finish writing; lookups work from now on.
    pub(crate) fn freeze(&mut self) -> Result<()> {
        if self.out.is_none() {
            return Ok(());
        }
        self.end_block()?;
        for (out, len, path, map) in [
            (self.out.take(), self.len, &self.path, &mut self.map),
            (
                self.side.take(),
                self.side_len,
                &self.side_path,
                &mut self.side_map,
            ),
        ] {
            let f = out
                .context("node history is frozen")?
                .into_inner()
                .map_err(|e| e.into_error())?;
            drop(f);
            if len > 0 {
                // SAFETY: a work file of this import, complete and not written again.
                *map = Some(unsafe { Mmap::map(&File::open(path)?)? });
            }
        }
        Ok(())
    }

    /// The entries of block `b`.
    fn block(&self, b: usize) -> Result<Vec<(Id, Entry)>> {
        let map = self.map.as_ref().context("node history is not frozen")?;
        let (mut id, start) = self.index[b];
        let end = self.index.get(b + 1).map_or(self.len, |n| n.1);
        let mut r = Reader::new(&map[start as usize..end as usize]);
        let (mut pt, mut side, mut from) = (ORIGIN, 0u64, 0u64);
        let mut out = Vec::with_capacity(HISTORY_BLOCK);
        while !r.at_end() {
            let v = r.varint()?;
            id += v >> 1;
            if v & 1 == 0 {
                pt = undelta(&mut r, pt)?;
                out.push((id, Entry::Always(pt)));
            } else {
                side += r.varint()?;
                from = from.wrapping_add(r.zigzag()? as u64);
                pt = undelta(&mut r, pt)?;
                out.push((id, Entry::At(side, from, pt)));
            }
        }
        Ok(out)
    }

    /// The spans of the given ids (sorted, unique); ids without any are left out.
    pub(crate) fn get_many(&self, ids: &[Id]) -> Result<HashMap<Id, Spans<Pt>>> {
        // The lookups mostly wait for the disk: more threads than the
        // default pool keep more reads in flight.
        static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
        let pool = POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(crate::bulk::LOOKUP_THREADS)
                .build()
                .ok()
        });
        let run = || -> Result<Vec<Vec<(Id, Spans<Pt>)>>> {
            ids.par_chunks(1 << 16)
                .map(|part| {
                    let mut out = Vec::with_capacity(part.len());
                    let mut cur: Option<(usize, Vec<(Id, Entry)>)> = None;
                    for &id in part {
                        let b = self.index.partition_point(|x| x.0 <= id);
                        if b == 0 {
                            continue;
                        }
                        if cur.as_ref().is_none_or(|c| c.0 != b - 1) {
                            cur = Some((b - 1, self.block(b - 1)?));
                        }
                        let entries = &cur.as_ref().unwrap().1;
                        let Ok(i) = entries.binary_search_by_key(&id, |e| e.0) else {
                            continue;
                        };
                        let spans = match entries[i].1 {
                            Entry::Always(p) => vec![(0, NOW, p)],
                            Entry::At(off, from, pt) => self.read(off, from, pt)?,
                        };
                        out.push((id, Spans { spans }));
                    }
                    Ok(out)
                })
                .collect()
        };
        let parts = match pool {
            Some(p) => p.install(run),
            None => run(),
        }?;
        Ok(parts.into_iter().flatten().collect())
    }

    fn read(&self, off: u64, from: Stamp, pt: Pt) -> Result<Vec<(Stamp, Stamp, Pt)>> {
        let map = self
            .side_map
            .as_ref()
            .context("node history without spans")?;
        let mut r = Reader::new(&map[off as usize..]);
        let n = r.count()?;
        let expires = |from: Stamp, len: u64| if len == 0 { NOW } else { from + len };
        let mut out = Vec::with_capacity(n);
        out.push((from, expires(from, r.varint()?), pt));
        for _ in 1..n {
            let (_, end, p) = out[out.len() - 1];
            let from = end.wrapping_add(r.zigzag()? as u64);
            let len = r.varint()?;
            out.push((from, expires(from, len), undelta(&mut r, p)?));
        }
        Ok(out)
    }
}

impl Drop for NodeHistory {
    fn drop(&mut self) {
        self.map = None;
        self.side_map = None;
        self.out = None;
        self.side = None;
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.side_path);
    }
}

/// Spans sorted by (from, expires) with adjacent equal values joined: the
/// same answers from `Spans::at` and `Spans::changes`, in less space.
fn merge<V: PartialEq + Copy>(mut spans: Vec<(Stamp, Stamp, V)>) -> Vec<(Stamp, Stamp, V)> {
    spans.sort_by_key(|s| (s.0, s.1));
    let mut out: Vec<(Stamp, Stamp, V)> = Vec::with_capacity(spans.len());
    for s in spans {
        match out.last_mut() {
            Some(l) if l.1 == s.0 && l.2 == s.2 => l.1 = s.1,
            _ => out.push(s),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Attic records in the sorters.

/// An attic record in the sort runs. Each state is coded against the one
/// before: times and meta data as differences, the body as in the table,
/// the tags only where they changed.
fn attic_record<T: AtticBody>(r: &AtticRec<T>) -> Vec<u8> {
    let mut w = Writer::new();
    w.varint(r.states.len() as u64);
    let mut prev: Option<&T> = None;
    let (mut end, mut meta) = (0u64, Meta::default());
    for s in &r.states {
        w.zigzag(s.from.wrapping_sub(end) as i64);
        w.zigzag(s.expires.wrapping_sub(s.from) as i64);
        w.zigzag(s.meta.version as i64 - meta.version as i64);
        w.zigzag(s.meta.timestamp.wrapping_sub(meta.timestamp));
        w.zigzag(s.meta.changeset.wrapping_sub(meta.changeset) as i64);
        w.varint(s.meta.uid as u64);
        (end, meta) = (s.expires, s.meta);
        let same_tags =
            matches!((&s.elem, prev), (Some(e), Some(p)) if e.body_tags() == p.body_tags());
        w.varint(s.elem.is_some() as u64 | (s.shape_ended as u64) << 1 | (same_tags as u64) << 2);
        if let Some(e) = &s.elem {
            e.write_body(&mut w, prev);
            if !same_tags {
                put_tags(&mut w, e.body_tags());
            }
            prev = Some(e);
        }
    }
    w.buf
}

fn attic_from<T: AtticBody>(k: &[u8], v: &[u8]) -> Result<AtticRec<T>> {
    let (cell, id) = split_key(k)?;
    let mut r = Reader::new(v);
    let n = r.count()?;
    let mut states: Vec<AtticState<T>> = Vec::with_capacity(n);
    let mut cur: Option<T> = None;
    let (mut end, mut meta) = (0u64, Meta::default());
    for _ in 0..n {
        let from = end.wrapping_add(r.zigzag()? as u64);
        let expires = from.wrapping_add(r.zigzag()? as u64);
        meta = Meta {
            version: u32::try_from(meta.version as i64 + r.zigzag()?)?,
            timestamp: meta.timestamp.wrapping_add(r.zigzag()?),
            changeset: meta.changeset.wrapping_add(r.zigzag()? as u64),
            uid: r.varint()? as u32,
        };
        end = expires;
        let flags = r.varint()?;
        let elem = if flags & 1 != 0 {
            let tags = cur.as_ref().map(|e| e.body_tags().clone());
            T::step_body(&mut r, id, &mut cur)?;
            let e = cur.as_mut().context("attic record without element")?;
            e.set_body_tags(if flags & 4 != 0 {
                tags.context("attic record without tags before")?
            } else {
                get_tags(&mut r)?
            });
            Some(e.clone())
        } else {
            None
        };
        states.push(AtticState {
            from,
            expires,
            meta,
            elem,
            shape_ended: flags & 2 != 0,
        });
    }
    Ok(AtticRec { cell, id, states })
}

/// Attic id index from records `id(8) cell(5)` -> latest `expires(8)`.
fn write_attic_ids(
    app: &mut Appender,
    kind: Kind,
    merged: &mut crate::sorter::Merged,
) -> Result<()> {
    let mask = (1u64 << codec::ID_BUCKET_BITS) - 1;
    let mut bucket = u64::MAX;
    let mut entries: Vec<(u16, Cell, Stamp)> = Vec::new();
    while let Some((k, v)) = merged.next()? {
        let id = u64::from_be_bytes(k[..8].try_into()?);
        let cell = Cell::from_bytes(&k[8..13]);
        let expires = u64::from_be_bytes(v.try_into()?);
        let b = id >> codec::ID_BUCKET_BITS;
        if b != bucket {
            if !entries.is_empty() {
                app.append(
                    Raw::AtticIds(kind),
                    &bucket.to_be_bytes(),
                    &codec::encode_attic_ids(&entries),
                )?;
                entries.clear();
            }
            bucket = b;
        }
        entries.push(((id & mask) as u16, cell, expires));
    }
    if !entries.is_empty() {
        app.append(
            Raw::AtticIds(kind),
            &bucket.to_be_bytes(),
            &codec::encode_attic_ids(&entries),
        )?;
    }
    Ok(())
}

/// The attic sorters of one element kind.
struct AtticPhase {
    kind: Kind,
    data: Sorter,
    ids: Sorter,
    tags: Sorter,
}

impl AtticPhase {
    fn new(tmp: &Path, memory: usize, kind: Kind) -> AtticPhase {
        let p = kind.elem_type().name();
        AtticPhase {
            kind,
            data: Sorter::new(tmp, &format!("{p}-attic"), memory * 35 / 100),
            ids: Sorter::new(tmp, &format!("{p}-aids"), memory / 20),
            tags: Sorter::new(tmp, &format!("{p}-atags"), memory / 10),
        }
    }

    fn write(self, app: &mut Appender) -> Result<()> {
        let kind = self.kind;
        let mut data = self.data.finish()?;
        match kind {
            Kind::Node => write_chunks(app, Table::Attic(kind), &mut data, attic_from::<Node>)?,
            Kind::Way => write_chunks(app, Table::Attic(kind), &mut data, attic_from::<Way>)?,
            _ => write_chunks(app, Table::Attic(kind), &mut data, attic_from::<Relation>)?,
        }
        drop(data);
        write_attic_ids(app, kind, &mut self.ids.finish()?)?;
        write_tags(app, Raw::AtticTags(kind), &mut self.tags.finish()?)?;
        app.checkpoint()
    }
}

// ---------------------------------------------------------------------------
// The loader.

const STAGES: [Kind; 3] = [Kind::Node, Kind::Way, Kind::Relation];

pub struct HistoryLoader<'d> {
    base: Loader<'d>,
    tmp: PathBuf,
    memory: usize,
    /// 0 nodes, 1 ways, 2 relations.
    stage: usize,
    /// The versions of the element being read, as in the file.
    elem: Vec<Change>,
    attic: AtticPhase,
    /// Relation member index of attic states: mtype(1) bucket(8) low(1) rel(8).
    amembers: Sorter,
    /// Node positions over time, for the ways; dropped once they are done
    /// (relations read their members from the tables written by then).
    nodes: Option<NodeHistory>,
    /// Ways or relations (their cleaned versions) waiting for their lookups.
    batch: Vec<Vec<Change>>,
    batch_refs: usize,
    batch_limit: usize,
    pub elements: usize,
    pub max_timestamp: i64,
    start: std::time::Instant,
}

fn name(e: &Elem) -> &'static str {
    ["node", "way", "relation"][stage_of(e)]
}

fn stage_of(e: &Elem) -> usize {
    match e {
        Elem::Node(_) => 0,
        Elem::Way(_) => 1,
        Elem::Relation(_) => 2,
    }
}

impl<'d> HistoryLoader<'d> {
    pub fn new(db: &'d Db, opts: BulkOptions) -> Result<HistoryLoader<'d>> {
        if !opts.meta {
            bail!("attic data needs meta data");
        }
        let (tmp, memory) = (opts.tmp.clone(), opts.memory);
        // Current tables get 40% of the memory budget, the attic ones the rest.
        let base = Loader::new(
            db,
            BulkOptions {
                attic: true,
                memory: memory * 4 / 10,
                ..opts
            },
        )?;
        Ok(HistoryLoader {
            base,
            attic: AtticPhase::new(&tmp, memory, Kind::Node),
            amembers: Sorter::new(&tmp, "amembers", memory / 20),
            nodes: Some(NodeHistory::create(&tmp, "node-history")?),
            batch: Vec::new(),
            batch_refs: 0,
            batch_limit: (memory / 256).max(1 << 16),
            tmp,
            memory,
            stage: 0,
            elem: Vec::new(),
            elements: 0,
            max_timestamp: 0,
            start: std::time::Instant::now(),
        })
    }

    pub fn add(&mut self, c: Change) -> Result<()> {
        let Some(m) = c.meta.filter(|m| m.timestamp != 0) else {
            bail!(
                "element {} does not have a timestamp, which attic data needs",
                c.elem.id()
            );
        };
        let stage = stage_of(&c.elem);
        if let Some(l) = self.elem.last() {
            let (ls, lid) = (stage_of(&l.elem), l.elem.id());
            if (stage, c.elem.id()) < (ls, lid) {
                bail!(
                    "{} {} follows {} {lid}: a history file needs nodes, then ways, then relations, each by id (sort it with `osmium sort`)",
                    name(&c.elem),
                    c.elem.id(),
                    name(&l.elem)
                );
            }
            if (stage, c.elem.id()) != (ls, lid) {
                self.end_element()?;
            }
        }
        if stage > self.stage {
            self.next_stage(stage)?;
        }
        self.elements += 1;
        self.base.elements += 1;
        if self.elements % 100_000_000 == 0 {
            crate::say!(
                "import: {} versions read ({:.0?})",
                self.elements,
                self.start.elapsed()
            );
        }
        self.max_timestamp = self.max_timestamp.max(m.timestamp);
        self.base.note_user(m.uid, c.user.as_deref().unwrap_or(""));
        self.elem.push(c);
        Ok(())
    }

    /// The versions of the element read last, in order, as the batched path
    /// cleans them (`update::attic::push_version`).
    fn end_element(&mut self) -> Result<()> {
        let mut raw = std::mem::take(&mut self.elem);
        if raw.is_empty() {
            return Ok(());
        }
        raw.sort_by_key(|c| c.meta.map_or(0, |m| m.version));
        let mut versions = Vec::with_capacity(raw.len());
        for c in raw {
            attic::push_version(&mut versions, c);
        }
        match self.stage {
            0 => self.node(versions),
            _ => {
                self.batch_refs += versions.iter().map(|c| refs_of(&c.elem)).sum::<usize>();
                self.batch.push(versions);
                if self.batch_refs >= self.batch_limit {
                    self.flush()?;
                }
                Ok(())
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self.stage {
            1 => self.flush_ways(),
            2 => self.flush_relations(),
            _ => Ok(()),
        }
    }

    /// Write the tables of the stages before `stage` and start it.
    fn next_stage(&mut self, stage: usize) -> Result<()> {
        while self.stage < stage {
            self.end_element()?;
            self.flush()?;
            if self.stage == 1 {
                self.nodes = None;
            }
            // The change log first: its sort runs are larger than its table.
            self.write_changes(STAGES[self.stage])?;
            self.base.next_stage()?;
            let next = AtticPhase::new(&self.tmp, self.memory, STAGES[self.stage + 1]);
            let phase = std::mem::replace(&mut self.attic, next);
            crate::say!(
                "import: writing {} attic tables ({:.0?})",
                phase.kind.elem_type().name(),
                self.start.elapsed()
            );
            phase.write(&mut self.base.app)?;
            if let (0, Some(nodes)) = (self.stage, &mut self.nodes) {
                nodes.freeze()?;
            }
            self.stage += 1;
        }
        Ok(())
    }

    /// Write the change log of a finished element kind (one table per kind):
    /// it is not kept on disk until the end.
    fn write_changes(&mut self, kind: Kind) -> Result<()> {
        let changes = std::mem::replace(
            &mut self.base.changes,
            Sorter::new(
                &self.tmp,
                &format!("changes-{}", kind as u8 + 1),
                self.memory / 50,
            ),
        );
        crate::bulk::write_changes(&mut self.base.app, &mut changes.finish()?)?;
        self.base.app.checkpoint()
    }

    fn change(&mut self, kind: Kind, at: Stamp, id: Id) -> Result<()> {
        let mut k = Vec::with_capacity(17);
        k.push(kind as u8);
        k.extend_from_slice(&at.to_be_bytes());
        k.extend_from_slice(&id.to_be_bytes());
        self.base.changes.push(&k, &[])
    }

    /// Records of the placed states of one element, one per cell, as the
    /// batched path builds them (a state with the times of one already in
    /// the record is dropped), with their index entries.
    fn store<T: Stored + AtticBody>(
        &mut self,
        id: Id,
        placed: Placed<T>,
    ) -> Result<Vec<AtticRec<T>>> {
        let mut recs: Vec<(AtticRec<T>, Stamp)> = Vec::new();
        // The index takes each (tag, cell) of the element once.
        let mut tags: Vec<(Cell, &str, &str)> = Vec::new();
        for (cell, s) in &placed {
            if let Some(e) = &s.elem {
                tags.extend(e.body_tags().iter().map(|(k, v)| (*cell, k, v)));
            }
        }
        tags.sort_unstable();
        tags.dedup();
        for (cell, k, v) in tags {
            self.attic.tags.push(&tag_record(k, v, cell, id), &[])?;
        }
        for (cell, s) in placed {
            let i = match recs.iter().position(|r| r.0.cell == cell) {
                Some(i) => i,
                None => {
                    recs.push((
                        AtticRec {
                            cell,
                            id,
                            states: Vec::new(),
                        },
                        0,
                    ));
                    recs.len() - 1
                }
            };
            let (rec, latest) = &mut recs[i];
            *latest = (*latest).max(s.expires);
            if let Err(i) = rec
                .states
                .binary_search_by_key(&(s.from, s.expires), |o| (o.from, o.expires))
            {
                rec.states.insert(i, s);
            }
        }
        recs.sort_by_key(|r| r.0.cell);
        let mut out = Vec::with_capacity(recs.len());
        for (rec, latest) in recs {
            self.attic
                .data
                .push(&chunk_key(rec.cell, id), &attic_record(&rec))?;
            let mut k = id.to_be_bytes().to_vec();
            k.extend_from_slice(&rec.cell.to_bytes());
            self.attic.ids.push(&k, &latest.to_be_bytes())?;
            out.push(rec);
        }
        Ok(out)
    }

    fn node(&mut self, versions: Vec<Change>) -> Result<()> {
        let id = versions[0].elem.id();
        let user = versions.last().and_then(|c| c.user.clone());
        let (mut placed, mut changes) = (Vec::new(), Vec::new());
        let open = attic::node_states(None, None, &versions, &mut placed, &mut changes);
        for t in changes {
            self.change(Kind::Node, t, id)?;
        }
        let recs = self.store::<Node>(id, placed)?;
        let mut spans: Vec<(Stamp, Stamp, Pt)> = recs
            .iter()
            .flat_map(|r| {
                r.states
                    .iter()
                    .filter_map(|s| s.elem.as_ref().map(|n| (s.from, s.expires, n.pos)))
            })
            .collect();
        if let Some((n, _, at)) = &open {
            spans.push((*at, NOW, n.pos));
        }
        self.nodes
            .as_mut()
            .context("node history is gone")?
            .set(id, &merge(spans))?;
        if let Some((n, meta, _)) = open {
            self.base
                .add_common(n.cell(), id, &n.tags, Some(meta), user, node_record(&n))?;
        }
        Ok(())
    }

    fn flush_ways(&mut self) -> Result<()> {
        let batch = std::mem::take(&mut self.batch);
        self.batch_refs = 0;
        let mut ids: Vec<Id> = batch
            .iter()
            .flatten()
            .flat_map(|c| {
                if let Elem::Way(w) = &c.elem {
                    w.nodes.as_slice()
                } else {
                    &[]
                }
            })
            .copied()
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let spans = self
            .nodes
            .as_ref()
            .context("node history is gone")?
            .get_many(&ids)?;
        drop(ids);
        // The states of the ways, computed in parallel, stored in id order.
        for part in batch.chunks(PAR_ELEMENTS) {
            let done: Vec<Done<Way>> = part
                .par_iter()
                .map(|versions| {
                    let (st, dels) = attic::stretches(None, versions, |e| {
                        if let Elem::Way(w) = e {
                            Some(w.clone())
                        } else {
                            None
                        }
                    });
                    let mut d = Done::new(versions);
                    d.open =
                        attic::way_states(&st, &dels, None, &spans, &mut d.placed, &mut d.logged);
                    d
                })
                .collect();
            for (versions, d) in part.iter().zip(done) {
                let id = d.id;
                for t in d.changes.iter().chain(&d.logged) {
                    self.change(Kind::Way, *t, id)?;
                }
                self.store::<Way>(id, d.placed)?;
                if let Some((from, w)) = d.open {
                    if w.missing {
                        for &n in &w.nodes {
                            if spans.get(&n).and_then(|sp| sp.at(from)).is_none() {
                                let mut k = n.to_be_bytes().to_vec();
                                k.extend_from_slice(&id.to_be_bytes());
                                self.base.pending.push(&k, &[])?;
                            }
                        }
                    }
                    let last = versions.last().expect("versions");
                    self.base.add_common(
                        w.cell(),
                        id,
                        &w.tags,
                        last.meta,
                        last.user.clone(),
                        way_record(&w),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn flush_relations(&mut self) -> Result<()> {
        let batch = std::mem::take(&mut self.batch);
        self.batch_refs = 0;
        let (mut nids, mut wids) = (Vec::new(), Vec::new());
        for c in batch.iter().flatten() {
            if let Elem::Relation(r) = &c.elem {
                for m in &r.members {
                    match m.mtype {
                        ElemType::Node => nids.push(m.id),
                        ElemType::Way => wids.push(m.id),
                        _ => {}
                    }
                }
            }
        }
        for v in [&mut nids, &mut wids] {
            v.sort_unstable();
            v.dedup();
        }
        let (nspans, wspans) = attic::stored_member_spans(self.base.app.txn(), &nids, &wids)?;
        drop((nids, wids));
        for part in batch.chunks(PAR_ELEMENTS) {
            let done: Vec<Done<Relation>> = part
                .par_iter()
                .map(|versions| {
                    let (st, dels) = attic::stretches(None, versions, |e| {
                        if let Elem::Relation(r) = e {
                            Some(r.clone())
                        } else {
                            None
                        }
                    });
                    let mut d = Done::new(versions);
                    d.open = attic::rel_states(
                        &st,
                        &dels,
                        None,
                        &nspans,
                        &wspans,
                        &mut d.placed,
                        &mut d.logged,
                    );
                    d
                })
                .collect();
            for (versions, d) in part.iter().zip(done) {
                let id = d.id;
                for t in d.changes.iter().chain(&d.logged) {
                    self.change(Kind::Relation, *t, id)?;
                }
                // The index takes each member of the relation once.
                let mut members: Vec<(u8, Id)> = d
                    .placed
                    .iter()
                    .flat_map(|(_, s)| {
                        s.elem
                            .iter()
                            .flat_map(|r| r.members.iter().map(|m| (m.mtype.code(), m.id)))
                    })
                    .collect();
                members.sort_unstable();
                members.dedup();
                for (t, mid) in members {
                    self.amembers.push(&member_key(t, mid, id), &[])?;
                }
                self.store::<Relation>(id, d.placed)?;
                if let Some((_, r)) = d.open {
                    for m in &r.members {
                        self.base.members.push(&member_record(m, id), &[])?;
                    }
                    let last = versions.last().expect("versions");
                    self.base.add_common(
                        r.cell(),
                        id,
                        &r.tags,
                        last.meta,
                        last.user.clone(),
                        rel_record(&r),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Write the remaining tables and mark the import complete.
    pub fn finish(mut self) -> Result<()> {
        self.next_stage(2)?;
        self.end_element()?;
        self.flush()?;
        let HistoryLoader {
            base,
            attic,
            amembers,
            ..
        } = self;
        base.finish_with(|app| {
            attic.write(app)?;
            write_members(app, Raw::AtticRelMembers, &mut amembers.finish()?)
        })
    }
}

/// Ways or relations whose states are computed in parallel at a time.
const PAR_ELEMENTS: usize = 1 << 14;

/// What `way_states` or `rel_states` made of the versions of one element.
struct Done<T> {
    id: Id,
    /// Times of the versions.
    changes: Vec<Stamp>,
    /// Other change times C++ logs.
    logged: Vec<Stamp>,
    placed: Placed<T>,
    open: Option<(Stamp, T)>,
}

impl<T> Done<T> {
    fn new(versions: &[Change]) -> Done<T> {
        Done {
            id: versions[0].elem.id(),
            changes: versions.iter().map(attic::time_of).collect(),
            logged: Vec::new(),
            placed: Vec::new(),
            open: None,
        }
    }
}

/// Lookups an element needs: nodes of a way, members of a relation.
fn refs_of(e: &Elem) -> usize {
    match e {
        Elem::Way(w) => w.nodes.len(),
        Elem::Relation(r) => r.members.len(),
        Elem::Node(_) => 0,
    }
}

/// Relation member index record: mtype(1) bucket(8) low(1) rel(8).
fn member_record(m: &Member, rel: Id) -> Vec<u8> {
    member_key(m.mtype.code(), m.id, rel)
}

fn member_key(mtype: u8, member: Id, rel: Id) -> Vec<u8> {
    let mut k = Vec::with_capacity(18);
    k.push(mtype);
    k.extend_from_slice(&(member >> 8).to_be_bytes());
    k.push((member & 255) as u8);
    k.extend_from_slice(&rel.to_be_bytes());
    k
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Rect;

    #[test]
    fn merged_spans_answer_as_before() {
        let p = |y| Pt { y, x: 1 };
        let raw = vec![
            (30, 40, p(2)),
            (10, 20, p(1)),
            (20, 30, p(1)),
            (50, NOW, p(2)),
        ];
        let merged = merge(raw.clone());
        assert_eq!(
            merged,
            vec![(10, 30, p(1)), (30, 40, p(2)), (50, NOW, p(2))]
        );
        let (a, b) = (
            Spans {
                spans: {
                    let mut r = raw;
                    r.sort_by_key(|s| (s.0, s.1));
                    r
                },
            },
            Spans { spans: merged },
        );
        for t in [0, 10, 15, 20, 25, 30, 45, 50, 60] {
            assert_eq!(a.at(t), b.at(t), "at {t}");
        }
        let (mut x, mut y) = (Vec::new(), Vec::new());
        a.changes(0, NOW, &mut x);
        b.changes(0, NOW, &mut y);
        assert_eq!(x, y);
    }

    #[test]
    fn lines_keep_spans_and_single_values() {
        let dir = std::env::temp_dir().join(format!("lines-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut l = NodeHistory::create(&dir, "t").unwrap();
        let p = |y| Pt { y, x: 7 };
        l.set(3, &[(5, NOW, p(1))]).unwrap();
        l.set(9, &[(5, 8, p(1)), (8, NOW, p(2))]).unwrap();
        l.set(12, &[(5, 8, p(4))]).unwrap();
        l.freeze().unwrap();
        let got = l.get_many(&[1, 3, 9, 12]).unwrap();
        assert!(!got.contains_key(&1));
        assert_eq!(got[&3].spans, vec![(0, NOW, p(1))]);
        assert_eq!(got[&9].spans, vec![(5, 8, p(1)), (8, NOW, p(2))]);
        assert_eq!(got[&12].spans, vec![(5, 8, p(4))]);
        drop(l);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// States with the same and with other tags, a deletion between them,
    /// meta data going both ways: the sort record gives back what went in.
    #[test]
    fn attic_records_round_trip() {
        let cell = Cell::from_bytes(&[1, 2, 3, 4, 5]);
        let tags = |v: &str| Tags::from_pairs([("highway", v), ("name", "A")]);
        let way = |nodes: Vec<Id>, t: Tags, y: u32| Way {
            id: 77,
            nodes,
            tags: t,
            bbox: Rect {
                y0: y,
                x0: 5,
                y1: y + 9,
                x1: 50,
            },
            missing: y > 20,
            expires: NOW,
        };
        let meta = |version, timestamp, changeset, uid| Meta {
            version,
            timestamp,
            changeset,
            uid,
        };
        let state = |from, expires, m, elem, shape_ended| AtticState {
            from,
            expires,
            meta: m,
            elem,
            shape_ended,
        };
        let rec = AtticRec {
            cell,
            id: 77,
            states: vec![
                state(
                    1_400_000_000,
                    1_400_000_500,
                    meta(1, 1_400_000_000, 900, 5),
                    Some(way(vec![1, 2, 3], tags("path"), 10)),
                    false,
                ),
                state(
                    1_400_000_500,
                    1_400_000_900,
                    meta(2, 1_400_000_500, 800, 6),
                    Some(way(vec![1, 3], tags("path"), 30)),
                    true,
                ),
                state(
                    1_400_000_900,
                    1_400_000_900,
                    meta(3, 1_400_000_900, 1200, 6),
                    None,
                    false,
                ),
                state(
                    1_400_001_000,
                    1_400_002_000,
                    meta(4, 1_400_001_000, 1300, 0),
                    Some(way(vec![3, 1], tags("track"), 10)),
                    false,
                ),
                state(
                    1_400_002_000,
                    1_400_003_000,
                    meta(5, 1_399_000_000, 1300, 0),
                    Some(way(vec![3, 1], tags("track"), 11)),
                    false,
                ),
            ],
        };
        let back: AtticRec<Way> = attic_from(&chunk_key(cell, 77), &attic_record(&rec)).unwrap();
        assert_eq!(back, rec);
    }

    /// Many blocks, positions going both ways, gaps between spans, ids far apart.
    #[test]
    fn node_history_over_many_blocks() {
        let dir = std::env::temp_dir().join(format!("history-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut l = NodeHistory::create(&dir, "t").unwrap();
        let mut want = Vec::new();
        let mut x = 12345u64;
        let mut next = || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            x >> 33
        };
        let mut id = 1;
        for i in 0..5000u64 {
            id += 1 + next() % if i % 97 == 0 { 1 << 30 } else { 3 };
            let pt = |n: u64| Pt {
                y: (n % (1 << 31)) as u32,
                x: (n.wrapping_mul(7) % u32::MAX as u64) as u32,
            };
            let spans = if next() % 4 == 0 {
                let t = 1_300_000_000 + next() % 1000;
                let mut s = vec![(t, t + 10, pt(next())), (t + 10, t + 50, pt(next()))];
                if next() % 2 == 0 {
                    s.push((t + 70, NOW, pt(next())));
                }
                s
            } else {
                vec![(0, NOW, pt(next()))]
            };
            l.set(id, &spans).unwrap();
            want.push((id, spans));
        }
        l.freeze().unwrap();
        let mut ids: Vec<Id> = want
            .iter()
            .map(|w| w.0)
            .chain(want.iter().map(|w| w.0 + 1))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let got = l.get_many(&ids).unwrap();
        assert_eq!(got.len(), want.len());
        for (id, spans) in want {
            assert_eq!(got[&id].spans, spans, "node {id}");
        }
        assert!(l.set(1, &[(0, NOW, Pt { y: 1, x: 1 })]).is_err());
        drop(l);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

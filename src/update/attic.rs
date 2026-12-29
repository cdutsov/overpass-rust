//! Keeping past states while applying changes.
//!
//! Each element type is handled in two steps. The attic step turns the old
//! current row and the new versions of a batch into closed states, and the
//! plain step of `update` then stores the last version as current row. Ways
//! and relations are split further where the geometry of their nodes or
//! members changes, so that a state always has one box and one cell.

use super::{
    Change, ChunkEditor, Elem, ElemEditor, Stats, Stored, apply_nodes, apply_rels, apply_ways,
    relation_geometry, rels_to_touch, way_bboxes, way_geometry, ways_to_touch,
};
use crate::geo::{Cell, Pt, Rect};
use crate::model::*;
use crate::store::codec::{self, AtticBody, AtticRec, AtticState, Pick};
use crate::store::{Kind, Table, WriteTxn};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The versions of a batch per id, in order, as `remove_time_inconsistent_versions`
/// leaves them: a version not later than its predecessor replaces it.
fn by_id(mut v: Vec<Change>) -> BTreeMap<Id, Vec<Change>> {
    v.sort_by_key(|c| (c.elem.id(), c.meta.map_or(0, |m| m.version)));
    let mut out: BTreeMap<Id, Vec<Change>> = BTreeMap::new();
    for c in v {
        push_version(out.entry(c.elem.id()).or_default(), c);
    }
    out
}

/// Add the next version (by version number) of an element to its list.
pub(crate) fn push_version(list: &mut Vec<Change>, c: Change) {
    if list.last().is_some_and(|p| time_of(&c) <= time_of(p)) {
        list.pop();
    }
    list.push(c);
}

pub(crate) fn time_of(c: &Change) -> Stamp {
    stamp_of(c.meta.map_or(0, |m| m.timestamp))
}

/// The last version of every element: what ends up as current data.
fn last_versions(m: &BTreeMap<Id, Vec<Change>>) -> Vec<Change> {
    m.values().filter_map(|v| v.last().cloned()).collect()
}

/// Current rows with their meta data, and when their state began.
/// `ed` keeps the chunks it read: the plain step edits the same ones.
fn current_rows<T: Stored>(
    txn: &WriteTxn,
    ids: &[Id],
    ed: &mut ElemEditor<T>,
) -> Result<HashMap<Id, (T, Meta, Stamp)>> {
    let cells = txn.cells_of(T::KIND, ids)?;
    let attic = txn.attic_cells(T::KIND, ids)?;
    let mut out = HashMap::with_capacity(cells.len());
    for (id, cell) in cells {
        let Some(e) = ed.get(txn, cell, id)? else {
            continue;
        };
        let meta = ed.get_meta(txn, cell, id)?.unwrap_or_default();
        let last = attic
            .get(&id)
            .map_or(0, |v| v.iter().map(|c| c.1).max().unwrap_or(0));
        out.insert(id, (e, meta, stamp_of(meta.timestamp).max(last)));
    }
    Ok(out)
}

/// Store a state in the record of its cell, with its index entries.
fn add_state<T: Stored + AtticBody>(
    txn: &mut WriteTxn,
    ed: &mut ChunkEditor<AtticRec<T>>,
    cell: Cell,
    id: Id,
    s: AtticState<T>,
) -> Result<()> {
    let expires = s.expires;
    // A state with the tags of another one in this cell adds nothing to the index.
    let known = match (&s.elem, ed.peek(txn, cell, id)?) {
        (Some(e), Some(rec)) => rec
            .states
            .iter()
            .rev()
            .filter_map(|o| o.elem.as_ref())
            .any(|o| o.body_tags() == e.body_tags()),
        _ => false,
    };
    if let (Some(e), false) = (&s.elem, known) {
        for (k, v) in e.tags() {
            txn.attic_tag_add(T::KIND, k, v, cell, id);
        }
    }
    ed.edit(
        txn,
        cell,
        id,
        || AtticRec {
            cell,
            id,
            states: Vec::new(),
        },
        |rec| {
            if let Err(i) = rec
                .states
                .binary_search_by_key(&(s.from, s.expires), |o| (o.from, o.expires))
            {
                rec.states.insert(i, s);
            }
        },
    )?;
    txn.attic_cell_add(T::KIND, id, cell, expires);
    Ok(())
}

/// The cell for a deletion of an element without a known preceding state:
/// that of its latest attic record.
fn latest_cell(cells: Option<&Vec<(Cell, Stamp)>>) -> Option<Cell> {
    cells
        .and_then(|v| v.iter().max_by_key(|c| c.1))
        .map(|c| c.0)
}

/// A new version older than the current state of its element: the state came
/// from a node or member change after that version, because the version was
/// not known then (a later batch, or diffs out of order). Returns the time and
/// version to `rewind` to; the old row then does not give a stretch of its own.
fn late_version<T>(old: &Option<(T, Meta, Stamp)>, versions: &[Change]) -> Option<(Stamp, u32)> {
    let (first, (_, meta, start)) = (versions.first()?, old.as_ref()?);
    let version = first.meta.map_or(0, |m| m.version);
    (time_of(first) < *start && meta.version < version).then(|| (time_of(first), version))
}

/// Take back what the states of versions before `version` claimed from `at`
/// on: a new version covers that time now.
fn rewind<T: Stored + AtticBody>(
    txn: &mut WriteTxn,
    ed: &mut ChunkEditor<AtticRec<T>>,
    id: Id,
    cells: Option<&Vec<(Cell, Stamp)>>,
    at: Stamp,
    version: u32,
) -> Result<()> {
    for (cell, _) in cells.map(|v| v.as_slice()).unwrap_or(&[]) {
        let Some(mut rec) = ed.get(txn, *cell, id)? else {
            continue;
        };
        rec.states.retain_mut(|s| {
            if s.elem.is_none() || s.meta.version >= version {
                return true;
            }
            if s.expires > at {
                s.expires = at;
                s.shape_ended = true;
            }
            s.from < at
        });
        let last = rec.states.iter().map(|s| s.expires).max();
        txn.attic_cell_set(T::KIND, id, *cell, last);
        if last.is_some() {
            ed.insert(txn, rec)?;
        } else {
            ed.remove(txn, *cell, id)?;
        }
    }
    Ok(())
}

/// What is known about a value (a node position, a way box) over time.
pub(crate) struct Spans<V> {
    /// (from, expires, value), sorted, not overlapping.
    pub(crate) spans: Vec<(Stamp, Stamp, V)>,
}

impl<V: PartialEq + Copy> Spans<V> {
    /// The value at `t`. Before the first span the first value applies, as
    /// in C++: history starts with the first version known, which may be
    /// younger than an element referring to it.
    pub(crate) fn at(&self, t: Stamp) -> Option<V> {
        let first = self.spans.first()?;
        if t < first.0 {
            return Some(first.2);
        }
        self.spans.iter().find(|s| s.0 <= t && t < s.1).map(|s| s.2)
    }

    /// Times inside `after < t < before` at which the value changes, with
    /// whether C++ also sees a change there: not for the end of a gap, which
    /// does not leave an attic entry.
    pub(crate) fn changes(&self, after: Stamp, before: Stamp, out: &mut Vec<(Stamp, bool)>) {
        let mut push = |t: Stamp, seen: bool| {
            if after < t && t < before {
                out.push((t, seen));
            }
        };
        for w in self.spans.windows(2) {
            if w[0].1 == w[1].0 {
                if w[0].2 != w[1].2 {
                    push(w[1].0, true);
                }
            } else {
                push(w[0].1, true);
                push(w[1].0, false);
            }
        }
        if let Some(l) = self.spans.last() {
            if l.1 != NOW {
                push(l.1, true);
            }
        }
    }
}

/// Spans of elements from attic records and current rows; `value` extracts
/// what the caller compares, `current` gives the values of current rows.
/// `mark` adds to a value how many states with `shape_ended` came before.
///
/// `settled` tells of elements whose stored history cannot matter, given their
/// latest `expires`: see `settled_since`. Their attic records are not read; the
/// current row stands for the whole stretch.
fn load_spans<T: Stored + AtticBody, V: PartialEq + Copy>(
    txn: &WriteTxn,
    ids: &[Id],
    value: impl Fn(&T) -> V,
    current: &HashMap<Id, V>,
    mark: impl Fn(V, u32) -> V,
    settled: impl Fn(Id, Stamp) -> bool,
) -> Result<HashMap<Id, Spans<V>>> {
    let mut cells = txn.attic_cells(T::KIND, ids)?;
    cells.retain(|id, c| !settled(*id, c.iter().map(|x| x.1).max().unwrap_or(0)));
    // Each chunk is decoded once, without tags, and only what the spans need
    // is kept: a batch of ways spread over a region touches most of the node
    // history, which does not fit in memory as decoded records.
    let pairs: Vec<(Cell, Id)> = cells
        .iter()
        .flat_map(|(id, v)| v.iter().map(move |(c, _)| (*c, *id)))
        .collect();
    let mut found: HashMap<Id, Vec<(Stamp, Stamp, V, bool)>> = HashMap::with_capacity(cells.len());
    for (v, want) in txn.chunks_at(Table::Attic(T::KIND), pairs)? {
        for rec in codec::decode_attic_with::<T>(v, Pick::Ids(&want), false)? {
            let states = found.entry(rec.id).or_default();
            states.extend(rec.states.iter().filter_map(|s| {
                s.elem
                    .as_ref()
                    .map(|e| (s.from, s.expires, value(e), s.shape_ended))
            }));
        }
    }
    // When the current rows of elements with attic records began.
    let positions = txn.cells_of(
        T::KIND,
        &ids.iter()
            .filter(|id| cells.contains_key(id) && current.contains_key(id))
            .copied()
            .collect::<Vec<_>>(),
    )?;
    let mut began: HashMap<Id, i64> = HashMap::with_capacity(positions.len());
    for (v, want) in txn.chunks_at(
        Table::Meta(T::KIND),
        positions.iter().map(|(id, c)| (*c, *id)).collect(),
    )? {
        for m in codec::decode_meta(v, Pick::Ids(&want))? {
            began.insert(m.id, m.meta.timestamp);
        }
    }
    let mut out = HashMap::with_capacity(ids.len());
    for &id in ids {
        let mut states = found.remove(&id).unwrap_or_default();
        states.sort_by_key(|s| (s.0, s.1));
        let mut shape = 0;
        let mut spans: Vec<(Stamp, Stamp, V)> = Vec::with_capacity(states.len() + 1);
        for (from, expires, v, ended) in states {
            spans.push((from, expires, mark(v, shape)));
            shape += ended as u32;
        }
        if let Some(v) = current.get(&id) {
            // Without attic records the current row is all that is known.
            let from = match cells.get(&id) {
                Some(c) => stamp_of(began.get(&id).copied().unwrap_or_default())
                    .max(c.iter().map(|x| x.1).max().unwrap_or(0)),
                None => 0,
            };
            spans.push((from, NOW, mark(*v, shape)));
        }
        out.insert(id, Spans { spans });
    }
    Ok(out)
}

/// Spans of node and way members from the tables written so far, for a load
/// that writes every version of the nodes and ways before the relations
/// (the bulk history import): no history is left out.
pub(crate) fn stored_member_spans(
    txn: &WriteTxn,
    node_ids: &[Id],
    way_ids: &[Id],
) -> Result<(HashMap<Id, Spans<Pt>>, HashMap<Id, Spans<WayShape>>)> {
    let current = super::node_positions(txn, node_ids)?;
    let mut nspans =
        load_spans::<Node, Pt>(txn, node_ids, |n| n.pos, &current, |v, _| v, |_, _| false)?;
    let current: HashMap<Id, WayShape> = way_bboxes(txn, way_ids)?
        .into_iter()
        .map(|(id, geometry)| (id, WayShape { geometry, shape: 0 }))
        .collect();
    let mut wspans = load_spans::<Way, WayShape>(
        txn,
        way_ids,
        |w| WayShape {
            geometry: (w.bbox, !w.missing),
            shape: 0,
        },
        &current,
        |v, shape| WayShape { shape, ..v },
        |_, _| false,
    )?;
    nspans.retain(|_, s| !s.spans.is_empty());
    wspans.retain(|_, s| !s.spans.is_empty());
    Ok((nspans, wspans))
}

/// From when on the history of a node or member can matter: the earliest
/// start of a stretch of an old current row using it, 0 if another stretch
/// does. What happened before the start of an old row was split off then: a
/// change of a node or member touches the elements using it in the same batch.
/// New versions and rewound rows may begin in the past and get all of it.
fn note_use(since: &mut HashMap<Id, Stamp>, id: Id, start: Stamp) {
    let e = since.entry(id).or_insert(start);
    *e = (*e).min(start);
}

/// A stretch of one version: from `start` until before `end` (`NOW`: open).
pub(crate) struct Stretch<T> {
    pub(crate) elem: T,
    meta: Meta,
    pub(crate) start: Stamp,
    end: Stamp,
    /// The stretch of the old current row, not of a new version.
    old: bool,
}

impl<T> Stretch<T> {
    fn member_start(&self, late: Option<(Stamp, u32)>) -> Stamp {
        if self.old && late.is_none() {
            self.start
        } else {
            0
        }
    }
}

/// The stretches of an element with its deletions: the old current row
/// until the first new version, then the new versions.
pub(crate) fn stretches<T: Clone>(
    old: Option<(T, Meta, Stamp)>,
    versions: &[Change],
    elem_of: impl Fn(&Elem) -> Option<T>,
) -> (Vec<Stretch<T>>, Vec<(usize, Stamp, Meta)>) {
    let mut out = Vec::new();
    let mut deletions = Vec::new();
    let first = versions.first().map_or(NOW, time_of);
    if let Some((elem, meta, start)) = old {
        out.push(Stretch {
            elem,
            meta,
            start,
            end: first,
            old: true,
        });
    }
    for (i, c) in versions.iter().enumerate() {
        let (start, meta) = (time_of(c), c.meta.unwrap_or_default());
        if c.delete {
            // `out.len()`: the deletion follows the stretches so far.
            deletions.push((out.len(), start, meta));
        } else if let Some(elem) = elem_of(&c.elem) {
            let end = versions.get(i + 1).map_or(NOW, time_of);
            out.push(Stretch {
                elem,
                meta,
                start,
                end,
                old: false,
            });
        }
    }
    (out, deletions)
}

/// Bounds of the parts of a stretch split at `times` (sorted, inside it).
fn parts(start: Stamp, end: Stamp, times: &[Stamp]) -> Vec<(Stamp, Stamp)> {
    let mut out = Vec::with_capacity(times.len() + 1);
    let mut from = start;
    for &t in times {
        out.push((from, t));
        from = t;
    }
    out.push((from, end));
    out
}

/// Sorted unique change times, and those C++ logs as changes of the element.
fn split_times(mut v: Vec<(Stamp, bool)>) -> (Vec<Stamp>, Vec<Stamp>) {
    v.sort_unstable();
    let logged: Vec<Stamp> = v.iter().filter(|e| e.1).map(|e| e.0).collect();
    let mut times: Vec<Stamp> = v.into_iter().map(|e| e.0).collect();
    times.dedup();
    (times, logged)
}

/// What a relation sees of a member way. The way counts as changed even if
/// its box stays, when one of its nodes moved or its node list changed.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct WayShape {
    pub(crate) geometry: (Rect, bool),
    /// Number of shape changes so far.
    pub(crate) shape: u32,
}

/// Node or member references in the records an attic chunk editor holds
/// decoded before they are written: each state of a way or relation has its
/// own copy of the list, and a batch of a history file holds thousands of
/// states of long routes.
const EDITOR_LIMIT: usize = 20_000_000;

/// States and deletions of one element, each with the cell it is stored in,
/// in the order the batched path stores them.
pub(crate) type Placed<T> = Vec<(Cell, AtticState<T>)>;

fn deletion<T>(at: Stamp, meta: Meta) -> AtticState<T> {
    AtticState {
        from: at,
        expires: at,
        meta,
        elem: None,
        shape_ended: false,
    }
}

/// The states the versions of a node end, and its deletions (in the cell of
/// the state before; `last_cell` if none). `cur` is the current row with the
/// start of its state; returns what is current after the versions. Every
/// version time goes to `changes`.
pub(crate) fn node_states(
    mut cur: Option<(Node, Meta, Stamp)>,
    mut last_cell: Option<Cell>,
    versions: &[Change],
    out: &mut Placed<Node>,
    changes: &mut Vec<Stamp>,
) -> Option<(Node, Meta, Stamp)> {
    for c in versions {
        let at = time_of(c);
        changes.push(at);
        if let Some((n, meta, from)) = cur.take() {
            if from < at {
                out.push((
                    n.cell(),
                    AtticState {
                        from,
                        expires: at,
                        meta,
                        elem: Some(n),
                        shape_ended: false,
                    },
                ));
            }
        }
        match (&c.elem, c.delete) {
            (Elem::Node(n), false) => {
                last_cell = Some(n.cell());
                cur = Some((n.clone(), c.meta.unwrap_or_default(), at));
            }
            _ => {
                if let Some(cell) = last_cell {
                    out.push((cell, deletion(at, c.meta.unwrap_or_default())));
                }
            }
        }
    }
    cur
}

/// Store placed states with their index entries.
fn store<T: Stored + AtticBody>(
    txn: &mut WriteTxn,
    ed: &mut ChunkEditor<AtticRec<T>>,
    id: Id,
    placed: Placed<T>,
) -> Result<()> {
    for (cell, st) in placed {
        add_state(txn, ed, cell, id, st)?;
    }
    Ok(())
}

/// Store the states the new node versions end. Returns the old positions of
/// nodes that were somewhere else between the versions of the batch, even if
/// they end up where they were: their ways have a state for that time.
fn attic_nodes(
    txn: &mut WriteTxn,
    nodes: &BTreeMap<Id, Vec<Change>>,
    data: &mut ElemEditor<Node>,
) -> Result<Vec<(Id, Pt)>> {
    let ids: Vec<Id> = nodes.keys().copied().collect();
    let mut old: HashMap<Id, (Node, Meta, Stamp)> = current_rows(txn, &ids, data)?;
    let cells = txn.attic_cells(Kind::Node, &ids)?;
    let mut ed: ChunkEditor<AtticRec<Node>> = ChunkEditor::new(Table::Attic(Kind::Node));
    let mut moved = Vec::new();
    let (mut placed, mut changes) = (Vec::new(), Vec::new());
    for (&id, versions) in nodes {
        let cur = old.remove(&id);
        if let Some(pos) = cur.as_ref().map(|c| c.0.pos) {
            if versions
                .iter()
                .any(|c| matches!(&c.elem, Elem::Node(n) if !c.delete && n.pos != pos))
            {
                moved.push((id, pos));
            }
        }
        let last_cell = cur
            .as_ref()
            .map(|c| c.0.cell())
            .or_else(|| latest_cell(cells.get(&id)));
        node_states(cur, last_cell, versions, &mut placed, &mut changes);
        for t in changes.drain(..) {
            txn.change_add(Kind::Node, t, id);
        }
        store(txn, &mut ed, id, std::mem::take(&mut placed))?;
    }
    ed.flush(txn)?;
    Ok(moved)
}

/// The states of the stretches of one way, split where its nodes change,
/// and its deletions. Change times C++ logs for the way go to `logged`.
/// Returns the part without an end with its geometry: the current row.
pub(crate) fn way_states(
    st: &[Stretch<Way>],
    dels: &[(usize, Stamp, Meta)],
    mut last_cell: Option<Cell>,
    spans: &HashMap<Id, Spans<Pt>>,
    out: &mut Placed<Way>,
    logged: &mut Vec<Stamp>,
) -> Option<(Stamp, Way)> {
    let mut open = None;
    let mut di = 0;
    for (i, s) in st.iter().enumerate() {
        while di < dels.len() && dels[di].0 <= i {
            if let Some(cell) = last_cell {
                out.push((cell, deletion(dels[di].1, dels[di].2)));
            }
            di += 1;
        }
        let mut events = Vec::new();
        for n in &s.elem.nodes {
            if let Some(sp) = spans.get(n) {
                sp.changes(s.start, s.end, &mut events);
            }
        }
        let (times, l) = split_times(events);
        logged.extend(l);
        // At the end of the stretch the shape stays if the next version
        // follows at once with the same nodes: a change of tags.
        let same_next = st
            .get(i + 1)
            .is_some_and(|n| n.start == s.end && n.elem.nodes == s.elem.nodes);
        for (from, to) in parts(s.start, s.end, &times) {
            let mut w = s.elem.clone();
            (w.bbox, w.missing) = way_geometry(&w, |n| spans.get(&n).and_then(|sp| sp.at(from)));
            last_cell = Some(w.cell());
            if to != NOW && from < to {
                let shape_ended = to != s.end || !same_next;
                out.push((
                    w.cell(),
                    AtticState {
                        from,
                        expires: to,
                        meta: s.meta,
                        elem: Some(w),
                        shape_ended,
                    },
                ));
            } else if to == NOW {
                open = Some((from, w));
            }
        }
    }
    for d in &dels[di..] {
        if let Some(cell) = last_cell {
            out.push((cell, deletion(d.1, d.2)));
        }
    }
    open
}

/// Store the states of ways. Returns the ways with a late version and its
/// time: relations using them were split with what is outdated now.
fn attic_ways(
    txn: &mut WriteTxn,
    ways: &BTreeMap<Id, Vec<Change>>,
    touched: &BTreeSet<Id>,
    data: &mut ElemEditor<Way>,
    nodes: &BTreeMap<Id, Vec<Change>>,
) -> Result<HashMap<Id, Stamp>> {
    let ids: Vec<Id> = ways
        .keys()
        .chain(touched)
        .copied()
        .collect::<BTreeSet<Id>>()
        .into_iter()
        .collect();
    let mut old: HashMap<Id, (Way, Meta, Stamp)> = current_rows(txn, &ids, data)?;
    let cells = txn.attic_cells(Kind::Way, &ids)?;
    let mut work = Vec::with_capacity(ids.len());
    let mut since = HashMap::new();
    for &id in &ids {
        let versions = ways.get(&id).map(|v| v.as_slice()).unwrap_or(&[]);
        let mut row = old.remove(&id);
        let late = late_version(&row, versions);
        if late.is_some() {
            row = None;
        }
        let (st, dels) = stretches(row, versions, |e| {
            if let Elem::Way(w) = e {
                Some(w.clone())
            } else {
                None
            }
        });
        for stretch in &st {
            let start = stretch.member_start(late);
            for &n in &stretch.elem.nodes {
                note_use(&mut since, n, start);
            }
        }
        for c in versions {
            txn.change_add(Kind::Way, time_of(c), id);
        }
        work.push(History {
            id,
            late,
            stretches: st,
            deletions: dels,
        });
    }
    let spans = changed_node_spans(txn, &since, nodes)?;
    write_way_history(txn, work, &cells, &spans)
}

fn write_way_history(
    txn: &mut WriteTxn,
    work: Vec<History<Way>>,
    cells: &HashMap<Id, Vec<(Cell, Stamp)>>,
    spans: &HashMap<Id, Spans<Pt>>,
) -> Result<HashMap<Id, Stamp>> {
    let mut ed: ChunkEditor<AtticRec<Way>> = ChunkEditor::new(Table::Attic(Kind::Way));
    let mut rewound = HashMap::new();
    let (mut placed, mut logged) = (Vec::new(), Vec::new());
    let mut held = 0;
    for change in work {
        let id = change.id;
        if let Some((at, version)) = change.late {
            rewind(txn, &mut ed, id, cells.get(&id), at, version)?;
            rewound.insert(id, at);
        }
        way_states(
            &change.stretches,
            &change.deletions,
            latest_cell(cells.get(&id)),
            spans,
            &mut placed,
            &mut logged,
        );
        for t in logged.drain(..) {
            txn.change_add(Kind::Way, t, id);
        }
        held += placed
            .iter()
            .map(|(_, st)| 1 + st.elem.as_ref().map_or(0, |w| w.nodes.len()))
            .sum::<usize>();
        store(txn, &mut ed, id, std::mem::take(&mut placed))?;
        if held > EDITOR_LIMIT {
            ed.flush(txn)?;
            held = 0;
        }
    }
    ed.flush(txn)?;
    Ok(rewound)
}

fn attic_rels(
    txn: &mut WriteTxn,
    rels: &BTreeMap<Id, Vec<Change>>,
    touched: &BTreeSet<Id>,
    rewound_ways: &HashMap<Id, Stamp>,
    data: &mut ElemEditor<Relation>,
    nodes: &BTreeMap<Id, Vec<Change>>,
    changed_ways: &[Id],
) -> Result<()> {
    let ids: Vec<Id> = rels
        .keys()
        .chain(touched)
        .copied()
        .collect::<BTreeSet<Id>>()
        .into_iter()
        .collect();
    let mut old: HashMap<Id, (Relation, Meta, Stamp)> = current_rows(txn, &ids, data)?;
    let cells = txn.attic_cells(Kind::Relation, &ids)?;
    let mut work = Vec::with_capacity(ids.len());
    let mut nsince = HashMap::new();
    let mut wsince = HashMap::new();
    for &id in &ids {
        let versions = rels.get(&id).map(Vec::as_slice).unwrap_or_default();
        let change = relation_history(id, old.remove(&id), versions, rewound_ways);
        change.note_members(&mut nsince, &mut wsince);
        for c in versions {
            txn.change_add(Kind::Relation, time_of(c), id);
        }
        work.push(change);
    }
    let nspans = changed_node_spans(txn, &nsince, nodes)?;
    let wspans = changed_way_spans(txn, &wsince, changed_ways)?;
    write_relation_history(txn, work, &cells, &nspans, &wspans)
}

fn write_relation_history(
    txn: &mut WriteTxn,
    work: Vec<History<Relation>>,
    cells: &HashMap<Id, Vec<(Cell, Stamp)>>,
    nspans: &HashMap<Id, Spans<Pt>>,
    wspans: &HashMap<Id, Spans<WayShape>>,
) -> Result<()> {
    let mut ed = ChunkEditor::new(Table::Attic(Kind::Relation));
    let mut held = 0;
    let mut logged = Vec::new();
    for change in work {
        held += change.write(
            txn,
            &mut ed,
            cells.get(&change.id),
            nspans,
            wspans,
            &mut logged,
        )?;
        if held > EDITOR_LIMIT {
            ed.flush(txn)?;
            held = 0;
        }
    }
    ed.flush(txn)
}

struct History<T> {
    id: Id,
    late: Option<(Stamp, u32)>,
    stretches: Vec<Stretch<T>>,
    deletions: Vec<(usize, Stamp, Meta)>,
}

fn relation_history(
    id: Id,
    mut row: Option<(Relation, Meta, Stamp)>,
    versions: &[Change],
    rewound_ways: &HashMap<Id, Stamp>,
) -> History<Relation> {
    let mut late = late_version(&row, versions);
    if late.is_some() {
        row = None;
    }
    // A member way got a late version: split the old row anew from there.
    if let Some((rel, meta, start)) = &mut row {
        let t = rel
            .members
            .iter()
            .filter(|m| m.mtype == ElemType::Way)
            .filter_map(|m| rewound_ways.get(&m.id))
            .min();
        if let Some(t) = t
            .map(|t| (*t).max(stamp_of(meta.timestamp)))
            .filter(|t| t < start)
        {
            *start = t;
            late = Some((t, meta.version + 1));
        }
    }
    let (st, dels) = stretches(row, versions, |e| {
        if let Elem::Relation(r) = e {
            Some(r.clone())
        } else {
            None
        }
    });
    History {
        id,
        late,
        stretches: st,
        deletions: dels,
    }
}

impl History<Relation> {
    fn note_members(&self, nsince: &mut HashMap<Id, Stamp>, wsince: &mut HashMap<Id, Stamp>) {
        for s in &self.stretches {
            let start = s.member_start(self.late);
            for m in &s.elem.members {
                match m.mtype {
                    ElemType::Node => note_use(nsince, m.id, start),
                    ElemType::Way => note_use(wsince, m.id, start),
                    _ => {}
                }
            }
        }
    }

    fn write(
        &self,
        txn: &mut WriteTxn,
        ed: &mut ChunkEditor<AtticRec<Relation>>,
        cells: Option<&Vec<(Cell, Stamp)>>,
        nspans: &HashMap<Id, Spans<Pt>>,
        wspans: &HashMap<Id, Spans<WayShape>>,
        logged: &mut Vec<Stamp>,
    ) -> Result<usize> {
        let id = self.id;
        let mut placed = Vec::new();
        if let Some((at, version)) = self.late {
            rewind(txn, ed, id, cells, at, version)?;
        }
        rel_states(
            &self.stretches,
            &self.deletions,
            latest_cell(cells),
            nspans,
            wspans,
            &mut placed,
            logged,
        );
        for t in logged.drain(..) {
            txn.change_add(Kind::Relation, t, id);
        }
        for (_, s) in &placed {
            for m in s.elem.iter().flat_map(|r| r.members.iter()) {
                txn.attic_relmember_add(m.mtype, m.id, id);
            }
        }
        let held = placed
            .iter()
            .map(|(_, st)| 1 + st.elem.as_ref().map_or(0, |r| r.members.len()))
            .sum();
        store(txn, ed, id, placed)?;
        Ok(held)
    }
}

fn member_ids(since: &HashMap<Id, Stamp>) -> Vec<Id> {
    let mut ids: Vec<_> = since.keys().copied().collect();
    ids.sort_unstable();
    ids
}

fn changed_node_spans(
    txn: &WriteTxn,
    nsince: &HashMap<Id, Stamp>,
    nodes: &BTreeMap<Id, Vec<Change>>,
) -> Result<HashMap<Id, Spans<Pt>>> {
    let node_ids = member_ids(nsince);
    let current = super::node_positions(txn, &node_ids)?;
    load_spans::<Node, Pt>(
        txn,
        &node_ids,
        |n| n.pos,
        &current,
        |v, _| v,
        |id, last| !nodes.contains_key(&id) && nsince.get(&id).is_some_and(|s| last <= *s),
    )
}

fn changed_way_spans(
    txn: &WriteTxn,
    wsince: &HashMap<Id, Stamp>,
    changed_ways: &[Id],
) -> Result<HashMap<Id, Spans<WayShape>>> {
    let way_ids = member_ids(wsince);
    let batch_ways: std::collections::HashSet<Id> = changed_ways.iter().copied().collect();
    let current: HashMap<Id, WayShape> = way_bboxes(txn, &way_ids)?
        .into_iter()
        .map(|(id, geometry)| (id, WayShape { geometry, shape: 0 }))
        .collect();
    load_spans::<Way, WayShape>(
        txn,
        &way_ids,
        |w| WayShape {
            geometry: (w.bbox, !w.missing),
            shape: 0,
        },
        &current,
        |v, shape| WayShape { shape, ..v },
        |id, last| !batch_ways.contains(&id) && wsince.get(&id).is_some_and(|s| last <= *s),
    )
}

/// The states of the stretches of one relation, split where its node and
/// way members change, and its deletions. Change times C++ logs for the
/// relation go to `logged`. Returns the part without an end: the current row.
pub(crate) fn rel_states(
    st: &[Stretch<Relation>],
    dels: &[(usize, Stamp, Meta)],
    mut last_cell: Option<Cell>,
    nspans: &HashMap<Id, Spans<Pt>>,
    wspans: &HashMap<Id, Spans<WayShape>>,
    out: &mut Placed<Relation>,
    logged: &mut Vec<Stamp>,
) -> Option<(Stamp, Relation)> {
    let mut open = None;
    let mut di = 0;
    for (i, s) in st.iter().enumerate() {
        while di < dels.len() && dels[di].0 <= i {
            if let Some(cell) = last_cell {
                out.push((cell, deletion(dels[di].1, dels[di].2)));
            }
            di += 1;
        }
        let mut events = Vec::new();
        for m in &s.elem.members {
            match m.mtype {
                ElemType::Node => {
                    if let Some(sp) = nspans.get(&m.id) {
                        sp.changes(s.start, s.end, &mut events);
                    }
                }
                ElemType::Way => {
                    if let Some(sp) = wspans.get(&m.id) {
                        sp.changes(s.start, s.end, &mut events);
                    }
                }
                _ => {}
            }
        }
        let (times, l) = split_times(events);
        logged.extend(l);
        for (from, to) in parts(s.start, s.end, &times) {
            let mut r = s.elem.clone();
            (r.bbox, r.spatial) = relation_geometry(
                &r,
                |n| nspans.get(&n).and_then(|sp| sp.at(from)),
                |w| {
                    wspans
                        .get(&w)
                        .and_then(|sp| sp.at(from))
                        .map(|s| s.geometry)
                },
            );
            last_cell = Some(r.cell());
            if to != NOW && from < to {
                out.push((
                    r.cell(),
                    AtticState {
                        from,
                        expires: to,
                        meta: s.meta,
                        elem: Some(r),
                        shape_ended: false,
                    },
                ));
            } else if to == NOW {
                open = Some((from, r));
            }
        }
    }
    for d in &dels[di..] {
        if let Some(cell) = last_cell {
            out.push((cell, deletion(d.1, d.2)));
        }
    }
    open
}

/// Apply a batch of changes, keeping what they replace. All versions of an
/// element in a batch count; they may mix types.
pub fn apply(txn: &mut WriteTxn, changes: Vec<Change>) -> Result<Stats> {
    let mut stats = Stats::default();
    let (mut nodes, mut ways, mut rels) = (Vec::new(), Vec::new(), Vec::new());
    for c in changes {
        let Some(m) = &c.meta.filter(|m| m.timestamp != 0) else {
            anyhow::bail!(
                "element {} does not have a timestamp, which attic data needs",
                c.elem.id()
            );
        };
        txn.set_user(m.uid, c.user.as_deref().unwrap_or(""))?;
        match &c.elem {
            Elem::Node(_) => nodes.push(c),
            Elem::Way(_) => ways.push(c),
            Elem::Relation(_) => rels.push(c),
        }
    }
    let (nodes, ways, rels) = (by_id(nodes), by_id(ways), by_id(rels));

    let mut node_ed = ElemEditor::new();
    let moved_between = attic_nodes(txn, &nodes, &mut node_ed)?;
    let mut done = apply_nodes(txn, last_versions(&nodes), &mut stats, node_ed)?;
    done.moved.extend(moved_between);
    txn.flush_indexes()?;

    let touched_ways = ways_to_touch(txn, &done)?;
    let mut way_ed = ElemEditor::new();
    let rewound_ways = attic_ways(txn, &ways, &touched_ways, &mut way_ed, &nodes)?;
    let changed_ways = apply_ways(txn, last_versions(&ways), touched_ways, &mut stats, way_ed)?;
    txn.flush_indexes()?;

    let touched_rels = rels_to_touch(txn, &done, &changed_ways)?;
    let mut rel_ed = ElemEditor::new();
    attic_rels(
        txn,
        &rels,
        &touched_rels,
        &rewound_ways,
        &mut rel_ed,
        &nodes,
        &changed_ways,
    )?;
    apply_rels(txn, last_versions(&rels), touched_rels, &mut stats, rel_ed)?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(id: Id, version: u32, timestamp: i64, delete: bool) -> Change {
        let node = Node {
            id,
            pos: Pt { y: 1, x: 1 },
            tags: Tags::new(),
            expires: NOW,
        };
        Change {
            elem: Elem::Node(node),
            delete,
            meta: Some(Meta {
                version,
                timestamp,
                changeset: 1,
                uid: 1,
            }),
            user: None,
        }
    }

    #[test]
    fn versions_keep_their_order_and_later_ones_replace_older_times() {
        let m = by_id(vec![
            change(5, 2, 20, false),
            change(5, 1, 10, false),
            change(7, 1, 10, false),
        ]);
        assert_eq!(
            m[&5]
                .iter()
                .map(|c| c.meta.unwrap().version)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        // Version 3 is not later than version 2: it takes its place.
        let m = by_id(vec![
            change(5, 1, 10, false),
            change(5, 2, 30, false),
            change(5, 3, 20, false),
        ]);
        assert_eq!(
            m[&5]
                .iter()
                .map(|c| c.meta.unwrap().version)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
    }

    #[test]
    fn spans_answer_for_any_time() {
        let s = Spans {
            spans: vec![(10, 20, 1), (20, 30, 2), (40, NOW, 3)],
        };
        assert_eq!(
            s.at(5),
            Some(1),
            "before the first span the first value holds"
        );
        assert_eq!(s.at(10), Some(1));
        assert_eq!(s.at(20), Some(2));
        assert_eq!(s.at(35), None, "a gap: the element was deleted");
        assert_eq!(s.at(40), Some(3));
        let mut v = Vec::new();
        s.changes(0, NOW, &mut v);
        assert_eq!(v, vec![(20, true), (30, true), (40, false)]);
        let mut v = Vec::new();
        s.changes(20, 40, &mut v);
        assert_eq!(v, vec![(30, true)], "bounds are exclusive");
    }

    #[test]
    fn equal_values_are_no_change() {
        let s = Spans {
            spans: vec![(10, 20, 1), (20, NOW, 1)],
        };
        let mut v = Vec::new();
        s.changes(0, NOW, &mut v);
        assert!(v.is_empty());
    }

    #[test]
    fn a_stretch_splits_at_change_times() {
        assert_eq!(parts(10, 40, &[20, 30]), vec![(10, 20), (20, 30), (30, 40)]);
        assert_eq!(parts(10, NOW, &[]), vec![(10, NOW)]);
        let (times, logged) = split_times(vec![(30, false), (20, true), (20, true), (30, true)]);
        assert_eq!(times, vec![20, 30]);
        assert_eq!(logged, vec![20, 20, 30]);
    }
}

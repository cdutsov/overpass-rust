//! Comparing sets at two times for `[diff:]`, `[adiff:]` and `compare`: a port
//! of `Set_Comparison` (`data/set_comparison.cc`) and `data/diff_set.cc`.

use super::set::{Derived, HasId, Set};
use super::eval::rhr::cpp_sort;
use super::print::{clip_member_way, clip_way, cpp_way_positions, inside_clip, way_geom};
use super::{Engine, Held, Kept, geom::way_vertices_by_state};
use crate::geo::{BBox, Pt};
use crate::model::*;
use crate::output::flags::*;
use crate::output::{DGeom, GeomOut, Item, LatLon, MemberGeom, MetaOut, TagList, calc_bounds, combine_bounds};
use crate::ql::ast::{Expr, OutOpts, Stmt};
use crate::update::Stored;
use anyhow::Result;
use rustc_hash::FxHashMap as HashMap;
use std::cmp::Ordering;
use std::io::Write;
use std::rc::Rc;

/// What `out` and `compare` do (`Diff_Action`). The action of a block
/// follows the statement that runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Positive,
    CollectLhs,
    CollectRhs { deletions: bool },
    ShowOld,
    ShowNew,
}

impl Action {
    /// The `<action>` around each element printed by `out`.
    pub fn element_frame(self) -> Option<&'static str> {
        match self {
            Action::ShowOld => Some("show_initial"),
            Action::ShowNew => Some("show_final"),
            _ => None,
        }
    }
}

/// State of an `out` or `compare` statement between the passes of a diff.
pub struct Comparison {
    lhs: Kept,
    lhs_time: Stamp,
    /// `out` only: it ran more than once in the first pass.
    in_loop: bool,
    /// The left side after the first comparison. C++ keeps it, marks and
    /// all, so that a comparison in a loop goes on from there.
    stored: Option<(LeftSide, Held)>,
}

impl Comparison {
    fn new(lhs: Kept, lhs_time: Stamp) -> Comparison {
        Comparison { lhs, lhs_time, in_loop: false, stored: None }
    }
}

struct LeftSide {
    nodes: Vec<Entry<Node>>,
    ways: Vec<Entry<Way>>,
    rels: Vec<Entry<Relation>>,
}

impl LeftSide {
    fn approx_bytes(&self) -> u64 {
        entries_bytes(&self.nodes) + entries_bytes(&self.ways) + entries_bytes(&self.rels)
    }
}

/// How an element appears on one side of a difference (C++: the index values
/// `0xff` and `0xfd`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Part of the set on this side.
    Present,
    /// Did not exist at the time of this side.
    Absent,
    /// Existed at the time of this side, but not in the set.
    Elsewhere,
}

/// An element with what a comparison needs to know of it.
#[derive(Clone)]
pub struct Entry<T: Compared> {
    pub side: Side,
    pub elem: T,
    pub meta: Meta,
    pub geom: T::Geom,
}

fn entries_bytes<'a, T: Compared + 'a>(v: impl IntoIterator<Item = &'a Entry<T>>) -> u64 {
    v.into_iter().map(|e| e.elem.mem_size().1 + std::mem::size_of::<Meta>() as u64 + T::geom_bytes(&e.geom)).sum()
}

pub type Pair<T> = (Entry<T>, Entry<T>);

/// The differences between two sets.
#[derive(Clone, Default)]
pub struct DiffSet {
    pub nodes: Vec<Pair<Node>>,
    pub ways: Vec<Pair<Way>>,
    pub rels: Vec<Pair<Relation>>,
    pub lhs_derived: Vec<Derived>,
    pub rhs_derived: Vec<Derived>,
}

impl DiffSet {
    /// Memory of the elements, for the memory limit.
    pub fn approx_bytes(&self) -> u64 {
        fn pairs<T: Compared>(v: &[Pair<T>]) -> u64 {
            v.iter().map(|(a, b)| entries_bytes([a, b])).sum()
        }
        let derived: u64 = self.lhs_derived.iter().chain(&self.rhs_derived).map(Derived::approx_bytes).sum();
        pairs(&self.nodes) + pairs(&self.ways) + pairs(&self.rels) + derived
    }
}

/// Element types that can differ.
pub trait Compared: Stored {
    type Geom: Clone + Default + PartialEq + std::fmt::Debug;
    fn geom_bytes(g: &Self::Geom) -> u64;
    /// An element with this id and nothing else.
    fn blank(id: Id) -> Self;
    /// Position or node or member list, and storage index, are the same.
    fn same_shape(&self, o: &Self) -> bool;
    /// Whether `g` is a geometry of all parts of the element, which C++
    /// requires before it compares geometries.
    fn full_geom(&self, g: &Self::Geom) -> bool;
    /// Position of the storage index of the element in C++ iteration.
    fn storage_order(&self) -> (u64, u64);
    fn of_set(s: &Set) -> &Vec<Self>;
    fn of_set_mut(s: &mut Set) -> &mut Vec<Self>;
}

impl Compared for Node {
    type Geom = ();
    fn geom_bytes(_: &()) -> u64 {
        0
    }
    fn blank(id: Id) -> Node {
        Node { id, pos: Pt { y: 0, x: 0 }, tags: Tags::new(), expires: 0 }
    }
    fn same_shape(&self, o: &Node) -> bool {
        self.pos == o.pos
    }
    fn full_geom(&self, _: &()) -> bool {
        false
    }
    fn storage_order(&self) -> (u64, u64) {
        (crate::geo::tile_of(self.pos) as u64, 0)
    }
    fn of_set(s: &Set) -> &Vec<Node> {
        &s.nodes
    }
    fn of_set_mut(s: &mut Set) -> &mut Vec<Node> {
        &mut s.nodes
    }
}

impl Compared for Way {
    type Geom = Vec<Option<Pt>>;
    fn geom_bytes(g: &Self::Geom) -> u64 {
        std::mem::size_of_val(&**g) as u64
    }
    fn blank(id: Id) -> Way {
        Way { id, nodes: Vec::new(), tags: Tags::new(), bbox: crate::geo::Rect::EMPTY, idx: 0xfd, missing: false, expires: 0 }
    }
    fn same_shape(&self, o: &Way) -> bool {
        self.idx == o.idx && self.nodes == o.nodes
    }
    fn full_geom(&self, g: &Self::Geom) -> bool {
        g.len() == self.nodes.len()
    }
    fn storage_order(&self) -> (u64, u64) {
        let (a, b) = crate::geo::cpp_index_order(self.idx);
        (a as u64, b as u64)
    }
    fn of_set(s: &Set) -> &Vec<Way> {
        &s.ways
    }
    fn of_set_mut(s: &mut Set) -> &mut Vec<Way> {
        &mut s.ways
    }
}

impl Compared for Relation {
    type Geom = Vec<Vec<Option<Pt>>>;
    fn geom_bytes(g: &Self::Geom) -> u64 {
        std::mem::size_of_val(&**g) as u64 + g.iter().map(|m| std::mem::size_of_val(&**m) as u64).sum::<u64>()
    }
    fn blank(id: Id) -> Relation {
        Relation { id, members: Vec::new(), tags: Tags::new(), bbox: crate::geo::Rect::EMPTY, idx: 0xfd, spatial: false, expires: 0 }
    }
    fn same_shape(&self, o: &Relation) -> bool {
        self.idx == o.idx && self.members == o.members
    }
    fn full_geom(&self, g: &Self::Geom) -> bool {
        g.len() == self.members.len()
    }
    fn storage_order(&self) -> (u64, u64) {
        let (a, b) = crate::geo::cpp_index_order(self.idx);
        (a as u64, b as u64)
    }
    fn of_set(s: &Set) -> &Vec<Relation> {
        &s.rels
    }
    fn of_set_mut(s: &mut Set) -> &mut Vec<Relation> {
        &mut s.rels
    }
}

/// Elements of a set that count at the read time, optionally only those
/// with an id in `ids` (sorted): attic elements do not count at `NOW`. In
/// C++ iteration order: current elements first, by storage index.
fn selected<'a, T: Compared>(s: &'a Set, now: bool, ids: Option<&[Id]>) -> Vec<&'a T> {
    let mut v: Vec<&T> = T::of_set(s).iter().filter(|e| !(now && e.expires() != NOW) && ids.is_none_or(|l| l.binary_search(&e.id()).is_ok())).collect();
    v.sort_by_key(|e| (e.expires() != NOW, e.storage_order(), e.id()));
    v
}

/// `std::binary_search` on a list that may be unsorted: C++ asks it of the
/// ids that appeared in the result, which come in storage order. An id can
/// be missed then, and for a byte-identical result it has to be.
fn cpp_binary_search(ids: &[Id], id: Id) -> bool {
    let (mut first, mut len) = (0, ids.len());
    while len > 0 {
        let half = len >> 1;
        if ids[first + half] < id {
            first += half + 1;
            len -= half + 1;
        } else {
            len = half;
        }
    }
    first < ids.len() && id >= ids[first]
}

/// The sides of the elements of a set that do not exist on the other side
/// yet: sorted like the C++ `With_Context` types.
fn sort_entries<T: Compared>(v: &mut [Entry<T>]) {
    v.sort_by_key(|e| (e.elem.id(), e.meta.version));
}

fn sort_pairs<T: Compared>(v: &mut [Pair<T>]) {
    v.sort_by_key(|(a, b)| (a.elem.id(), a.meta.version, b.elem.id(), b.meta.version));
}

/// Compare the right side with the left one (`compare_item`). Entries of
/// `lhs` that found a partner are marked `Absent`.
fn compare_entries<T: Compared>(lhs: &mut [Entry<T>], rhs: Vec<Entry<T>>, out: &mut Vec<Pair<T>>) {
    for r in rhs {
        let id = r.elem.id();
        let i = lhs.partition_point(|l| l.elem.id() < id);
        match lhs.get_mut(i).filter(|l| l.elem.id() == id) {
            None => out.push((Entry { side: Side::Absent, elem: T::blank(id), meta: Meta::default(), geom: T::Geom::default() }, r)),
            Some(l) => {
                let differs = l.side != Side::Present
                    || !l.elem.same_shape(&r.elem)
                    || (r.elem.full_geom(&r.geom) && l.geom != r.geom)
                    || l.elem.tags() != r.elem.tags()
                    || l.meta.timestamp != r.meta.timestamp;
                if differs {
                    out.push((l.clone(), r));
                }
                l.side = Side::Absent;
            }
        }
    }
}

fn dgeom_center(g: &DGeom) -> Option<LatLon> {
    g.center()
}

fn compare_points(a: &[LatLon], b: &[LatLon]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for (p, q) in a.iter().zip(b) {
        match p.partial_cmp(q) {
            Some(Ordering::Equal) | None => {}
            Some(o) => return o,
        }
    }
    Ordering::Equal
}

/// `compare_geometry` of `set_comparison.cc`.
fn compare_geometry(l: &DGeom, r: &DGeom) -> Ordering {
    match (dgeom_center(l), dgeom_center(r)) {
        (Some(a), Some(b)) => match a.partial_cmp(&b) {
            Some(Ordering::Equal) | None => {}
            Some(o) => return o,
        },
        (Some(_), None) => return Ordering::Less,
        (None, Some(_)) => return Ordering::Greater,
        (None, None) => {}
    }
    match (l.components(), r.components()) {
        (Some(a), Some(b)) => {
            if a.len() != b.len() {
                return a.len().cmp(&b.len());
            }
            for (p, q) in a.iter().zip(b) {
                let o = compare_geometry(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            return Ordering::Equal;
        }
        (Some(_), None) => return Ordering::Greater,
        (None, Some(_)) => return Ordering::Less,
        (None, None) => {}
    }
    match (l.line(), r.line()) {
        (Some(a), Some(b)) => return compare_points(&a, &b),
        (Some(_), None) => return Ordering::Less,
        (None, Some(_)) => return Ordering::Greater,
        (None, None) => {}
    }
    match (l.multiline(), r.multiline()) {
        (Some(a), Some(b)) => {
            if a.len() != b.len() {
                return a.len().cmp(&b.len());
            }
            for (p, q) in a.iter().zip(&b) {
                let o = compare_points(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// `Derived_Structure_Handle::operator<`, as an ordering.
fn compare_derived(l: &Derived, r: &Derived) -> Ordering {
    let center = |d: &Derived| d.geom.as_ref().and_then(dgeom_center);
    match (center(l), center(r)) {
        (Some(a), Some(b)) => match a.partial_cmp(&b) {
            Some(Ordering::Equal) | None => {}
            Some(o) => return o,
        },
        (Some(_), None) => return Ordering::Less,
        (None, Some(_)) => return Ordering::Greater,
        (None, None) => {}
    }
    match (&l.geom, &r.geom) {
        (Some(a), Some(b)) => {
            let o = compare_geometry(a, b);
            if o != Ordering::Equal {
                return o;
            }
        }
        (Some(_), None) => return Ordering::Less,
        (None, Some(_)) => return Ordering::Greater,
        (None, None) => {}
    }
    let links = |t: &(String, String)| t.0 == "_next" || t.0 == "_previous";
    let (mut i, mut j) = (0, 0);
    while i < l.tags.len() && j < r.tags.len() {
        if l.tags[i] == r.tags[j] {
            i += 1;
            j += 1;
        } else if links(&l.tags[i]) {
            i += 1;
        } else if links(&r.tags[j]) {
            j += 1;
        } else {
            return l.tags[i].cmp(&r.tags[j]);
        }
    }
    while i < l.tags.len() && links(&l.tags[i]) {
        i += 1;
    }
    while j < r.tags.len() && links(&r.tags[j]) {
        j += 1;
    }
    if j < r.tags.len() {
        Ordering::Less
    } else if i < l.tags.len() {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// `compute_deriveds`: derived elements present on one side only.
fn diff_derived(lhs: &[Derived], rhs: &[Derived], out: &mut DiffSet) {
    let mut l: Vec<&Derived> = lhs.iter().collect();
    let mut r: Vec<&Derived> = rhs.iter().collect();
    // Elements that compare equal cancel out in the order of `std::sort`.
    let less = |a: &&Derived, b: &&Derived| compare_derived(a, b) == Ordering::Less;
    cpp_sort(&mut l, &less);
    cpp_sort(&mut r, &less);
    let (mut i, mut j) = (0, 0);
    while i < l.len() && j < r.len() {
        match compare_derived(l[i], r[j]) {
            Ordering::Less => {
                out.lhs_derived.push(l[i].clone());
                i += 1;
            }
            Ordering::Greater => {
                out.rhs_derived.push(r[j].clone());
                j += 1;
            }
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    out.lhs_derived.extend(l[i..].iter().map(|d| (*d).clone()));
    out.rhs_derived.extend(r[j..].iter().map(|d| (*d).clone()));
}

/// Box of the valid positions, as `Double_Coords`: through the quantized
/// form, so that a center falls on the coordinate grid.
fn double_coords(pts: impl Iterator<Item = Pt>) -> Option<(f64, f64, f64, f64)> {
    let mut b: Option<(f64, f64, f64, f64)> = None;
    for p in pts {
        let (lat, lon) = (p.lat(), p.lon());
        b = Some(match b {
            None => (lat, lon, lat, lon),
            Some(c) => (c.0.min(lat), c.1.min(lon), c.2.max(lat), c.3.max(lon)),
        });
    }
    b
}

/// Geometry of a box only, for `bb` and `center`.
fn box_geom(b: Option<(f64, f64, f64, f64)>, fl: u32) -> GeomOut {
    let mut g = GeomOut::default();
    let Some(b) = b else { return g };
    if fl & BOUNDS != 0 {
        let lo = Pt::from_ll(b.0, b.1);
        let hi = Pt::from_ll(b.2, b.3);
        g.bounds = Some((lo.lat(), lo.lon(), hi.lat(), hi.lon()));
    } else if fl & CENTER != 0 {
        let c = Pt::from_ll((b.0 + b.2) / 2.0, (b.1 + b.3) / 2.0);
        g.center = Some((c.lat(), c.lon()));
    }
    g
}

fn way_out(g: &[Option<Pt>], fl: u32) -> GeomOut {
    if fl & GEOMETRY != 0 && !g.is_empty() {
        return way_geom(g, fl, None);
    }
    box_geom(double_coords(g.iter().flatten().copied()), fl)
}

fn rel_out(r: &Relation, g: &[Vec<Option<Pt>>], fl: u32) -> GeomOut {
    if fl & GEOMETRY == 0 {
        // Unlike ways, relations without any position get the box of the
        // position that stands for none.
        let none = Pt { y: 0, x: 0 };
        let b = double_coords(g.iter().flatten().flatten().copied()).unwrap_or((none.lat(), none.lon(), none.lat(), none.lon()));
        return box_geom(Some(b), fl);
    }
    let ll = |p: &Option<Pt>| p.map(|q| (q.lat(), q.lon()));
    let mut out = GeomOut::default();
    let mut parts = Vec::new();
    let mut members = Vec::with_capacity(g.len());
    for (i, m) in g.iter().enumerate() {
        let pts: Vec<Option<LatLon>> = m.iter().map(ll).collect();
        let valid: Vec<LatLon> = pts.iter().flatten().copied().collect();
        if let Some(b) = calc_bounds(valid.iter()) {
            parts.push(b);
        }
        members.push(match r.members.get(i).map(|x| x.mtype) {
            Some(ElemType::Node) => MemberGeom::Node(pts.first().copied().flatten()),
            Some(ElemType::Way) => MemberGeom::Way(pts),
            _ => MemberGeom::Relation,
        });
    }
    out.bounds = combine_bounds(&parts);
    out.center = out.bounds.map(|b| crate::output::bounds_center(&b));
    out.members = Some(members);
    out
}

impl<'s, W: Write> Engine<'s, W> {
    fn node_entries(&self, s: &Set, ids: Option<&[Id]>) -> Result<Vec<Entry<Node>>> {
        let elems = selected::<Node>(s, self.f.time() == NOW, ids);
        let metas = self.f.metas_of(&elems)?;
        Ok(elems.into_iter().map(|n| Entry { side: Side::Present, elem: n.clone(), meta: metas.get(&(n.id, n.expires)).copied().unwrap_or_default(), geom: () }).collect())
    }

    fn way_entries(&self, s: &Set, ids: Option<&[Id]>, clip: Option<&BBox>) -> Result<Vec<Entry<Way>>> {
        let elems = selected::<Way>(s, self.f.time() == NOW, ids);
        let metas = self.f.metas_of(&elems)?;
        let mut verts = way_vertices_by_state(&self.f, &elems)?;
        Ok(elems
            .into_iter()
            .map(|w| {
                let v = cpp_way_positions(verts.remove(&(w.id, w.expires)).unwrap_or_default(), w.idx);
                let geom = match clip {
                    Some(b) => clip_way(&v, b),
                    None => v,
                };
                // Only a geometry with every vertex is kept.
                let geom = if geom.len() == w.nodes.len() { geom } else { Vec::new() };
                Entry { side: Side::Present, elem: w.clone(), meta: metas.get(&(w.id, w.expires)).copied().unwrap_or_default(), geom }
            })
            .collect())
    }

    fn rel_entries(&self, s: &Set, ids: Option<&[Id]>, clip: Option<&BBox>) -> Result<Vec<Entry<Relation>>> {
        let elems = selected::<Relation>(s, self.f.time() == NOW, ids);
        let metas = self.f.metas_of(&elems)?;
        let (npos, wverts) = self.member_geometry(&elems)?;
        elems
            .into_iter()
            .map(|r| {
                let geom = r
                    .members
                    .iter()
                    .map(|m| match m.mtype {
                        ElemType::Node => vec![npos.get(&m.id).copied().filter(|p| clip.is_none_or(|b| inside_clip(*p, b)))],
                        ElemType::Way => {
                            let v = wverts.get(&m.id).map(|(_, v)| v.clone()).unwrap_or_default();
                            match clip {
                                Some(b) => clip_member_way(&v, b),
                                None => v,
                            }
                        }
                        _ => Vec::new(),
                    })
                    .collect();
                // members share the ways read above, each has a copy here
                if let Some(m) = &self.f.limits.mem {
                    m.add(0, Relation::geom_bytes(&geom))?;
                }
                Ok(Entry { side: Side::Present, elem: r.clone(), meta: metas.get(&(r.id, r.expires)).copied().unwrap_or_default(), geom })
            })
            .collect()
    }

    /// Ids that exist at `at`.
    fn existing_at<T: Stored>(&self, ids: &[Id], at: Stamp) -> Result<Vec<Id>> {
        let saved = self.f.time();
        self.f.set_time(at);
        let found = self.f.by_ids::<T>(ids);
        self.f.set_time(saved);
        let mut found: Vec<Id> = found?.iter().map(Stored::id).collect();
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// The latest version of each id by `at`, deletions included.
    fn metas_at<T: Stored>(&self, ids: &[Id], at: Stamp) -> Result<HashMap<Id, Meta>> {
        Ok(self.f.versions::<T>(ids)?.into_iter().filter_map(|(id, v)| v.into_iter().filter(|m| stamp_of(m.timestamp) <= at).max_by_key(|m| m.timestamp).map(|m| (id, m))).collect())
    }

    /// What remains of the left side (`clear_nodes` and its siblings). An
    /// element there may have gone or only left the set at `exists_at`.
    fn finish_pairs<T: Compared>(&self, lhs: &[Entry<T>], out: &mut Vec<Pair<T>>, deletions: bool, exists_at: Stamp) -> Result<()> {
        let blank = |id: Id, side: Side, meta: Meta| Entry { side, elem: T::blank(id), meta, geom: T::Geom::default() };
        let left: Vec<Entry<T>> = lhs.iter().filter(|e| e.side != Side::Absent).cloned().collect();
        if !deletions {
            for e in left {
                let id = e.elem.id();
                out.push((e, blank(id, Side::Absent, Meta::default())));
            }
            sort_pairs(out);
            return Ok(());
        }
        let ids: Vec<Id> = left.iter().map(|e| e.elem.id()).collect();
        let found = self.existing_at::<T>(&ids, exists_at)?;
        let metas = self.metas_at::<T>(&ids, self.diff_to)?;
        for e in left {
            let id = e.elem.id();
            let side = if found.binary_search(&id).is_ok() { Side::Elsewhere } else { Side::Absent };
            out.push((e, blank(id, side, metas.get(&id).copied().unwrap_or_default())));
        }
        let ids: Vec<Id> = out.iter().filter(|p| p.0.side == Side::Absent).map(|p| p.1.elem.id()).collect();
        let found = self.existing_at::<T>(&ids, self.diff_from)?;
        let metas = self.metas_at::<T>(&ids, self.diff_from)?;
        for (a, b) in out.iter_mut().filter(|p| p.0.side == Side::Absent) {
            let id = b.elem.id();
            let seen = cpp_binary_search(&ids, id);
            a.side = if seen && found.binary_search(&id).is_ok() { Side::Elsewhere } else { Side::Absent };
            a.elem = T::blank(id);
            if let Some(m) = metas.get(&id).filter(|_| seen) {
                a.meta = *m;
            }
        }
        sort_pairs(out);
        Ok(())
    }

    /// `out; out;` keeps one set for both, which counts once.
    fn keep_left(&self, set: Rc<Set>) -> Kept {
        match self.comparisons.values().find(|c| Rc::ptr_eq(&c.lhs.set, &set)) {
            Some(c) => c.lhs.clone(),
            None => self.keep(set),
        }
    }

    /// `compare_to_lhs`. With `ids` only these elements (one sorted list per
    /// type) count, and derived elements do not.
    fn compare_sets(&self, c: &mut Comparison, rhs: &Set, clip: Option<&BBox>, ids: Option<[&[Id]; 3]>, deletions: bool) -> Result<DiffSet> {
        // The entries copy both sides, and the pairs copy elements of the entries.
        for side in [&*c.lhs.set, rhs, rhs] {
            self.f.limits.account(&side.nodes)?;
            self.f.limits.account(&side.ways)?;
            self.f.limits.account(&side.rels)?;
        }
        let rhs_time = self.f.time();
        let (n, w, r) = (ids.map(|i| i[0]), ids.map(|i| i[1]), ids.map(|i| i[2]));
        self.f.set_time(c.lhs_time);
        let lhs = (|| Ok::<_, anyhow::Error>((self.node_entries(&c.lhs.set, n)?, self.way_entries(&c.lhs.set, w, clip)?, self.rel_entries(&c.lhs.set, r, clip)?)))();
        self.f.set_time(rhs_time);
        let (ln, lw, lr) = lhs?;
        let mut out = DiffSet::default();
        let mut st = match c.stored.take() {
            None => LeftSide { nodes: ln, ways: lw, rels: lr },
            Some((mut st, _)) => {
                compare_entries(&mut st.nodes, ln, &mut out.nodes);
                compare_entries(&mut st.ways, lw, &mut out.ways);
                compare_entries(&mut st.rels, lr, &mut out.rels);
                st
            }
        };
        sort_entries(&mut st.nodes);
        sort_entries(&mut st.ways);
        sort_entries(&mut st.rels);
        compare_entries(&mut st.nodes, self.node_entries(rhs, n)?, &mut out.nodes);
        self.finish_pairs(&st.nodes, &mut out.nodes, deletions, rhs_time)?;
        compare_entries(&mut st.ways, self.way_entries(rhs, w, clip)?, &mut out.ways);
        self.finish_pairs(&st.ways, &mut out.ways, deletions, rhs_time)?;
        compare_entries(&mut st.rels, self.rel_entries(rhs, r, clip)?, &mut out.rels);
        self.finish_pairs(&st.rels, &mut out.rels, deletions, self.diff_to)?;
        let held = self.hold(st.approx_bytes());
        c.stored = Some((st, held));
        if ids.is_none() {
            diff_derived(&c.lhs.set.derived, &rhs.derived, &mut out);
        }
        Ok(out)
    }

    /// `compare_to_lhs` with an evaluator: elements count if its value
    /// differs between the two sides.
    fn compare_delta(&self, c: &mut Comparison, rhs: &Set, delta: &Expr, deletions: bool) -> Result<DiffSet> {
        let rhs_time = self.f.time();
        self.f.set_time(c.lhs_time);
        let lhs_values = self.eval_elements(&c.lhs.set, delta);
        self.f.set_time(rhs_time);
        let lhs_values = lhs_values?;
        let rhs_values = self.eval_elements(rhs, delta)?;
        let changed: Vec<Vec<Id>> = lhs_values.into_iter().zip(rhs_values).map(|(l, r)| changed_values(l, r)).collect();
        // Elements that did not change are gone from the left side for good.
        let mut lhs = (*c.lhs.set).clone();
        lhs.nodes.retain(|e| changed[0].binary_search(&e.id).is_ok());
        lhs.ways.retain(|e| changed[1].binary_search(&e.id).is_ok());
        lhs.rels.retain(|e| changed[2].binary_search(&e.id).is_ok());
        lhs.nodes.shrink_to_fit();
        lhs.ways.shrink_to_fit();
        lhs.rels.shrink_to_fit();
        c.lhs = self.keep(Rc::new(lhs));
        self.compare_sets(c, rhs, None, Some([&changed[0], &changed[1], &changed[2]]), deletions)
    }

    /// `out` in the two passes of a diff (`Print_Statement::execute_comparison`).
    pub fn print_comparison(&mut self, s: &Stmt, input: &str, opts: &OutOpts) -> Result<()> {
        let deletions = self.action == (Action::CollectRhs { deletions: true });
        if let Some(d) = self.lookup_diff(input) {
            return self.print_diff(&d, opts, deletions);
        }
        let Some(set) = self.lookup(input).cloned() else { return Ok(()) };
        let key = s as *const Stmt as usize;
        if self.action == Action::CollectLhs {
            if let Some(c) = self.comparisons.get_mut(&key) {
                if !c.in_loop {
                    c.in_loop = true;
                    self.report("runtime error: A print statement cannot be executed in a loop in a diff setting.");
                }
                return Ok(());
            }
            self.comparisons.insert(key, Comparison::new(self.keep_left(set), self.f.time()));
            return Ok(());
        }
        let Some(mut c) = self.comparisons.remove(&key) else { return Ok(()) };
        if c.in_loop {
            self.comparisons.insert(key, c);
            return Ok(());
        }
        let d = self.compare_sets(&mut c, &set, opts.geom_bbox.as_ref(), None, deletions);
        self.comparisons.insert(key, c);
        let d = d?;
        self.check_memory(d.approx_bytes())?;
        self.print_diff(&d, opts, deletions)
    }

    /// The `compare` statement.
    pub fn compare(&mut self, s: &Stmt, input: &str, delta: Option<&Expr>, body: &[Stmt]) -> Result<()> {
        let Some(set) = self.lookup(input).cloned() else { return Ok(()) };
        let key = s as *const Stmt as usize;
        match self.action {
            Action::CollectLhs => {
                self.comparisons.insert(key, Comparison::new(self.keep_left(set), self.f.time()));
                self.set(&s.into, Set::default());
            }
            Action::CollectRhs { deletions } => {
                let Some(mut c) = self.comparisons.remove(&key) else { return Ok(()) };
                let d = match delta {
                    Some(e) => self.compare_delta(&mut c, &set, e, deletions),
                    None => self.compare_sets(&mut c, &set, None, None, deletions),
                };
                self.comparisons.insert(key, c);
                let d = d?;
                drop(set);
                let sides = (!body.is_empty()).then(|| [from_set(&d), to_set(&d)].map(|s| self.keep(Rc::new(s))));
                self.set_diff(&s.into, d);
                if let Some([old, new]) = sides {
                    self.reset_mem_budget();
                    self.check_memory(0)?;
                    self.show_side(&s.into, old, Action::ShowOld, self.diff_from, body)?;
                    self.show_side(&s.into, new, Action::ShowNew, self.diff_to, body)?;
                }
            }
            _ => self.set(&s.into, Set::default()),
        }
        Ok(())
    }

    /// Run the block of `compare` on one side of its difference.
    fn show_side(&mut self, name: &str, side: Kept, action: Action, at: Stamp, body: &[Stmt]) -> Result<()> {
        let (saved_action, saved_time) = (self.action, self.f.time());
        let keys = self.set_keys.clone();
        self.push_frame();
        self.action = action;
        self.f.set_time(at);
        drop(side.held);
        self.set_rc(name, side.set);
        let r = self.exec_block(body);
        self.action = saved_action;
        self.f.set_time(saved_time);
        self.set_keys = keys;
        self.drop_frame();
        r
    }

    fn print_side<T: Compared>(&mut self, e: &Entry<T>, fl: u32, geom: &GeomOut, item: Item) -> Result<()> {
        let user = self.f.user_name(e.meta.uid)?;
        let meta = MetaOut { meta: e.meta, user: user.as_deref() };
        self.p.item(&item, fl, geom, Some(&meta))?;
        Ok(())
    }

    fn print_deleted<T: Compared>(&mut self, name: &str, e: &Entry<T>, fl: u32) -> Result<()> {
        let user = self.f.user_name(e.meta.uid)?;
        let meta = MetaOut { meta: e.meta, user: user.as_deref() };
        self.p.deleted_item(name, e.elem.id(), e.side != Side::Absent, fl, &meta)?;
        Ok(())
    }

    /// `print_nodes`, `print_ways`, `print_relations`.
    fn print_pairs<T: Compared>(&mut self, name: &str, pairs: &[Pair<T>], fl: u32, deletions: bool, show: impl Fn(&Entry<T>) -> (GeomOut, u32), item: impl for<'x> Fn(&'x Entry<T>) -> Item<'x>) -> Result<()> {
        for (a, b) in pairs {
            if b.side != Side::Present {
                let (g, f) = show(a);
                self.p.raw("<action type=\"delete\">\n<old>\n");
                self.print_side(a, fl & f, &g, item(a))?;
                if deletions {
                    self.p.raw("</old>\n<new>\n");
                    self.print_deleted(name, b, fl)?;
                    self.p.raw("</new>\n</action>\n");
                } else {
                    self.p.raw("</old>\n</action>\n");
                }
            } else if a.side != Side::Absent {
                let (ga, fa) = show(a);
                let (gb, fb) = show(b);
                self.p.raw("<action type=\"modify\">\n<old>\n");
                self.print_side(a, fl & fa, &ga, item(a))?;
                self.p.raw("</old>\n<new>\n");
                self.print_side(b, fl & fb, &gb, item(b))?;
                self.p.raw("</new>\n</action>\n");
            } else {
                let (g, f) = show(b);
                self.p.raw("<action type=\"create\">\n");
                self.print_side(b, fl & f, &g, item(b))?;
                self.p.raw("</action>\n");
            }
        }
        Ok(())
    }

    /// `print_diff_set`.
    pub fn print_diff(&mut self, d: &DiffSet, o: &OutOpts, deletions: bool) -> Result<()> {
        // `out count` keeps its tags for the count alone.
        let fl = super::print::out_flags(o) & if o.count { !TAGS } else { !0 };
        // A node of which only the id is known does not have a position to show.
        self.print_pairs("node", &d.nodes, fl, deletions, |e| (GeomOut::default(), if e.side == Side::Elsewhere { !ANY_POS } else { !0 }), |e| Item::Node(&e.elem))?;
        self.print_pairs("way", &d.ways, fl, deletions, |e| (way_out(&e.geom, fl), !0), |e| Item::Way(&e.elem))?;
        self.print_pairs("relation", &d.rels, fl, deletions, |e| (rel_out(&e.elem, &e.geom, fl), !0), |e| Item::Relation(&e.elem))?;
        for x in &d.lhs_derived {
            self.p.raw("<action type=\"delete\">\n<old>\n");
            let g = GeomOut { derived: x.geom.clone(), ..Default::default() };
            self.p.item(&Item::Derived { tname: &x.tname, id: x.id, tags: TagList::Pairs(&x.tags) }, fl, &g, None)?;
            self.p.raw("</old>\n</action>\n");
        }
        for x in &d.rhs_derived {
            self.p.raw("<action type=\"create\">\n");
            let g = GeomOut { derived: x.geom.clone(), ..Default::default() };
            self.p.item(&Item::Derived { tname: &x.tname, id: x.id, tags: TagList::Pairs(&x.tags) }, fl, &g, None)?;
            self.p.raw("</action>\n");
        }
        Ok(())
    }
}

/// Ids whose value differs: `eval_rhs_elems` and `clear_elems`.
fn changed_values(mut lhs: Vec<(Id, String)>, rhs: Vec<(Id, String)>) -> Vec<Id> {
    lhs.sort_by_key(|e| e.0);
    let mut out = Vec::new();
    for (id, value) in rhs {
        let i = lhs.partition_point(|e| e.0 < id);
        match lhs.get_mut(i).filter(|e| e.0 == id) {
            None => {
                if !value.is_empty() {
                    out.push(id);
                }
            }
            Some(e) => {
                if value != e.1 {
                    out.push(id);
                }
                e.1.clear();
            }
        }
    }
    out.extend(lhs.into_iter().filter(|e| !e.1.is_empty()).map(|e| e.0));
    out.sort_unstable();
    out
}

/// The set of the old side of a difference (`Diff_Set::make_from_set`).
fn from_set(d: &DiffSet) -> Set {
    fn side<T: Compared + HasId>(v: &[Pair<T>], out: &mut Vec<T>) {
        out.extend(v.iter().filter(|p| p.0.side != Side::Absent).map(|p| p.0.elem.clone()));
        super::set::sort_dedup(out);
    }
    let mut s = Set::default();
    side(&d.nodes, &mut s.nodes);
    side(&d.ways, &mut s.ways);
    side(&d.rels, &mut s.rels);
    s
}

/// The set of the new side of a difference (`Diff_Set::make_to_set`).
fn to_set(d: &DiffSet) -> Set {
    fn side<T: Compared + HasId>(v: &[Pair<T>], out: &mut Vec<T>) {
        out.extend(v.iter().filter(|p| p.1.side == Side::Present).map(|p| p.1.elem.clone()));
        super::set::sort_dedup(out);
    }
    let mut s = Set::default();
    side(&d.nodes, &mut s.nodes);
    side(&d.ways, &mut s.ways);
    side(&d.rels, &mut s.rels);
    s
}

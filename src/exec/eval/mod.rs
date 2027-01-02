//! Evaluators: expressions for `make`, `convert`, `(if:)`, `if`, `for`
//! (docs/spec/evaluators.md).
//!
//! Every value is a string, a geometry or (only for `keys()`) a list of
//! strings. `None` results model the C++ "null task" of aggregators over
//! sets that do not exist.

pub mod geomfn;
pub mod num;
pub mod polygon;

use super::Engine;
use super::query::{Plan, QElem};
use super::set::{Derived, Set, sort_by_place};
use crate::geo::cartesian;
use crate::model::*;
use crate::output::{DGeom, LatLon};
use crate::ql::ast::*;
use anyhow::Result;
use num::{date, dbl, fix, g14, int, pdbl, truthy};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub enum V {
    S(String),
    G(DGeom),
    L(Vec<String>),
}

impl V {
    pub fn into_string(self) -> String {
        match self {
            V::S(s) => s,
            V::L(l) => l.join(";"),
            V::G(_) => "<Opaque_Geometry>".into(),
        }
    }
}

/// An element in evaluation context.
#[derive(Clone, Copy)]
pub enum El<'a> {
    N(&'a Node),
    W(&'a Way),
    R(&'a Relation),
    A(&'a Area),
    D(&'a Derived),
}

impl<'a> El<'a> {
    pub fn add_to(self, s: &mut Set) {
        match self {
            El::N(n) => s.nodes.push(n.clone()),
            El::W(w) => s.ways.push(w.clone()),
            El::R(r) => s.rels.push(r.clone()),
            El::A(a) => s.areas.push(a.clone()),
            El::D(d) => s.derived.push(d.clone()),
        }
    }

    fn copy_bytes(self) -> u64 {
        use super::fetch::MemSize;
        match self {
            El::N(n) => n.mem_size(),
            El::W(w) => w.mem_size(),
            El::R(r) => r.mem_size(),
            El::A(a) => a.mem_size(),
            El::D(d) => d.approx_bytes(),
        }
    }

    /// `key` with the state of the element.
    fn state_key(&self) -> (u8, Id, Stamp) {
        let (kind, id) = self.key();
        let expires = match self {
            El::N(n) => n.expires,
            El::W(w) => w.expires,
            El::R(r) => r.expires,
            _ => NOW,
        };
        (kind, id, expires)
    }

    fn key(&self) -> (u8, Id) {
        match self {
            El::N(n) => (0, n.id),
            El::W(w) => (1, w.id),
            El::R(r) => (2, r.id),
            El::A(a) => (3, a.id),
            El::D(d) => (4, d.id),
        }
    }

    fn tag(&self, k: &str) -> Option<&'a str> {
        match self {
            El::N(n) => n.tags.get(k),
            El::W(w) => w.tags.get(k),
            El::R(r) => r.tags.get(k),
            El::A(a) => a.tags.get(k),
            El::D(d) => d
                .tags
                .iter()
                .find(|(tk, _)| tk == k)
                .map(|(_, v)| v.as_str()),
        }
    }

    fn keys(&self) -> Vec<&'a str> {
        let mut v: Vec<&str> = match self {
            El::N(n) => n.tags.iter().map(|(k, _)| k).collect(),
            El::W(w) => w.tags.iter().map(|(k, _)| k).collect(),
            El::R(r) => r.tags.iter().map(|(k, _)| k).collect(),
            El::A(a) => a.tags.iter().map(|(k, _)| k).collect(),
            El::D(d) => d.tags.iter().map(|(k, _)| k.as_str()).collect(),
        };
        v.sort_unstable();
        v.dedup();
        v
    }

    fn tag_count(&self) -> usize {
        match self {
            El::N(n) => n.tags.len(),
            El::W(w) => w.tags.len(),
            El::R(r) => r.tags.len(),
            El::A(a) => a.tags.len(),
            El::D(d) => d.tags.len(),
        }
    }
}

/// Evaluation context: current element, member position, generic key.
#[derive(Clone, Copy, Default)]
pub struct Cx<'a> {
    pub el: Option<El<'a>>,
    pub pos: Option<usize>,
    pub key: Option<&'a str>,
}

/// The elements of a set by kind, then in the order of `sort_by_place`.
pub fn ordered(s: &Set) -> Vec<El<'_>> {
    let mut out = Vec::with_capacity(s.len());
    let mut nodes: Vec<&Node> = s.nodes.iter().collect();
    sort_by_place(&mut nodes);
    out.extend(nodes.into_iter().map(El::N));
    let mut ways: Vec<&Way> = s.ways.iter().collect();
    sort_by_place(&mut ways);
    out.extend(ways.into_iter().map(El::W));
    let mut rels: Vec<&Relation> = s.rels.iter().collect();
    sort_by_place(&mut rels);
    out.extend(rels.into_iter().map(El::R));
    let mut areas: Vec<&Area> = s.areas.iter().collect();
    sort_by_place(&mut areas);
    out.extend(areas.into_iter().map(El::A));
    out.extend(s.derived.iter().map(El::D));
    out
}

/// Whether an expression calls one of the element functions `names`.
fn calls_any(e: &Expr, names: &[&str]) -> bool {
    match e {
        Expr::Call(name, args) => {
            names.contains(&name.as_str()) || args.iter().any(|a| calls_any(a, names))
        }
        Expr::Agg { args, .. } => args.iter().any(|a| calls_any(a, names)),
        Expr::Unary(_, a) => calls_any(a, names),
        Expr::Binary(_, a, b) => calls_any(a, names) || calls_any(b, names),
        Expr::Ternary(a, b, c) => calls_any(a, names) || calls_any(b, names) || calls_any(c, names),
        _ => false,
    }
}

/// Whether an expression needs metadata of its elements.
fn needs_meta(e: &Expr) -> bool {
    calls_any(e, &["version", "timestamp", "changeset", "uid", "user"])
}

/// Whether an expression needs node positions of its elements.
fn needs_geom(e: &Expr) -> bool {
    calls_any(e, &["geom", "length", "area_size", "lat", "lon", "angle"])
}

const MULTIPLE: &str = "< multiple values found >";

pub struct Evaluator<'e, 's, W: Write> {
    eng: &'e Engine<'s, W>,
    agg_cache: RefCell<FxHashMap<(usize, Option<String>), Option<V>>>,
    meta_cache: RefCell<FxHashMap<(u8, Id, Stamp), Option<Meta>>>,
    geom_cache: RefCell<FxHashMap<(u8, Id, Stamp), DGeom>>,
    /// Member ways of relations, loaded by `prefetch`.
    way_cache: RefCell<FxHashMap<Id, Rc<Way>>>,
    /// Keys of the sets used by `S::=`, computed once per statement.
    set_keys_cache: RefCell<FxHashMap<String, Rc<Vec<String>>>>,
    /// Aggregator sets as they were when the evaluator was created.
    sets: RefCell<FxHashMap<String, Option<Rc<Set>>>>,
    /// Steps of the loops over elements and members (`tick`).
    ticks: std::cell::Cell<u32>,
    /// `lat()` and `lon()` of the node last compared, as numbers (`cmp_fast`).
    node_ll: std::cell::Cell<Option<(Id, f64, f64)>>,
    /// Literals as numbers, by the address of their expression (`cmp_fast`).
    lit_dbl: RefCell<FxHashMap<usize, Option<f64>>>,
    /// Ternary chains over one coordinate, by the address of their first
    /// expression; None for a ternary that is not one (`chain`).
    chains: RefCell<FxHashMap<usize, Option<Rc<Chain>>>>,
}

/// `lat()<t0?a0:(lat()<t1?a1:(... :f))`: ternaries nested in their else
/// branch that compare the same coordinate of a node with literal numbers
/// by the same operator, the numbers in the order in which a comparison
/// that holds makes the following ones hold too (ascending for `<` and
/// `<=`, descending for `>` and `>=`). The first comparison that holds is
/// then found by bisection. Grid statistics bucket nodes with a hundred
/// such levels per coordinate.
struct Chain {
    lat: bool,
    op: BinOp,
    thresholds: Vec<f64>,
    /// The values of the branches `a0 ... f` when all are literals.
    leaves: Option<Vec<String>>,
}

/// `lat()` and `lon()` of a position as the numbers their printed forms
/// read as (`dbl(&fix(.., 7))`), without printing them: a coordinate is a
/// whole number of 1e-7 degrees, its 7 decimals print that number, and the
/// double nearest to k/1e7 is the quotient of the two doubles.
pub(super) fn printed_ll(p: crate::geo::Pt) -> (f64, f64) {
    (
        (p.y as i64 - 910_000_000) as f64 / 1e7,
        p.ilon() as f64 / 1e7,
    )
}

/// Levels from which a chain is searched by bisection.
const CHAIN_MIN: usize = 4;

/// The coordinate, operator and literal of `lat()<1.5`, as `cmp_fast`
/// compares them.
fn coord_test(e: &Expr) -> Option<(bool, BinOp, f64)> {
    let Expr::Binary(op, a, b) = e else {
        return None;
    };
    if !matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
        return None;
    }
    let (Expr::Call(name, args), Expr::Lit(lit)) = (&**a, &**b) else {
        return None;
    };
    let lat = match name.as_str() {
        "lat" => true,
        "lon" => false,
        _ => return None,
    };
    if !args.is_empty() {
        return None;
    }
    let t = dbl(lit)?;
    (!t.is_nan()).then_some((lat, *op, t))
}

fn holds(op: BinOp, x: f64, t: f64) -> bool {
    match op {
        BinOp::Lt => x < t,
        BinOp::Le => x <= t,
        BinOp::Gt => x > t,
        _ => x >= t,
    }
}

impl Chain {
    fn build(e: &Expr) -> Option<Chain> {
        let Expr::Ternary(c, _, _) = e else {
            return None;
        };
        let (lat, op, _) = coord_test(c)?;
        let mut thresholds = Vec::new();
        let mut leaves = Some(Vec::new());
        let mut cur = e;
        while let Expr::Ternary(c, a, b) = cur {
            match coord_test(c) {
                Some((l, o, t))
                    if l == lat
                        && o == op
                        && thresholds.last().is_none_or(|p| {
                            if matches!(op, BinOp::Lt | BinOp::Le) {
                                *p <= t
                            } else {
                                *p >= t
                            }
                        }) =>
                {
                    thresholds.push(t)
                }
                _ => break,
            }
            match (&**a, &mut leaves) {
                (Expr::Lit(v), Some(l)) => l.push(v.clone()),
                _ => leaves = None,
            }
            cur = b;
        }
        if thresholds.len() < CHAIN_MIN {
            return None;
        }
        match (cur, &mut leaves) {
            (Expr::Lit(v), Some(l)) => l.push(v.clone()),
            _ => leaves = None,
        }
        Some(Chain {
            lat,
            op,
            thresholds,
            leaves,
        })
    }
}

#[cfg(test)]
thread_local! {
    /// Ternary chains are evaluated level by level.
    pub static CHAINS_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Ternary chains evaluated by bisection.
    pub static CHAIN_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Bytes of a string held in a list, for the memory limit.
fn held(s: &str) -> u64 {
    (std::mem::size_of::<String>() + s.len()) as u64
}

fn i_str(v: i64) -> String {
    v.to_string()
}

impl<'e, 's, W: Write> Evaluator<'e, 's, W> {
    pub fn new(eng: &'e Engine<'s, W>) -> Self {
        Evaluator {
            eng,
            agg_cache: RefCell::new(FxHashMap::default()),
            meta_cache: RefCell::new(FxHashMap::default()),
            geom_cache: RefCell::new(FxHashMap::default()),
            way_cache: RefCell::new(FxHashMap::default()),
            set_keys_cache: RefCell::new(FxHashMap::default()),
            sets: RefCell::new(FxHashMap::default()),
            ticks: std::cell::Cell::new(0),
            node_ll: std::cell::Cell::new(None),
            lit_dbl: RefCell::new(FxHashMap::default()),
            chains: RefCell::new(FxHashMap::default()),
        }
    }

    /// One step of a loop over elements or members: every 256 steps the
    /// timeout and the cancellation are checked. The loops nest
    /// (`per_member` in `per_member`, an aggregator in `(if:)`), so a
    /// statement can take any number of steps.
    pub fn tick(&self) -> Result<()> {
        let n = self.ticks.get().wrapping_add(1);
        self.ticks.set(n);
        if n & 0xFF == 0 {
            self.eng.check()?;
        }
        Ok(())
    }

    /// Count values an evaluator holds in a list against the memory limit
    /// of the query; `release` them when the list is dropped.
    fn hold(&self, bytes: u64) -> Result<()> {
        match &self.eng.f.limits.mem {
            Some(m) => m.add(bytes),
            None => Ok(()),
        }
    }

    fn release(&self, bytes: u64) {
        if let Some(m) = &self.eng.f.limits.mem {
            m.release(bytes);
        }
    }

    fn set_of(&self, name: &str) -> Option<Rc<Set>> {
        if let Some(s) = self.sets.borrow().get(name) {
            return s.clone();
        }
        let s = self.eng.lookup(name).cloned();
        self.sets.borrow_mut().insert(name.to_string(), s.clone());
        s
    }

    /// Fetch metadata for many elements at once.
    /// Batch-load what the expressions will need for these elements.
    pub fn prefetch<'x>(
        &self,
        els: &[El],
        exprs: impl IntoIterator<Item = &'x Expr>,
    ) -> Result<()> {
        let (mut meta, mut geom) = (false, false);
        for e in exprs {
            meta |= needs_meta(e);
            geom |= needs_geom(e);
        }
        if meta {
            self.prefetch_meta(els)?;
        }
        if geom {
            self.prefetch_geom(els)?;
        }
        Ok(())
    }

    /// Load the node positions of all ways and relation members in one pass.
    fn prefetch_geom(&self, els: &[El]) -> Result<()> {
        let mut nids: Vec<Id> = Vec::new();
        let mut wids: Vec<Id> = Vec::new();
        for el in els {
            match el {
                El::W(w) => nids.extend_from_slice(&w.nodes),
                El::R(r) => {
                    for m in &r.members {
                        match m.mtype {
                            ElemType::Node => nids.push(m.id),
                            ElemType::Way => wids.push(m.id),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if !wids.is_empty() {
            wids.sort_unstable();
            wids.dedup();
            let mut cache = self.way_cache.borrow_mut();
            for w in self.eng.f.by_ids::<Way>(&wids)? {
                nids.extend_from_slice(&w.nodes);
                cache.insert(w.id, Rc::new(w));
            }
        }
        if !nids.is_empty() {
            nids.sort_unstable();
            nids.dedup();
            // only the position cache keeps them (it has its own limit)
            let _scope = self.eng.f.limits.mem_scope();
            self.eng.f.node_positions(&nids)?;
        }
        Ok(())
    }

    pub fn prefetch_meta(&self, els: &[El]) -> Result<()> {
        self.load_meta(
            0,
            els.iter()
                .filter_map(|e| if let El::N(n) = e { Some(*n) } else { None })
                .collect(),
        )?;
        self.load_meta(
            1,
            els.iter()
                .filter_map(|e| if let El::W(w) = e { Some(*w) } else { None })
                .collect(),
        )?;
        self.load_meta(
            2,
            els.iter()
                .filter_map(|e| if let El::R(r) = e { Some(*r) } else { None })
                .collect(),
        )
    }

    fn load_meta<T: crate::update::Stored>(&self, code: u8, elems: Vec<&T>) -> Result<()> {
        let metas = self.eng.f.metas_of(&elems)?;
        let mut cache = self.meta_cache.borrow_mut();
        for e in elems {
            cache.insert(
                (code, e.id(), e.expires()),
                metas.get(&e.set_key()).copied(),
            );
        }
        Ok(())
    }

    fn meta(&self, el: El) -> Result<Option<Meta>> {
        let key = match el {
            El::N(n) => (0, n.id, n.expires),
            El::W(w) => (1, w.id, w.expires),
            El::R(r) => (2, r.id, r.expires),
            _ => return Ok(None),
        };
        if let Some(m) = self.meta_cache.borrow().get(&key) {
            return Ok(*m);
        }
        let m = match el {
            El::N(n) => self.eng.f.metas_of(&[n])?.get(&(n.id, n.expires)).copied(),
            El::W(w) => self.eng.f.metas_of(&[w])?.get(&(w.id, w.expires)).copied(),
            El::R(r) => self.eng.f.metas_of(&[r])?.get(&(r.id, r.expires)).copied(),
            _ => None,
        };
        self.meta_cache.borrow_mut().insert(key, m);
        Ok(m)
    }

    /// Sorted distinct tag keys of a set (`S::=`), computed once.
    fn keys_of_set(&self, set: &str) -> Rc<Vec<String>> {
        if let Some(k) = self.set_keys_cache.borrow().get(set) {
            return k.clone();
        }
        let keys = match self.set_of(set) {
            None => Vec::new(),
            Some(s) => {
                let mut ks: Vec<String> = ordered(&s)
                    .iter()
                    .flat_map(|e| e.keys())
                    .map(String::from)
                    .collect();
                ks.sort_unstable();
                ks.dedup();
                ks
            }
        };
        let keys = Rc::new(keys);
        self.set_keys_cache
            .borrow_mut()
            .insert(set.to_string(), keys.clone());
        keys
    }

    /// Geometry of an element (docs/spec/evaluators.md §10.1).
    pub fn geom(&self, el: El) -> Result<DGeom> {
        // a node is its own geometry: nothing to keep
        if let El::N(n) = el {
            return Ok(DGeom::Point((n.pos.lat(), n.pos.lon())));
        }
        let key = el.state_key();
        if let Some(g) = self.geom_cache.borrow().get(&key) {
            return Ok(g.clone());
        }
        // What is looked up here is dropped again; the geometry stays in
        // the cache and is counted as what it holds.
        let scope = self.eng.f.limits.mem_scope();
        let g = match el {
            El::N(n) => DGeom::Point((n.pos.lat(), n.pos.lon())),
            El::W(w) => self.way_geom(w)?,
            El::R(r) => self.relation_geom(r)?,
            El::A(_) => DGeom::Null,
            El::D(d) => d.geom.clone().unwrap_or(DGeom::Null),
        };
        drop(scope);
        self.hold(48 + 24 * g.points() as u64)?;
        self.geom_cache.borrow_mut().insert(key, g.clone());
        Ok(g)
    }

    fn way_geom(&self, w: &Way) -> Result<DGeom> {
        let pos = self.eng.f.node_positions(&w.nodes)?;
        let pts = way_points(w, &pos);
        Ok(if pts.iter().all(Option::is_some) {
            DGeom::LineString(pts.into_iter().flatten().collect())
        } else {
            DGeom::PartialWay(pts)
        })
    }

    fn member_ways(&self, wids: &[Id]) -> Result<FxHashMap<Id, Rc<Way>>> {
        let cache = self.way_cache.borrow();
        let mut ways = FxHashMap::default();
        let mut missing = Vec::new();
        for &id in wids {
            match cache.get(&id) {
                Some(way) => {
                    ways.insert(id, way.clone());
                }
                None => missing.push(id),
            }
        }
        drop(cache);
        for w in self.eng.f.by_ids::<Way>(&missing)? {
            ways.insert(w.id, Rc::new(w));
        }
        Ok(ways)
    }

    fn relation_geom(&self, r: &Relation) -> Result<DGeom> {
        let ids = |kind| {
            r.members
                .iter()
                .filter(|m| m.mtype == kind)
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        let nids = ids(ElemType::Node);
        let wids = ids(ElemType::Way);
        let npos = self.eng.f.node_positions(&nids)?;
        let ways = self.member_ways(&wids)?;
        let all_nd: Vec<Id> = ways
            .values()
            .flat_map(|w| w.nodes.iter().copied())
            .collect();
        let wpos = self.eng.f.node_positions(&all_nd)?;
        let lists: Vec<Vec<Option<LatLon>>> = r
            .members
            .iter()
            .map(|m| match m.mtype {
                ElemType::Node => vec![npos.get(&m.id).map(|p| (p.lat(), p.lon()))],
                ElemType::Way => match ways.get(&m.id) {
                    Some(w) => way_points(w, &wpos),
                    None => vec![],
                },
                _ => vec![],
            })
            .collect();
        Ok(relation_collection(lists))
    }

    /// `lat()` and `lon()` of a node as the numbers their printed forms
    /// (7 decimals) read as; kept for the node last asked for.
    fn node_ll(&self, n: &Node) -> Option<(f64, f64)> {
        match self.node_ll.get() {
            Some(c) if c.0 == n.id => Some((c.1, c.2)),
            _ => {
                let (la, lo) = printed_ll(n.pos);
                self.node_ll.set(Some((n.id, la, lo)));
                Some((la, lo))
            }
        }
    }

    /// The value of a ternary that starts a `Chain`, for a node: the
    /// branch of the first comparison that holds, found by bisection; each
    /// comparison is the one `cmp_fast` makes. None for other ternaries
    /// and elements.
    fn chain(&self, e: &Expr, cx: Cx) -> Result<Option<V>> {
        let Some(El::N(n)) = cx.el else {
            return Ok(None);
        };
        let Expr::Ternary(c, _, _) = e else {
            return Ok(None);
        };
        if !matches!(&**c, Expr::Binary(BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, a, b) if matches!((&**a, &**b), (Expr::Call(..), Expr::Lit(_))))
        {
            return Ok(None);
        }
        #[cfg(test)]
        if CHAINS_OFF.get() {
            return Ok(None);
        }
        let key = e as *const Expr as usize;
        let known = self.chains.borrow().get(&key).cloned();
        let chain = match known {
            Some(c) => c,
            None => {
                let c = Chain::build(e).map(Rc::new);
                self.chains.borrow_mut().insert(key, c.clone());
                c
            }
        };
        let Some(chain) = chain else { return Ok(None) };
        let Some((la, lo)) = self.node_ll(n) else {
            return Ok(None);
        };
        let x = if chain.lat { la } else { lo };
        let i = chain
            .thresholds
            .partition_point(|t| !holds(chain.op, x, *t));
        #[cfg(test)]
        CHAIN_HITS.set(CHAIN_HITS.get() + 1);
        if let Some(leaves) = &chain.leaves {
            return Ok(Some(V::S(leaves[i].clone())));
        }
        let mut cur = e;
        for _ in 0..i {
            let Expr::Ternary(_, _, b) = cur else {
                return Ok(None);
            };
            cur = b;
        }
        let branch = match cur {
            Expr::Ternary(_, a, _) if i < chain.thresholds.len() => a,
            _ => cur,
        };
        Ok(Some(self.eval(branch, cx)?.unwrap_or(V::S(String::new()))))
    }

    /// The result of a comparison between `lat()` or `lon()` of a node and
    /// a literal number, without building the strings: grid keys such as
    /// `lat()<40.48?0:(lat()<40.49?1:...)` run a hundred of them per
    /// node. `binary` compares such a pair as numbers: the coordinate
    /// printed with 7 decimals is never an integer for `int`, and both read
    /// as doubles. The coordinate is the number its printed form reads as.
    /// None for every other comparison.
    fn cmp_fast(&self, op: BinOp, a: &Expr, b: &Expr, cx: Cx) -> Option<bool> {
        if !matches!(
            op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        ) {
            return None;
        }
        let coord = |e: &Expr| -> Option<f64> {
            let Expr::Call(name, args) = e else {
                return None;
            };
            let lat = match name.as_str() {
                "lat" => true,
                "lon" => false,
                _ => return None,
            };
            let Some(El::N(n)) = cx.el else { return None };
            if !args.is_empty() {
                return None;
            }
            let (la, lo) = self.node_ll(n)?;
            Some(if lat { la } else { lo })
        };
        let lit = |e: &Expr| -> Option<f64> {
            let Expr::Lit(s) = e else { return None };
            let key = e as *const Expr as usize;
            if let Some(v) = self.lit_dbl.borrow().get(&key) {
                return *v;
            }
            let v = dbl(s);
            self.lit_dbl.borrow_mut().insert(key, v);
            v
        };
        let (l, r) = match (coord(a), coord(b)) {
            (Some(l), None) => (l, lit(b)?),
            (None, Some(r)) => (lit(a)?, r),
            _ => return None,
        };
        Some(compare(op, l, r))
    }

    /// Evaluate to a string; null tasks become "".
    pub fn s(&self, e: &Expr, cx: Cx) -> Result<String> {
        Ok(self.eval(e, cx)?.map(V::into_string).unwrap_or_default())
    }

    pub(super) fn passes(&self, el: El, exprs: &[Expr]) -> Result<bool> {
        let cx = Cx {
            el: Some(el),
            pos: None,
            key: None,
        };
        for e in exprs {
            if !truthy(&self.s(e, cx)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn generic_tags(
        &self,
        from: Option<&str>,
        value: &Expr,
        cx: Cx,
        declared: &[&str],
        tags: &mut Vec<(String, String)>,
    ) -> Result<()> {
        let mut emit = |k: &str| -> Result<()> {
            if !declared.contains(&k)
                && let Some(v) = self.eval(value, Cx { key: Some(k), ..cx })?
            {
                tags.push((k.to_owned(), v.into_string()));
            }
            Ok(())
        };
        if let Some(set) = from {
            for k in self.keys_of_set(set).iter() {
                emit(k)?;
            }
        } else if let Some(e) = cx.el {
            for k in e.keys() {
                emit(k)?;
            }
        }
        Ok(())
    }

    pub fn eval(&self, e: &Expr, cx: Cx) -> Result<Option<V>> {
        let string = |s| Ok(Some(V::S(s)));
        match e {
            Expr::Lit(s) => string(s.clone()),
            Expr::Tag(k) => string(
                cx.el
                    .and_then(|el| el.tag(k))
                    .unwrap_or_default()
                    .to_owned(),
            ),
            Expr::Generic => string(
                cx.el
                    .zip(cx.key)
                    .and_then(|(el, k)| el.tag(k))
                    .unwrap_or_default()
                    .to_owned(),
            ),
            Expr::SetProp { set, prop } => string(
                self.eng
                    .set_keys
                    .get(set)
                    .and_then(|m| m.get(prop))
                    .cloned()
                    .unwrap_or_default(),
            ),
            Expr::Unary(op, a) => string(unary(*op, &self.s(a, cx)?)),
            Expr::Binary(op, a, b) => self.eval_binary(*op, a, b, cx).map(|s| Some(V::S(s))),
            Expr::Ternary(c, a, b) => self.ternary(e, c, a, b, cx).map(Some),
            Expr::Agg { set, name, args } => {
                self.aggregate(e, set.as_deref().unwrap_or("_"), name, args, cx)
            }
            Expr::Call(name, args) => self.call(name, args, cx),
        }
    }

    fn eval_binary(&self, op: BinOp, a: &Expr, b: &Expr, cx: Cx) -> Result<String> {
        if let Some(t) = self.cmp_fast(op, a, b, cx) {
            return Ok(if t { "1" } else { "0" }.into());
        }
        let l = self.s(a, cx)?;
        let r = self.s(b, cx)?;
        Ok(binary(op, &l, &r))
    }

    fn ternary(&self, e: &Expr, c: &Expr, a: &Expr, b: &Expr, cx: Cx) -> Result<V> {
        if let Some(v) = self.chain(e, cx)? {
            return Ok(v);
        }
        let fast = match c {
            Expr::Binary(op, l, r) => self.cmp_fast(*op, l, r, cx),
            _ => None,
        };
        let t = match fast {
            Some(t) => t,
            None => {
                let Some(cv) = self.eval(c, cx)? else {
                    return Ok(V::S("0".into()));
                };
                truthy(&cv.into_string())
            }
        };
        let branch = if t { a } else { b };
        Ok(self
            .eval(branch, cx)?
            .unwrap_or_else(|| V::S(String::new())))
    }

    fn aggregate(
        &self,
        node: &Expr,
        set: &str,
        name: &str,
        args: &[Expr],
        cx: Cx,
    ) -> Result<Option<V>> {
        let memo_key = (node as *const Expr as usize, cx.key.map(|k| k.to_string()));
        if let Some(v) = self.agg_cache.borrow().get(&memo_key) {
            return Ok(v.clone());
        }
        let v = self.aggregate_uncached(set, name, args, cx)?;
        self.agg_cache.borrow_mut().insert(memo_key, v.clone());
        Ok(v)
    }

    /// C++ "null task": an aggregator over a missing set, or over such an
    /// aggregator, does not have a value at all.
    fn null_task(&self, e: &Expr) -> bool {
        match e {
            Expr::Agg { set, name, args } => {
                name != "count"
                    && (self.set_of(set.as_deref().unwrap_or("_")).is_none()
                        || args.first().is_some_and(|a| self.null_task(a)))
            }
            _ => false,
        }
    }

    fn aggregate_uncached(
        &self,
        set: &str,
        name: &str,
        args: &[Expr],
        cx: Cx,
    ) -> Result<Option<V>> {
        let set = self.set_of(set);
        if name == "count" {
            let n = set.map_or(0, |s| count(&s, args.first()));
            return Ok(Some(V::S(n.to_string())));
        }
        let (Some(set), Some(arg)) = (set, args.first()) else {
            return Ok(None);
        };
        if self.null_task(arg) {
            return Ok(None);
        }
        let els = ordered(&set);
        self.prefetch(&els, [arg])?;
        if name == "gcat" {
            return self.collection(arg, &els, cx.key);
        }
        match combined(name, &self.values(arg, &els, cx.key)?) {
            Some(v) => Ok(Some(V::S(v))),
            None => Err(self.eng.abort(format!("Function \"{name}\" not known"))),
        }
    }

    /// The geometries of `arg` for the elements, as one collection.
    fn collection(&self, arg: &Expr, els: &[El], key: Option<&str>) -> Result<Option<V>> {
        let mut parts = Vec::new();
        for &el in els {
            self.tick()?;
            let cx = Cx {
                el: Some(el),
                pos: None,
                key,
            };
            if let Some(V::G(g)) = self.eval(arg, cx)? {
                parts.push(g);
            }
        }
        Ok((!parts.is_empty()).then_some(V::G(DGeom::Collection(parts))))
    }

    /// The value of `arg` for each element.
    fn values(&self, arg: &Expr, els: &[El], key: Option<&str>) -> Result<Vec<String>> {
        let mut vals = Vec::with_capacity(els.len());
        let mut bytes = 0;
        for &el in els {
            self.tick()?;
            let cx = Cx {
                el: Some(el),
                pos: None,
                key,
            };
            let v = self.s(arg, cx)?;
            bytes += held(&v);
            self.hold(held(&v))?;
            vals.push(v);
        }
        self.release(bytes);
        Ok(vals)
    }

    fn group_keys(&self, key: &Expr, el: El) -> Result<Vec<String>> {
        let cx = Cx {
            el: Some(el),
            ..Default::default()
        };
        Ok(match self.eval(key, cx)? {
            Some(V::L(list)) => list,
            Some(v) => vec![v.into_string()],
            None => vec![String::new()],
        })
    }

    fn call(&self, name: &str, args: &[Expr], cx: Cx) -> Result<Option<V>> {
        let el = cx.el;
        Ok(Some(match name {
            "keys" => V::L(
                el.map(|e| e.keys().into_iter().map(String::from).collect())
                    .unwrap_or_default(),
            ),
            "geom" => V::G(match el {
                Some(e) => self.geom(e)?,
                None => DGeom::Null,
            }),
            "pt" => V::G(self.point(args, cx)?),
            "lstr" | "poly" | "center" | "trace" | "hull" => {
                return self.geometry_call(name, args, cx);
            }
            _ => V::S(self.string_call(name, args, cx)?),
        }))
    }

    fn string_call(&self, name: &str, args: &[Expr], cx: Cx) -> Result<String> {
        match name {
            "version" | "timestamp" | "changeset" | "uid" | "user" => {
                self.metadata_call(name, cx.el)
            }
            "length" | "area_size" | "lat" | "lon" | "is_closed" => self.shape_call(name, cx.el),
            "per_member" | "per_vertex" => self.per_member(name, args, cx),
            "pos" | "mtype" | "ref" | "role" | "angle" => self.member_call(name, cx),
            "number" | "is_number" | "suffix" | "abs" | "date" | "is_date" => {
                let v = self.string_arg(args.first(), cx)?;
                Ok(string_function(name, &v))
            }
            "lrs_in" | "lrs_isect" | "lrs_union" | "lrs_min" | "lrs_max" => {
                self.list_call(name, args, cx)
            }
            _ => self.element_call(name, args, cx),
        }
    }

    fn list_call(&self, name: &str, args: &[Expr], cx: Cx) -> Result<String> {
        let a = self.string_arg(args.first(), cx)?;
        if matches!(name, "lrs_min" | "lrs_max") {
            return Ok(if a.is_empty() {
                String::new()
            } else {
                min_max(a.split(';').map(trim_buggy), name == "lrs_max", true)
            });
        }
        let b = self.string_arg(args.get(1), cx)?;
        Ok(match name {
            "lrs_in" => lrs_in(&a, &b),
            "lrs_isect" => lrs_isect(&a, &b),
            _ => lrs_union(&a, &b),
        })
    }

    fn string_arg(&self, arg: Option<&Expr>, cx: Cx) -> Result<String> {
        match arg {
            Some(a) => self.s(a, cx),
            None => Ok(String::new()),
        }
    }

    fn element_call(&self, name: &str, args: &[Expr], cx: Cx) -> Result<String> {
        let el = cx.el;
        Ok(match name {
            "t" => {
                let k = self.string_arg(args.first(), Cx { pos: None, ..cx })?;
                el.and_then(|e| e.tag(&k)).unwrap_or("").to_string()
            }
            "is_tag" => {
                let k = self.string_arg(args.first(), cx)?;
                if el.is_some_and(|e| e.tag(&k).is_some()) {
                    "1"
                } else {
                    "0"
                }
                .into()
            }
            "id" => el.map(|e| e.key().1.to_string()).unwrap_or_default(),
            "type" => element_type(el),
            "count_tags" => el.map(|e| e.tag_count()).unwrap_or(0).to_string(),
            "count_members"
            | "count_distinct_members"
            | "count_by_role"
            | "count_distinct_by_role" => count_members(name, args, el).to_string(),
            _ => return Err(self.eng.abort(format!("Function \"{name}\" not known"))),
        })
    }

    fn metadata_call(&self, name: &str, el: Option<El>) -> Result<String> {
        let Some(e) = el else {
            return Ok(String::new());
        };
        let Some(m) = self.meta(e)? else {
            return Ok(String::new());
        };
        Ok(match name {
            "version" => m.version.to_string(),
            "timestamp" => format_timestamp(m.timestamp),
            "changeset" => m.changeset.to_string(),
            "uid" => m.uid.to_string(),
            _ => self.eng.f.user_name(m.uid)?.unwrap_or_default(),
        })
    }

    fn shape_call(&self, name: &str, el: Option<El>) -> Result<String> {
        Ok(match name {
            "is_closed" => match el {
                Some(El::W(w)) => if is_closed(w) { "1" } else { "0" }.into(),
                _ => "NaW".into(),
            },
            "length" => match el {
                Some(e @ (El::W(_) | El::R(_))) => fix(geomfn::length(&self.geom(e)?), 3),
                _ => "0".into(),
            },
            "area_size" => match el {
                Some(e) => self.area_size(e)?.map_or("NaN".into(), |a| fix(a, 3)),
                None => "NaN".into(),
            },
            _ => self.coordinate(name, el)?,
        })
    }

    /// Square metres inside a closed way or a multipolygon; None without closed rings.
    fn area_size(&self, el: El) -> Result<Option<f64>> {
        let lines = match el {
            El::W(w) if is_closed(w) => way_line(self.geom(el)?).map(|l| vec![l]),
            El::R(r) if is_multipolygon(r) => member_lines(r, self.geom(el)?),
            _ => None,
        };
        // what the algorithm holds while it runs (`thread_hold`)
        let scope = self.eng.f.limits.mem_scope();
        let size = lines
            .and_then(geomfn::closed_rings)
            .map(|r| polygon::square_metres(&r));
        self.eng.check()?;
        self.hold(0)?;
        drop(scope);
        Ok(size)
    }

    fn coordinate(&self, name: &str, el: Option<El>) -> Result<String> {
        let c = match el {
            Some(El::A(_)) | None => None,
            Some(e) => self.geom(e)?.center(),
        };
        Ok(match c {
            Some((la, lo)) => fix(if name == "lat" { la } else { lo }, 7),
            None => "NaN".into(),
        })
    }

    fn per_member(&self, name: &str, args: &[Expr], cx: Cx) -> Result<String> {
        let Some(arg) = args.first() else {
            return Ok(String::new());
        };
        let positions = member_positions(name, cx.el);
        let mut parts = Vec::with_capacity(positions.len());
        // Nested calls multiply: three levels on a way of 2000 nodes
        // are 8 x 10^9 values.
        let mut bytes = 0u64;
        for p in positions {
            self.tick()?;
            let v = self.s(arg, Cx { pos: Some(p), ..cx })?;
            bytes += held(&v);
            self.hold(held(&v))?;
            parts.push(v);
        }
        self.release(bytes);
        Ok(parts.join(";"))
    }

    fn member_call(&self, name: &str, cx: Cx) -> Result<String> {
        let Some(p) = cx.pos else {
            return Ok(String::new());
        };
        Ok(match (name, cx.el) {
            ("pos", _) => (p + 1).to_string(),
            ("mtype", Some(El::W(_))) => "node".into(),
            ("ref", Some(El::W(w))) => w.nodes.get(p).map(|n| n.to_string()).unwrap_or_default(),
            ("angle", Some(e @ El::W(w))) => self.angle(e, w, p)?,
            (_, Some(El::R(r))) => relation_member(name, r.members.get(p)),
            _ => String::new(),
        })
    }

    fn point(&self, args: &[Expr], cx: Cx) -> Result<DGeom> {
        let la = self.string_arg(args.first(), cx)?;
        let lo = self.string_arg(args.get(1), cx)?;
        Ok(match (dbl(&la), dbl(&lo)) {
            (Some(a), Some(o)) if (-90.0..=90.0).contains(&a) && (-180.0..=180.0).contains(&o) => {
                DGeom::Point((a, o))
            }
            _ => DGeom::Null,
        })
    }

    fn geometry_call(&self, name: &str, args: &[Expr], cx: Cx) -> Result<Option<V>> {
        // what the algorithms hold while they run (`thread_hold`)
        let scope = self.eng.f.limits.mem_scope();
        let mut gs = Vec::new();
        for a in args {
            if let Some(V::G(g)) = self.eval(a, cx)? {
                gs.push(g);
            }
        }
        let Some(g) = geometry_function(name, &gs) else {
            return Ok(None);
        };
        // Geometry algorithms stop early when the query runs out of
        // time or memory.
        self.eng.check()?;
        self.hold(0)?;
        drop(scope);
        Ok(Some(V::G(g)))
    }

    fn angle(&self, e: El, w: &Way, p: usize) -> Result<String> {
        let n = w.nodes.len();
        let closed = n > 0 && w.nodes.first() == w.nodes.last();
        if p == 0 || !(p + 1 < n || closed) {
            return Ok(String::new());
        }
        // A vertex whose position or a neighbour's is missing: NaN, as C++
        // gives where it does not read past its geometry.
        let pts: Vec<Option<LatLon>> = match self.geom(e)? {
            DGeom::LineString(l) if l.len() == n => l.into_iter().map(Some).collect(),
            DGeom::PartialWay(v) if v.len() == n => v,
            _ => return Ok("NaN".into()),
        };
        let (Some(prev), Some(mid), Some(next)) =
            (pts[p - 1], pts[p], pts[if p + 1 < n { p + 1 } else { 1 }])
        else {
            return Ok("NaN".into());
        };
        let (prev, mid, next) = (
            cartesian(prev.0, prev.1),
            cartesian(mid.0, mid.1),
            cartesian(next.0, next.1),
        );
        let inn = mid.cross(&prev);
        let out = next.cross(&mid);
        let ni = inn.dot(&inn).sqrt();
        let no = out.dot(&out).sqrt();
        if ni < 1e-10 || no < 1e-10 {
            return Ok("NaN".into());
        }
        let prod = inn.dot(&out) / ni / no;
        let diff = crate::geo::V3(mid.0 - prev.0, mid.1 - prev.1, mid.2 - prev.2);
        let cw = diff.dot(&out);
        if prod.abs() > 1.0 {
            return Ok("0.000".into());
        }
        let deg = (prod.acos() / (std::f64::consts::PI / 2.0) * 90.0).copysign(cw);
        Ok(fix(deg, 3))
    }
}

fn element_type(el: Option<El>) -> String {
    match el {
        Some(El::N(_)) => "node".into(),
        Some(El::W(_)) => "way".into(),
        Some(El::R(_)) => "relation".into(),
        Some(El::A(_)) => "area".into(),
        Some(El::D(d)) => d.tname.to_string(),
        None => String::new(),
    }
}

fn member_positions(name: &str, el: Option<El>) -> std::ops::Range<usize> {
    match (name, el) {
        ("per_member", Some(El::W(w))) => 0..w.nodes.len(),
        ("per_member", Some(El::R(r))) => 0..r.members.len(),
        ("per_vertex", Some(El::W(w))) if w.nodes.len() > 2 => {
            let n = w.nodes.len();
            let end = if w.nodes.first() == w.nodes.last() {
                n
            } else {
                n - 1
            };
            1..end
        }
        _ => 0..0,
    }
}

fn relation_member(name: &str, member: Option<&Member>) -> String {
    let Some(m) = member else {
        return String::new();
    };
    match name {
        "mtype" => m.mtype.name().to_string(),
        "ref" => m.id.to_string(),
        "role" => m.role.to_string(),
        _ => String::new(),
    }
}

fn string_function(name: &str, v: &str) -> String {
    match name {
        "number" | "abs" => number_string(v, name == "abs"),
        "is_number" => if int(v).is_some() || pdbl(v).is_some() {
            "1"
        } else {
            "0"
        }
        .into(),
        "suffix" => num::suffix(v),
        "date" => date(v).map(g14).unwrap_or_else(|| "NaD".into()),
        "is_date" => if date(v).is_some() { "1" } else { "0" }.into(),
        _ => unreachable!("unknown string function {name}"),
    }
}

fn unary(op: UnOp, v: &str) -> String {
    match op {
        UnOp::Not => if truthy(v) { "0" } else { "1" }.into(),
        UnOp::Neg => match int(v) {
            Some(i) => i_str(i.wrapping_neg()),
            None => match dbl(v) {
                Some(d) => g14(-d),
                None => "NaN".into(),
            },
        },
    }
}

fn number_string(v: &str, abs: bool) -> String {
    if let Some(i) = int(v) {
        return i_str(if abs { i.wrapping_abs() } else { i });
    }
    match pdbl(v) {
        Some(d) => g14(if abs { d.abs() } else { d }),
        None => "NaN".into(),
    }
}

fn way_points(w: &Way, pos: &FxHashMap<Id, crate::geo::Pt>) -> Vec<Option<LatLon>> {
    w.nodes
        .iter()
        .map(|n| pos.get(n).map(|p| (p.lat(), p.lon())))
        .collect()
}

fn is_closed(w: &Way) -> bool {
    !w.nodes.is_empty() && w.nodes.first() == w.nodes.last()
}

fn is_multipolygon(r: &Relation) -> bool {
    r.tags
        .iter()
        .any(|(k, v)| k == "type" && matches!(v, "multipolygon" | "boundary"))
}

/// The points of a way, None when one of them is missing.
fn way_line(g: DGeom) -> Option<Vec<LatLon>> {
    match g {
        DGeom::Point(p) => Some(vec![p]),
        DGeom::LineString(l) => Some(l),
        DGeom::PartialWay(l) => l.into_iter().collect(),
        _ => None,
    }
}

/// The lines of the member ways, each way once. None when a part is missing.
fn member_lines(r: &Relation, g: DGeom) -> Option<Vec<Vec<LatLon>>> {
    let (DGeom::Collection(parts) | DGeom::PartialRel(parts)) = g else {
        return None;
    };
    let mut seen = FxHashSet::default();
    r.members
        .iter()
        .zip(parts)
        .filter(|(m, _)| m.mtype == ElemType::Way && seen.insert(m.id))
        .map(|(_, part)| way_line(part))
        .collect()
}

fn relation_collection(lists: Vec<Vec<Option<LatLon>>>) -> DGeom {
    let complete = lists
        .iter()
        .all(|l| !l.is_empty() && l.iter().all(Option::is_some));
    let members = lists
        .into_iter()
        .map(|l| match l.as_slice() {
            [] => DGeom::Null,
            [Some(p)] => DGeom::Point(*p),
            _ if complete => DGeom::LineString(l.into_iter().flatten().collect()),
            _ => DGeom::PartialWay(l),
        })
        .collect();
    if complete {
        DGeom::Collection(members)
    } else {
        DGeom::PartialRel(members)
    }
}

fn geometry_function(name: &str, gs: &[DGeom]) -> Option<DGeom> {
    Some(match name {
        "lstr" => DGeom::LineString(gs.iter().filter_map(|g| g.center()).collect()),
        "poly" => geomfn::make_polygon(gs),
        "center" => gs
            .first()?
            .center()
            .map(DGeom::Point)
            .unwrap_or(DGeom::Null),
        "trace" => geomfn::trace(gs.first()?),
        _ => geomfn::hull(gs.first()?),
    })
}

fn declared_keys(entries: &[MakeEntry]) -> Vec<&str> {
    entries
        .iter()
        .filter_map(|e| match &e.key {
            MakeKey::Tag(k) | MakeKey::Remove(k) => Some(k.as_str()),
            _ => None,
        })
        .collect()
}

/// Binary operators (docs/spec/evaluators.md §4).
pub fn binary(op: BinOp, l: &str, r: &str) -> String {
    let result = match op {
        BinOp::And => truthy(l) && truthy(r),
        BinOp::Or => truthy(l) || truthy(r),
        BinOp::Add | BinOp::Sub | BinOp::Mul => return arithmetic(op, l, r),
        BinOp::Div => {
            return match (dbl(l), dbl(r)) {
                (Some(a), Some(b)) => g14(a / b),
                _ => "NaN".into(),
            };
        }
        _ => match (int(l), int(r)) {
            (Some(a), Some(b)) => compare(op, a, b),
            _ => match (dbl(l), dbl(r)) {
                (Some(a), Some(b)) => compare(op, a, b),
                _ => compare(op, l, r),
            },
        },
    };
    u8::from(result).to_string()
}

fn compare<T: PartialOrd>(op: BinOp, a: T, b: T) -> bool {
    match op {
        BinOp::Eq => a == b,
        BinOp::Ne => a != b,
        BinOp::Lt => a < b,
        BinOp::Le => a <= b,
        BinOp::Gt => a > b,
        BinOp::Ge => a >= b,
        _ => unreachable!(),
    }
}

fn arithmetic(op: BinOp, l: &str, r: &str) -> String {
    if let (Some(a), Some(b)) = (int(l), int(r)) {
        return i_str(match op {
            BinOp::Add => a.wrapping_add(b),
            BinOp::Sub => a.wrapping_sub(b),
            _ => a.wrapping_mul(b),
        });
    }
    match (dbl(l), dbl(r)) {
        (Some(a), Some(b)) => g14(match op {
            BinOp::Add => a + b,
            BinOp::Sub => a - b,
            _ => a * b,
        }),
        _ if op == BinOp::Add => format!("{l}{r}"),
        _ => "NaN".into(),
    }
}

/// `count(...)` of a set.
fn count(s: &Set, what: Option<&Expr>) -> usize {
    let Some(Expr::Lit(what)) = what else {
        return 0;
    };
    let (n, w, r) = (s.nodes.len(), s.ways.len(), s.rels.len());
    match what.as_str() {
        "nodes" => n,
        "ways" => w,
        "relations" => r,
        "deriveds" => s.areas.len() + s.derived.len(),
        "nwr" => n + w + r,
        "nw" => n + w,
        "wr" => w + r,
        "nr" => n + r,
        _ => 0,
    }
}

/// The result of an aggregator for these values, None if its name is not known.
fn combined(name: &str, vals: &[String]) -> Option<String> {
    let vals = vals.iter().map(String::as_str);
    Some(match name {
        "u" => common_value(vals),
        "set" => value_set(vals),
        "min" | "max" => min_max(vals, name == "max", false),
        "sum" => sum(vals),
        _ => return None,
    })
}

/// The value that all non-empty values have (`u`).
fn common_value<'a>(vals: impl Iterator<Item = &'a str>) -> String {
    let mut vals = vals.filter(|v| !v.is_empty());
    let first = vals.next().unwrap_or("");
    if vals.all(|v| v == first) {
        first.to_string()
    } else {
        MULTIPLE.to_string()
    }
}

fn value_set<'a>(vals: impl Iterator<Item = &'a str>) -> String {
    let mut vals: Vec<&str> = vals.filter(|v| !v.is_empty()).collect();
    vals.sort_unstable();
    vals.dedup();
    vals.join(";")
}

/// The sum as an integer if all values are integers, else as a double.
fn sum<'a>(vals: impl Iterator<Item = &'a str> + Clone) -> String {
    let whole = vals
        .clone()
        .try_fold(0i64, |sum, v| Some(sum.wrapping_add(int(v)?)));
    if let Some(sum) = whole {
        return i_str(sum);
    }
    let mut vals = vals.map(dbl);
    match vals.try_fold(0.0, |sum, v| Some(sum + v?)) {
        Some(sum) => g14(sum),
        None => "NaN".into(),
    }
}

/// `min`/`max` state machine (docs/spec/evaluators.md §9.2). `start_int`
/// skips the initial "void" state as `lrs_min`/`lrs_max` do.
fn min_max<'a>(vals: impl Iterator<Item = &'a str>, max: bool, start_int: bool) -> String {
    fn best<T: PartialOrd>(a: T, b: T, max: bool) -> T {
        match max {
            true if a < b => b,
            false if b < a => b,
            _ => a,
        }
    }
    // A later value can force a switch to doubles or strings. Keep the
    // best value for each interpretation that still fits all inputs.
    let mut whole = Some(if max { i64::MIN } else { i64::MAX });
    let mut real = Some(if max { -f64::MAX } else { f64::MAX });
    let mut text = None;
    let mut seen = start_int;
    for v in vals {
        seen = true;
        whole = whole.and_then(|a| int(v).map(|b| best(a, b, max)));
        real = real.and_then(|a| dbl(v).map(|b| best(a, b, max)));
        if !v.is_empty() {
            text = Some(best(text.unwrap_or(v), v, max));
        }
    }
    match (seen, whole, real) {
        (false, _, _) => String::new(),
        (_, _, None) => text.unwrap_or_default().to_owned(),
        (_, Some(n), _) => i_str(n),
        (_, _, Some(x)) => g14(x),
    }
}

/// The C++ `trim` used by list functions (keeps trailing spaces after leading ones).
fn trim_buggy(x: &str) -> &str {
    let b = x.as_bytes();
    let is_sp = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let Some(from) = b.iter().position(|c| !is_sp(*c)) else {
        return " ";
    };
    let to = b.iter().rposition(|c| !is_sp(*c)).unwrap();
    let end = (from + to + 1).min(b.len());
    &x[from..end]
}

fn lrs_members(l: &str) -> Vec<String> {
    if l.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<String> = l.split(';').map(|p| trim_buggy(p).to_string()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn lrs_in(x: &str, l: &str) -> String {
    if l.is_empty() {
        return "0".into();
    }
    let t = trim_buggy(x);
    if l.split(';').any(|p| trim_buggy(p) == t) {
        "1"
    } else {
        "0"
    }
    .into()
}

fn lrs_isect(a: &str, b: &str) -> String {
    let bm = lrs_members(b);
    lrs_members(a)
        .into_iter()
        .filter(|x| bm.binary_search(x).is_ok())
        .collect::<Vec<_>>()
        .join(";")
}

fn lrs_union(a: &str, b: &str) -> String {
    let mut v = lrs_members(a);
    v.extend(lrs_members(b));
    v.sort_unstable();
    v.dedup();
    v.join(";")
}

fn count_members(name: &str, args: &[Expr], el: Option<El>) -> usize {
    let lit = |i: usize| match args.get(i) {
        Some(Expr::Lit(s)) => Some(s.as_str()),
        _ => None,
    };
    let by_role = name.ends_with("by_role");
    let role = if by_role { lit(0) } else { None };
    let type_arg = if by_role { lit(1) } else { lit(0) };
    let mtype = type_arg.and_then(|t| match t {
        "nodes" => Some(ElemType::Node),
        "ways" => Some(ElemType::Way),
        "relations" | "rels" => Some(ElemType::Relation),
        _ => None,
    });
    let distinct = name.contains("distinct");
    match el {
        Some(El::W(w)) => {
            if by_role || type_arg.is_some() {
                return 0;
            }
            if distinct {
                let mut v = w.nodes.clone();
                v.sort_unstable();
                v.dedup();
                v.len()
            } else {
                w.nodes.len()
            }
        }
        Some(El::R(r)) => {
            if by_role && role.is_none() {
                return 0;
            }
            let mut ms: Vec<&Member> = r
                .members
                .iter()
                .filter(|m| {
                    mtype.is_none_or(|t| m.mtype == t) && role.is_none_or(|ro| &*m.role == ro)
                })
                .collect();
            if !distinct {
                return ms.len();
            }
            ms.sort_by_key(|m| (m.mtype, m.id));
            let mut n = 0;
            for i in 0..ms.len() {
                if i == 0
                    || (ms[i].mtype, ms[i].id, &ms[i].role)
                        != (ms[i - 1].mtype, ms[i - 1].id, &ms[i - 1].role)
                {
                    n += 1;
                }
            }
            n
        }
        _ => 0,
    }
}

impl<'s, W: Write> Engine<'s, W> {
    pub fn eval_global(&mut self, e: &Expr) -> Result<String> {
        Evaluator::new(self).s(e, Cx::default())
    }

    /// The value of `e` for the nodes, ways and relations of a set.
    pub fn eval_elements(&self, s: &Set, e: &Expr) -> Result<[Vec<(Id, String)>; 3]> {
        let ev = Evaluator::new(self);
        let els = ordered(s);
        ev.prefetch(&els, [e])?;
        let mut out = [Vec::new(), Vec::new(), Vec::new()];
        for el in &els {
            let (kind, id) = el.key();
            if kind <= 2 {
                out[kind as usize].push((
                    id,
                    ev.s(
                        e,
                        Cx {
                            el: Some(*el),
                            pos: None,
                            key: None,
                        },
                    )?,
                ));
            }
        }
        Ok(out)
    }

    pub fn filter_if<T: QElem>(&mut self, cands: Vec<T>, exprs: &[Expr]) -> Result<Vec<T>> {
        let keep = {
            let ev = Evaluator::new(self);
            let els: Vec<El> = cands.iter().map(|c| c.as_el()).collect();
            ev.prefetch(&els, exprs)?;
            let mut keep = Vec::with_capacity(cands.len());
            for el in &els {
                ev.tick()?;
                keep.push(ev.passes(*el, exprs)?);
            }
            keep
        };
        let mut i = 0;
        let mut cands = cands;
        cands.retain(|_| {
            i += 1;
            keep[i - 1]
        });
        Ok(cands)
    }

    fn build_derived(
        &self,
        ev: &Evaluator<'_, 's, W>,
        name: &str,
        entries: &[MakeEntry],
        el: Option<El>,
        counter: &mut u64,
    ) -> Result<Derived> {
        let mut tags = Vec::new();
        let mut id = None;
        let mut geom = None;
        let declared = declared_keys(entries);
        let cx = Cx {
            el,
            pos: None,
            key: None,
        };
        for entry in entries {
            let Some(value) = &entry.value else { continue };
            match &entry.key {
                MakeKey::Remove(_) => continue,
                MakeKey::Generic { from } => {
                    ev.generic_tags(from.as_deref(), value, cx, &declared, &mut tags)?;
                    continue;
                }
                _ => {}
            }
            match (&entry.key, ev.eval(value, cx)?) {
                (MakeKey::Tag(k), Some(v)) => tags.push((k.clone(), v.into_string())),
                (MakeKey::Id, Some(v)) => id = int(&v.into_string()).map(|i| i as u64).or(id),
                (MakeKey::Geom, Some(V::G(g))) => geom = Some(g),
                _ => {}
            }
        }
        Ok(Derived {
            tname: name.into(),
            id: id.unwrap_or_else(|| {
                *counter += 1;
                *counter
            }),
            tags: std::sync::Arc::new(tags),
            geom,
        })
    }

    pub fn make(&mut self, name: &str, entries: &[MakeEntry]) -> Result<Set> {
        let mut counter = self.derived_counter;
        let d = {
            let ev = Evaluator::new(self);
            self.build_derived(&ev, name, entries, None, &mut counter)?
        };
        self.derived_counter = counter;
        Ok(Set {
            derived: vec![d],
            ..Default::default()
        })
    }

    pub fn convert(&mut self, input: &Set, name: &str, entries: &[MakeEntry]) -> Result<Set> {
        let mut counter = self.derived_counter;
        let mut out = Vec::new();
        {
            let ev = Evaluator::new(self);
            let els = ordered(input);
            ev.prefetch(&els, entries.iter().filter_map(|e| e.value.as_ref()))?;
            let mut bytes = 0u64;
            for (i, el) in els.into_iter().enumerate() {
                let d = self.build_derived(&ev, name, entries, Some(el), &mut counter)?;
                bytes += d.approx_bytes();
                out.push(d);
                if i % 1024 == 1023 {
                    self.check_memory(bytes)?;
                    self.check()?;
                }
            }
        }
        self.derived_counter = counter;
        Ok(Set {
            derived: out,
            ..Default::default()
        })
    }

    pub fn for_loop(&mut self, input: &str, var: &str, key: &Expr, body: &[Stmt]) -> Result<()> {
        let groups = self.for_groups(input, key)?;
        self.set(var, Set::default());
        // the groups count as stored sets from here on
        self.reset_mem_budget();
        let mut slots = Vec::with_capacity(groups.len());
        for (val, mut set) in groups {
            super::set::sort_dedup(&mut set.nodes);
            super::set::sort_dedup(&mut set.ways);
            super::set::sort_dedup(&mut set.rels);
            super::set::sort_dedup(&mut set.areas);
            let list = self.hold((val.len() + Self::GROUP_BYTES) as u64);
            slots.push((val, self.new_slot(Rc::new(set)), list));
            self.check()?;
        }
        self.check_memory(0)?;
        self.push_frame();
        for (val, slot, _list) in slots {
            self.set_slot(var, slot);
            self.set_keys
                .entry(var.to_string())
                .or_default()
                .insert("val".into(), val);
            self.exec_block(body)?;
            self.check()?;
        }
        self.pop_frame_leak(Some(var));
        self.set_keys.remove(var);
        Ok(())
    }

    const GROUP_BYTES: usize = std::mem::size_of::<(String, super::Slot, Set)>();

    fn for_groups(&self, input: &str, key: &Expr) -> Result<BTreeMap<String, Set>> {
        let src = self.get(input);
        let mut groups = BTreeMap::new();
        let ev = Evaluator::new(self);
        // In the order of the set (by id): the groups are sorted by id
        // in the end, so `ordered` (a sort of all elements)
        // changes nothing here.
        let els: Vec<El> = src
            .nodes
            .iter()
            .map(El::N)
            .chain(src.ways.iter().map(El::W))
            .chain(src.rels.iter().map(El::R))
            .chain(src.areas.iter().map(El::A))
            .chain(src.derived.iter().map(El::D))
            .collect();
        ev.prefetch(&els, [key])?;
        for el in els {
            ev.tick()?;
            let values = ev.group_keys(key, el)?;
            // `for (keys())` holds an element once for each of its keys.
            ev.hold(el.copy_bytes() * values.len() as u64)?;
            for value in values {
                use std::collections::btree_map::Entry;
                let group = match groups.entry(value) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        ev.hold((entry.key().len() + Self::GROUP_BYTES) as u64)?;
                        entry.insert(Set::default())
                    }
                };
                el.add_to(group);
            }
        }
        Ok(groups)
    }

    pub fn query_derived(&mut self, plan: &Plan) -> Result<Vec<Derived>> {
        // Derived elements only come from item clauses (`derived.a[...]`).
        if plan.inputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut cands: Vec<Derived> = self.get(&plan.inputs[0]).derived.clone();
        for other in &plan.inputs[1..] {
            let o = self.get(other);
            cands.retain(|d| o.derived.iter().any(|x| x.id == d.id && x.tname == d.tname));
        }
        let tags: Vec<&super::filter::TagFilter> = plan
            .tags
            .iter()
            .filter(|t| !matches!(t, super::filter::TagFilter::KeyRegex { .. }))
            .collect();
        cands.retain(|d| {
            let t = Tags::from_pairs(d.tags.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            tags.iter().all(|f| f.matches(&t))
        });
        if !plan.ifs.is_empty() {
            let keep = {
                let ev = Evaluator::new(self);
                let mut keep = Vec::new();
                for d in &cands {
                    ev.tick()?;
                    let mut ok = true;
                    for e in &plan.ifs {
                        if !truthy(&ev.s(
                            e,
                            Cx {
                                el: Some(El::D(d)),
                                pos: None,
                                key: None,
                            },
                        )?) {
                            ok = false;
                            break;
                        }
                    }
                    keep.push(ok);
                }
                keep
            };
            let mut i = 0;
            cands.retain(|_| {
                i += 1;
                keep[i - 1]
            });
        }
        Ok(cands)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_vectors() {
        let cases = [
            (BinOp::Add, "1", "0 ", "10 "),
            (BinOp::Add, " 1", "10", "11"),
            (BinOp::Add, " 1", "2_", " 12_"),
            (BinOp::Add, "5.5", "3.5", "9"),
            (BinOp::Add, "100000000000000000", "1", "100000000000000001"),
            (BinOp::Mul, "2", "6.5", "13"),
            (BinOp::Mul, "_2", "7", "NaN"),
            (BinOp::Sub, "2", "5", "-3"),
            (BinOp::Div, "8", "9", "0.88888888888889"),
            (BinOp::Eq, "9.5", "9.50", "1"),
            (BinOp::Eq, "nine", "nine ", "0"),
            (BinOp::Eq, "99", "99 ", "0"),
            (BinOp::Lt, "9.5", "10", "1"),
            (BinOp::Lt, "1", "a", "1"),
            (BinOp::Lt, " ", "1", "1"),
            (BinOp::Le, "a", "a.0", "1"),
            (BinOp::Le, "9.0", "9", "1"),
            (BinOp::And, "true", "", "0"),
            (BinOp::And, "false", "false", "1"),
            (BinOp::Or, "", "", "0"),
            (BinOp::Add, "010", "1", "11"),
            (BinOp::Add, "0x10", "1", "17"),
            (BinOp::Eq, "010", "8", "0"),
            (BinOp::Eq, "010", "10", "1"),
            (BinOp::Lt, "010", "9", "0"),
            (BinOp::Eq, "NaN", "NaN", "0"),
            (BinOp::Ne, "NaN", "NaN", "1"),
        ];
        for (op, l, r, want) in cases {
            assert_eq!(binary(op, l, r), want, "{l:?} {op:?} {r:?}");
        }
    }

    #[test]
    fn aggregator_vectors() {
        let cases: [(&str, &[&str], &str); 16] = [
            ("u", &[], ""),
            ("u", &["", "a", "", "a"], "a"),
            ("u", &["a", "", "b"], MULTIPLE),
            ("u", &["1", "1.0"], MULTIPLE),
            ("set", &["b", "", "a", "b", "10", "9"], "10;9;a;b"),
            ("min", &["10", "9", "a"], "10"),
            ("max", &["10", "9"], "10"),
            ("sum", &[], "0"),
            ("sum", &["1", "010", "0x10"], "27"),
            ("sum", &["9223372036854775807", "1"], "-9223372036854775808"),
            ("sum", &["1", "2.5", "3"], "6.5"),
            (
                "sum",
                &["9223372036854775807", "0.5"],
                "9.2233720368548e+18",
            ),
            ("sum", &["-0.0"], "0"),
            ("sum", &["1", "a"], "NaN"),
            ("sum", &["1", ""], "NaN"),
            ("sum", &["1.5", "", "2"], "NaN"),
        ];
        for (name, vals, want) in cases {
            let vals: Vec<String> = vals.iter().map(|v| v.to_string()).collect();
            assert_eq!(
                combined(name, &vals).as_deref(),
                Some(want),
                "{name} {vals:?}"
            );
        }
        assert_eq!(combined("avg", &[]), None);
    }

    #[test]
    fn leading_zeros_are_decimal() {
        assert_eq!(min_max(["010", "9"].into_iter(), false, false), "9");
        assert_eq!(min_max(["010", "9"].into_iter(), true, false), "10");
        assert_eq!(min_max(["010", "0x1", "a"].into_iter(), true, false), "a");
    }

    /// `printed_ll` is what printing a coordinate with 7 decimals and
    /// reading it again gives, bit for bit.
    #[test]
    fn coordinates_as_their_printed_forms_read() {
        let same = |y: u32, x: u32| {
            let p = crate::geo::Pt { y, x };
            let want = (
                dbl(&fix(p.lat(), 7)).unwrap(),
                dbl(&fix(p.lon(), 7)).unwrap(),
            );
            let got = printed_ll(p);
            // the sign of a zero aside, which no comparison sees
            assert_eq!(
                (got.0.to_bits() << 1, got.1.to_bits() << 1),
                (want.0.to_bits() << 1, want.1.to_bits() << 1),
                "{y} {x}"
            );
        };
        let ys = [
            10_000_000u32,
            10_000_001,
            909_999_999,
            910_000_000,
            910_000_001,
            1_810_000_000,
            1_809_999_999,
            1_398_500_000,
        ];
        let xs = [
            0x8000_0000u32,
            0x7FFF_FFFF,
            0x8000_0001,
            crate::geo::x_of_ilon(1_800_000_000),
            crate::geo::x_of_ilon(-1_800_000_000),
            crate::geo::x_of_ilon(23_500_000),
        ];
        for y in ys {
            for x in xs {
                same(y, x);
            }
        }
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..1_000_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            same(
                10_000_000 + (s % 1_800_000_001) as u32,
                crate::geo::x_of_ilon((((s >> 32) % 3_600_000_001) as i64 - 1_800_000_000) as i32),
            );
        }
    }

    /// rv-eval: `printed_ll` against the printed form over whole windows
    /// of coordinates and 20 million random positions.
    #[test]
    #[ignore]
    fn rv_printed_ll_wide() {
        let same = |y: u32, x: u32| {
            let p = crate::geo::Pt { y, x };
            let want = (
                dbl(&fix(p.lat(), 7)).unwrap(),
                dbl(&fix(p.lon(), 7)).unwrap(),
            );
            let got = printed_ll(p);
            assert!(
                got.0 == want.0 && got.1 == want.1,
                "{y} {x} {got:?} {want:?}"
            );
        };
        for c in [
            10_000_000u32,
            910_000_000,
            1_810_000_000,
            500_000_000,
            1_398_500_000,
            1_000_000_000,
        ] {
            for y in c.saturating_sub(200_000)..=c.saturating_add(200_000).min(1_810_000_000) {
                same(
                    y,
                    crate::geo::x_of_ilon((y as i64 - 910_000_000) as i32 * 2 % 1_800_000_000),
                );
            }
        }
        for k in -1_800_000_000i64..=-1_799_800_000 {
            same(910_000_000, crate::geo::x_of_ilon(k as i32));
            same(910_000_000, crate::geo::x_of_ilon(-k as i32));
        }
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            same(
                10_000_000 + (s % 1_800_000_001) as u32,
                crate::geo::x_of_ilon((((s >> 32) % 3_600_000_001) as i64 - 1_800_000_000) as i32),
            );
        }
    }

    #[test]
    fn list_vectors() {
        assert_eq!(trim_buggy(" a "), "a ");
        assert_eq!(trim_buggy("  a  "), "a  ");
        assert_eq!(trim_buggy(" a"), "a");
        assert_eq!(trim_buggy("a "), "a");
        assert_eq!(
            min_max("  foo".split(';').map(trim_buggy), true, true),
            "foo"
        );
        assert_eq!(
            min_max("1e3".split(';').map(trim_buggy), true, true),
            "1000"
        );
        assert_eq!(min_max("9;10".split(';').map(trim_buggy), true, true), "10");
        assert_eq!(min_max("9;10".split(';').map(trim_buggy), false, true), "9");
        assert_eq!(
            min_max(".;9;10".split(';').map(trim_buggy), true, true),
            "9"
        );
        assert_eq!(
            min_max("a;9;10".split(';').map(trim_buggy), false, true),
            "10"
        );
        assert_eq!(
            min_max("9 bis;10 bis".split(';').map(trim_buggy), true, true),
            "9 bis"
        );
        assert_eq!(lrs_isect("\t", "\n"), " ");
        assert_eq!(lrs_isect("a;;b", "a; "), " ;a");
        assert_eq!(lrs_union("a;b", "a; "), " ;a;b");
        assert_eq!(lrs_in("  ", "\t"), "1");
        assert_eq!(lrs_in("  ", ""), "0");
        assert_eq!(lrs_in("", "a;  ;c"), "1");
        assert_eq!(lrs_isect(" foo", " foo"), "foo");
        assert_eq!(min_max(["10", "9", ""].into_iter(), false, false), "10");
        assert_eq!(min_max(["10", "9"].into_iter(), false, false), "9");
    }
}

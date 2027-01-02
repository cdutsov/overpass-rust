// Contains code translated from C++ to Rust in 2026 from Overpass API,
// Copyright 2008-2018 Roland Olbricht et al. Modified by Chavdar Dutsov.
// GNU Affero General Public License, version 3 or later. See LICENSE and NOTICE.

//! The query statement: candidate generation and filtering per element type.

use std::borrow::Cow;

use super::fetch::{Fetch, Source, arc_ranges, ranges_for, ranges_near, tile_runs};
use super::filter::TagFilter;
use super::geom::{
    AroundSource, EGeom, PolyTest, Polygon, RectPos, rel_geoms, rel_geoms_near, way_geoms,
};
use super::set::Set;
use super::{Abort, Engine};
use crate::geo::{BBox, Cell, CodeRange, Rect, cell_in_ranges, intersect_ranges, tile_of};
use crate::model::*;
use crate::ql::ast::*;
use crate::store::Kind;
use crate::store::codec::{self, TagTest};
use crate::update::Stored;
use anyhow::Result;
use rustc_hash::FxHashSet as HashSet;
use std::io::Write;

/// Compiled clauses of one query statement.
#[derive(Default)]
pub struct Plan {
    pub ids: Option<Vec<Id>>,
    pub inputs: Vec<String>,
    pub tags: Vec<TagFilter>,
    pub bboxes: Vec<BBox>,
    pub arounds: Vec<(Option<String>, f64, Vec<(f64, f64)>)>,
    pub polys: Vec<Polygon>,
    pub newer: Vec<i64>,
    pub users: Vec<Vec<String>>,
    pub uids: Vec<Vec<u32>>,
    pub touched_users: Vec<Vec<String>>,
    pub touched_uids: Vec<Vec<u32>>,
    pub changed: Vec<(Stamp, Stamp)>,
    pub ifs: Vec<Expr>,
    pub recurse: Vec<(
        RecurseFilter,
        String,
        Option<String>,
        Option<Vec<i64>>,
        Option<(u32, u32)>,
    )>,
    pub recurse_ops: Vec<RecurseOp>,
    pub areas: Vec<(String, Option<Id>)>,
    pub pivots: Vec<String>,
    /// Elements already decoded that the other clauses narrow down (the
    /// relations of `rel_spatial_by_candidates`); taken by the query.
    pub given: std::sync::Mutex<Option<Set>>,
}

impl Plan {
    pub fn new(filters: &[Filter]) -> Result<Plan> {
        let mut p = Plan::default();
        for f in filters {
            match f {
                Filter::Ids(ids) => {
                    let mut ids = ids.clone();
                    ids.sort_unstable();
                    ids.dedup();
                    p.ids = Some(intersect_ids(p.ids.take(), ids));
                }
                Filter::Input(s) => p.inputs.push(s.clone()),
                Filter::BBox(b) => p.bboxes.push(*b),
                Filter::Around {
                    input,
                    radius,
                    points,
                } => p.arounds.push((input.clone(), *radius, points.clone())),
                Filter::Poly(pts) => p.polys.push(Polygon { pts: pts.clone() }),
                Filter::Newer(t) => p.newer.push(*t),
                Filter::User(n) => p.users.push(n.clone()),
                Filter::Uid(u) => p.uids.push(u.clone()),
                Filter::UserTouched(n) => p.touched_users.push(n.clone()),
                Filter::UidTouched(u) => p.touched_uids.push(u.clone()),
                Filter::Changed { since, until } => p.changed.push((*since, *until)),
                Filter::If(e) => p.ifs.push(e.clone()),
                Filter::Recurse {
                    kind,
                    input,
                    role,
                    positions,
                    count,
                } => p.recurse.push((
                    *kind,
                    input.clone(),
                    role.clone(),
                    positions.clone(),
                    *count,
                )),
                Filter::RecurseOp(op) => p.recurse_ops.push(*op),
                Filter::Area { set, id } => p.areas.push((set.clone(), *id)),
                Filter::Pivot(s) => p.pivots.push(s.clone()),
                Filter::HasKey(_)
                | Filter::NotKey(_)
                | Filter::Eq(..)
                | Filter::Ne(..)
                | Filter::Regex { .. }
                | Filter::KeyRegex { .. }
                | Filter::NotKeyRegex(_) => {
                    p.tags.extend(TagFilter::from_ast(f)?);
                }
            }
        }
        Ok(p)
    }

    /// Whether a filter needs the meta data (`Engine::meta_test`).
    fn tests_meta(&self) -> bool {
        !self.newer.is_empty() || !self.users.is_empty() || !self.uids.is_empty()
    }

    fn tests_touched(&self) -> bool {
        !self.touched_users.is_empty() || !self.touched_uids.is_empty()
    }

    pub(super) fn excludes_areas(&self) -> bool {
        // Pivot and recursion clauses select elements, never areas.
        self.tests_meta()
            || self.tests_touched()
            || !self.changed.is_empty()
            || !self.pivots.is_empty()
            || !self.recurse_ops.is_empty()
    }

    // An (if:) that needs neither geometry nor meta data is cheaper than
    // spatial tests. Run it first when it can save those tests.
    fn early_ifs(&self) -> bool {
        !self.ifs.is_empty() && self.has_spatial() && self.ifs.iter().all(is_cheap_expr)
    }

    fn has_spatial(&self) -> bool {
        !self.bboxes.is_empty()
            || !self.arounds.is_empty()
            || !self.polys.is_empty()
            || !self.areas.is_empty()
    }
}

type SpatialInputs<'a> = (
    &'a [std::rc::Rc<super::area::AreaCtx>],
    &'a [(AroundSource, f64)],
);

fn only_node(types: &Types) -> bool {
    types.node && !types.way && !types.relation && !types.area && !types.derived
}

/// A single criterion that the C++ parser turns into its own statement;
/// those ignore the global bbox.
fn is_standalone(types: &Types, filters: &[Filter]) -> bool {
    if filters.len() != 1 {
        return false;
    }
    let single = [
        types.node,
        types.way,
        types.relation,
        types.area,
        types.derived,
    ]
    .iter()
    .filter(|b| **b)
    .count()
        == 1;
    let nwr = types.node && types.way && types.relation;
    match &filters[0] {
        Filter::BBox(_) | Filter::Around { .. } | Filter::Poly(_) => only_node(types),
        Filter::Ids(_) => single && !types.area && !types.derived,
        Filter::Recurse { .. } => !nwr,
        _ => false,
    }
}

/// Whether an expression evaluates from the element alone, without node
/// coordinates or meta data.
fn is_cheap_expr(e: &Expr) -> bool {
    match e {
        Expr::Lit(_) | Expr::Tag(_) | Expr::Generic | Expr::SetProp { .. } => true,
        Expr::Call(name, args) => {
            !matches!(
                name.as_str(),
                "geom"
                    | "length"
                    | "center"
                    | "trace"
                    | "hull"
                    | "lat"
                    | "lon"
                    | "per_vertex"
                    | "angle"
                    | "pt"
                    | "lstr"
                    | "poly"
                    | "version"
                    | "timestamp"
                    | "changeset"
                    | "uid"
                    | "user"
            ) && args.iter().all(is_cheap_expr)
        }
        Expr::Agg { .. } => false,
        Expr::Unary(_, a) => is_cheap_expr(a),
        Expr::Binary(_, a, b) => is_cheap_expr(a) && is_cheap_expr(b),
        Expr::Ternary(a, b, c) => is_cheap_expr(a) && is_cheap_expr(b) && is_cheap_expr(c),
    }
}

/// The C++ statement name of a query that is a standalone criterion, as
/// error messages show it ("Query timed out in \"bbox-query\" ...").
pub fn standalone_name(types: &Types, filters: &[Filter]) -> Option<&'static str> {
    if !is_standalone(types, filters) {
        return None;
    }
    Some(match &filters[0] {
        Filter::BBox(_) => "bbox-query",
        Filter::Around { .. } => "around",
        Filter::Poly(_) => "polygon-query",
        Filter::Ids(_) => "id-query",
        Filter::Recurse { .. } => "recurse",
        _ => return None,
    })
}

/// Element access common to nodes, ways and relations.
pub trait QElem: Stored {
    fn tags_of(&self) -> &Tags;
    fn from_set(s: &Set) -> &Vec<Self>;
    fn from_set_mut(s: &mut Set) -> &mut Vec<Self>;
    fn etype() -> ElemType;
    fn geoms(f: &Fetch, elems: &[&Self]) -> Result<Vec<EGeom>>;
    /// Geometry sufficient for a test against one bbox only (`rects`).
    fn bbox_geoms(f: &Fetch, elems: &[&Self], _rects: &[Rect]) -> Result<Vec<EGeom>> {
        Self::geoms(f, elems)
    }
    /// Geometry sufficient for bbox, around and poly tests whose regions
    /// meet the stored boxes `near` accepts (relations: see
    /// `rel_geoms_near`, which also asks it about cells).
    fn near_geoms(f: &Fetch, elems: &[&Self], _near: &dyn Fn(&Rect) -> bool) -> Result<Vec<EGeom>> {
        Self::geoms(f, elems)
    }
    fn as_el(&self) -> super::eval::El<'_>;
    /// `(area)` clause test.
    fn area_keep<W: Write>(
        eng: &Engine<'_, W>,
        ctx: &super::area::AreaCtx,
        elems: &[&Self],
    ) -> Result<Vec<bool>>;
    /// Bounding rectangle stored with the element (ways and relations).
    fn stored_bbox(&self) -> Option<Rect> {
        None
    }
    /// The element can never match a spatial clause (way with a missing
    /// node, relation without usable members).
    fn spatially_empty(&self) -> bool {
        false
    }
    /// The position of a node: its whole geometry.
    fn point(&self) -> Option<crate::geo::Pt> {
        None
    }
}

impl QElem for Node {
    fn tags_of(&self) -> &Tags {
        &self.tags
    }
    fn point(&self) -> Option<crate::geo::Pt> {
        Some(self.pos)
    }
    fn from_set(s: &Set) -> &Vec<Self> {
        &s.nodes
    }
    fn from_set_mut(s: &mut Set) -> &mut Vec<Self> {
        &mut s.nodes
    }
    fn etype() -> ElemType {
        ElemType::Node
    }
    fn geoms(_f: &Fetch, elems: &[&Self]) -> Result<Vec<EGeom>> {
        Ok(elems.iter().map(|n| EGeom::Point(n.pos)).collect())
    }
    fn as_el(&self) -> super::eval::El<'_> {
        super::eval::El::N(self)
    }
    fn area_keep<W: Write>(
        eng: &Engine<'_, W>,
        ctx: &super::area::AreaCtx,
        elems: &[&Self],
    ) -> Result<Vec<bool>> {
        eng.area_keep_nodes(ctx, elems)
    }
}
impl QElem for Way {
    fn tags_of(&self) -> &Tags {
        &self.tags
    }
    fn from_set(s: &Set) -> &Vec<Self> {
        &s.ways
    }
    fn from_set_mut(s: &mut Set) -> &mut Vec<Self> {
        &mut s.ways
    }
    fn etype() -> ElemType {
        ElemType::Way
    }
    fn geoms(f: &Fetch, elems: &[&Self]) -> Result<Vec<EGeom>> {
        way_geoms(f, elems)
    }
    fn as_el(&self) -> super::eval::El<'_> {
        super::eval::El::W(self)
    }
    fn area_keep<W: Write>(
        eng: &Engine<'_, W>,
        ctx: &super::area::AreaCtx,
        elems: &[&Self],
    ) -> Result<Vec<bool>> {
        eng.area_keep_ways(ctx, elems)
    }
    fn stored_bbox(&self) -> Option<Rect> {
        Some(self.bbox)
    }
    fn spatially_empty(&self) -> bool {
        self.missing
    }
}
impl QElem for Relation {
    fn tags_of(&self) -> &Tags {
        &self.tags
    }
    fn from_set(s: &Set) -> &Vec<Self> {
        &s.rels
    }
    fn from_set_mut(s: &mut Set) -> &mut Vec<Self> {
        &mut s.rels
    }
    fn etype() -> ElemType {
        ElemType::Relation
    }
    fn geoms(f: &Fetch, elems: &[&Self]) -> Result<Vec<EGeom>> {
        rel_geoms(f, elems)
    }
    fn bbox_geoms(f: &Fetch, elems: &[&Self], rects: &[Rect]) -> Result<Vec<EGeom>> {
        super::geom::rel_geoms_for_bbox(f, elems, rects)
    }
    fn near_geoms(f: &Fetch, elems: &[&Self], near: &dyn Fn(&Rect) -> bool) -> Result<Vec<EGeom>> {
        rel_geoms_near(f, elems, near)
    }
    fn as_el(&self) -> super::eval::El<'_> {
        super::eval::El::R(self)
    }
    fn area_keep<W: Write>(
        eng: &Engine<'_, W>,
        ctx: &super::area::AreaCtx,
        elems: &[&Self],
    ) -> Result<Vec<bool>> {
        eng.area_keep_rels(ctx, elems)
    }
    fn stored_bbox(&self) -> Option<Rect> {
        Some(self.bbox)
    }
    fn spatially_empty(&self) -> bool {
        !self.spatial
    }
}

/// Integer node-in-bbox test (C++ `Bbox_Filter` for nodes).
fn node_in_bbox(p: crate::geo::Pt, b: &BBox) -> bool {
    node_test(b)(p)
}

/// `node_in_bbox` with the box converted once.
fn node_test(b: &BBox) -> impl Fn(crate::geo::Pt) -> bool {
    use crate::geo::{ilat, ilon};
    let (s, n, w, e) = (ilat(b.south), ilat(b.north), ilon(b.west), ilon(b.east));
    move |p| {
        let (la, lo) = (p.y, p.ilon());
        s <= la && la <= n && ((w <= lo && lo <= e) || (e < w && (lo >= w || lo <= e)))
    }
}

/// Way test: ways with a missing node do not have a geometry and never match.
/// A way passes when an end of one of its segments passes the node test,
/// so a node on a box edge takes its way (the f64 latitude of such a node
/// can lie 1e-14 outside the edge), and otherwise when a segment crosses
/// the box. The ends of a segment taken across the antimeridian do not
/// count: C++ tests the segment only (`bbox_intersects`), which then meets
/// a box east or west of the antimeridian only when the box holds both
/// ends.
fn line_in_bbox(v: &[Option<crate::geo::Pt>], b: &BBox) -> bool {
    if v.is_empty() || v.iter().any(|p| p.is_none()) {
        return false;
    }
    let inside = node_test(b);
    let pts: Vec<crate::geo::Pt> = v.iter().flatten().copied().collect();
    if pts.len() == 1 {
        return inside(pts[0]);
    }
    let ll = |p: crate::geo::Pt| (p.lat(), p.lon());
    pts.windows(2)
        .any(|w| (inside(w[0]) || inside(w[1])) && !crate::geo::bbox_across(ll(w[0]), ll(w[1])))
        || pts
            .windows(2)
            .any(|w| crate::geo::bbox_intersects(b, ll(w[0]), ll(w[1])))
}

/// Element-type specific bbox test (spec §5).
fn geom_in_bbox(g: &EGeom, b: &BBox) -> bool {
    match g {
        EGeom::Point(p) => node_in_bbox(*p, b),
        EGeom::Line(v) => line_in_bbox(v, b),
        EGeom::Multi { points, lines } => {
            let inside = node_test(b);
            points.iter().any(|p| inside(*p)) || lines.iter().any(|l| line_in_bbox(l, b))
        }
        EGeom::Empty => false,
    }
}

/// Bounds shared by the stored-box tests and the geometry batches.
struct Spatial<'a> {
    plan: &'a Plan,
    areas: &'a [std::rc::Rc<super::area::AreaCtx>],
    arounds: &'a [(AroundSource, f64)],
    bbox_rects: Vec<Vec<Rect>>,
    around_rects: Vec<Cow<'a, [Rect]>>,
    poly_rects: Vec<Vec<Rect>>,
    polys: std::cell::OnceCell<Vec<PolyTest>>,
    poly_boxes: bool,
    arcs: bool,
    only_bbox: bool,
}

fn grow(r: &Rect) -> Rect {
    Rect {
        y0: r.y0.saturating_sub(1),
        x0: r.x0.saturating_sub(1),
        y1: r.y1.saturating_add(1),
        x1: r.x1.saturating_add(1),
    }
}

impl<'a> Spatial<'a> {
    fn new(
        plan: &'a Plan,
        areas: &'a [std::rc::Rc<super::area::AreaCtx>],
        arounds: &'a [(AroundSource, f64)],
    ) -> Self {
        Self {
            plan,
            areas,
            arounds,
            bbox_rects: plan.bboxes.iter().map(|b| b.rects()).collect(),
            around_rects: arounds.iter().map(|(s, r)| s.bbox_rects(*r)).collect(),
            poly_rects: plan.polys.iter().map(|p| p.bbox().rects()).collect(),
            polys: std::cell::OnceCell::new(),
            poly_boxes: !plan.polys.is_empty() && way_boxes_on() && rel_boxes_on(),
            // Great-circle edges can pass north or south of the stored box.
            arcs: !arounds.is_empty() || areas.iter().any(|c| c.has_implicit()),
            only_bbox: arounds.is_empty() && plan.polys.is_empty() && plan.areas.is_empty(),
        }
    }

    // Skip building edge rows when every candidate lies outside the bounds.
    fn polys(&self) -> &[PolyTest] {
        self.polys
            .get_or_init(|| self.plan.polys.iter().map(|p| p.prepare()).collect())
    }

    fn bbox_position(&self, b: &Rect) -> RectPos {
        let mut pos = RectPos::Inside;
        for rs in &self.bbox_rects {
            if !rs.iter().any(|r| grow(r).intersects(b)) {
                return RectPos::Apart;
            }
            if !rs
                .iter()
                .any(|r| r.y0 < b.y0 && r.x0 < b.x0 && b.y1 < r.y1 && b.x1 < r.x1)
            {
                pos = RectPos::Border;
            }
        }
        pos
    }

    fn outside_bounds(&self, b: &Rect) -> bool {
        let arc = if self.arcs { b.arc_box() } else { *b };
        self.arounds
            .iter()
            .zip(&self.around_rects)
            .any(|((s, _), rs)| !s.near_box(rs, &arc))
            || self
                .poly_rects
                .iter()
                .any(|rs| rs.iter().all(|r| !grow(r).intersects(b)))
            || self.areas.iter().any(|c| {
                let bounds = if c.has_implicit() { &arc } else { b };
                c.rects.iter().all(|r| !grow(r).intersects(bounds))
            })
    }

    // A way or relation that isn't spatially empty has a vertex inside
    // every polygon that strictly contains its box.
    fn polygon_position(&self, b: &Rect) -> RectPos {
        let mut pos = RectPos::Inside;
        for p in self.polys() {
            match p.rect_pos(b) {
                RectPos::Apart => return RectPos::Apart,
                RectPos::Inside => {}
                RectPos::Border => pos = RectPos::Border,
            }
        }
        pos
    }

    fn box_result(&self, bbox: RectPos, poly: RectPos) -> RectPos {
        #[cfg(test)]
        if self.poly_boxes && poly != RectPos::Border {
            let (pass, fail) = tests::POLY_BOXES.get();
            tests::POLY_BOXES.set(if poly == RectPos::Apart {
                (pass, fail + 1)
            } else {
                (pass + 1, fail)
            });
        }
        if poly == RectPos::Apart {
            RectPos::Apart
        } else if bbox == RectPos::Inside
            && poly == RectPos::Inside
            && self.arounds.is_empty()
            && self.plan.areas.is_empty()
        {
            RectPos::Inside
        } else {
            RectPos::Border
        }
    }

    // A relation member can contribute to any one of the clauses. For
    // around, include the bulge of edges that a cell may hold.
    fn near(&self, b: &Rect) -> bool {
        self.bbox_rects
            .iter()
            .any(|rs| rs.iter().any(|r| grow(r).intersects(b)))
            || self.near_around(b)
            || (!b.is_empty() && self.polys().iter().any(|p| p.rect_pos(b) != RectPos::Apart))
    }

    fn near_around(&self, b: &Rect) -> bool {
        if self.arounds.is_empty() {
            return false;
        }
        let arc = b.arc_box();
        self.arounds
            .iter()
            .zip(&self.around_rects)
            .any(|((s, _), rs)| s.near_box(rs, &arc))
    }

    fn geometries<T: QElem>(&self, f: &Fetch, part: &[&T]) -> Result<Vec<EGeom>> {
        if self.only_bbox && self.bbox_rects.len() == 1 {
            T::bbox_geoms(f, part, &self.bbox_rects[0])
        } else if reduce_rel_geoms(self.plan) {
            T::near_geoms(f, part, &|b| self.near(b))
        } else {
            T::geoms(f, part)
        }
    }
}

fn matches_geometry(
    g: &EGeom,
    bboxes: &[BBox],
    arounds: &[(AroundSource, f64)],
    fine: &[Option<std::sync::Arc<AroundSource>>],
    polys: &[PolyTest],
    limits: &super::fetch::Limits,
) -> Result<bool> {
    limits.check()?;
    if !bboxes.iter().all(|b| geom_in_bbox(g, b)) {
        return Ok(false);
    }
    if !arounds
        .iter()
        .zip(fine)
        .all(|((src, r), fine)| around_match_with(src, fine.as_deref(), g, *r))
    {
        return Ok(false);
    }
    for p in polys {
        if !p.matches_checked(g, limits)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl<'s, W: Write> Engine<'s, W> {
    pub fn query(&mut self, types: &Types, filters: &[Filter]) -> Result<Set> {
        if let [Filter::Pivot(set)] = filters
            && only_node(types)
        {
            return self.standalone_pivot(set);
        }
        let filters = self.with_global_bbox(types, filters);
        let plan = Plan::new(&filters)?;
        let mut out = Set::default();
        self.query_elements(types, &filters, &plan, &mut out)?;
        if types.derived {
            out.derived = self.query_derived(&plan)?;
        }
        Ok(out)
    }

    fn with_global_bbox<'a>(&self, types: &Types, filters: &'a [Filter]) -> Cow<'a, [Filter]> {
        let mut filters = Cow::Borrowed(filters);
        if let Some(b) = self.settings.bbox
            && b.south <= b.north
            && !is_standalone(types, &filters)
        {
            filters.to_mut().push(Filter::BBox(b));
        }
        filters
    }

    // `node(pivot.s)` alone returns nodes, ways and relations (C++ quirk).
    // The global bbox does not apply.
    fn standalone_pivot(&mut self, set: &str) -> Result<Set> {
        let inp = self.get(set);
        let mut out = self.pivot(&inp)?;
        let current: Vec<_> = inp
            .ways
            .iter()
            .filter(|w| w.expires == NOW)
            .cloned()
            .collect();
        out.ways = super::set::merge(&out.ways, &current);
        Ok(out)
    }

    // Area polygons and around sources are shared by all element types.
    fn query_elements(
        &mut self,
        types: &Types,
        filters: &[Filter],
        plan: &Plan,
        out: &mut Set,
    ) -> Result<()> {
        if !(types.node || types.way || types.relation || types.area) {
            return Ok(());
        }
        let mut area_ctxs = Vec::new();
        for (set, id) in &plan.areas {
            area_ctxs.push(self.shared_area_ctx(set, *id)?);
        }
        let arounds = self.prepare_arounds(plan)?;
        self.select_elements(types, filters, plan, (&area_ctxs, &arounds), out)
    }

    fn select_elements(
        &mut self,
        types: &Types,
        filters: &[Filter],
        plan: &Plan,
        pre: SpatialInputs<'_>,
        out: &mut Set,
    ) -> Result<()> {
        if types.node {
            out.nodes = self.query_type::<Node>(plan, pre)?;
        }
        if types.way {
            out.ways = self.query_type::<Way>(plan, pre)?;
        }
        if types.relation {
            out.rels = self.query_relations(types, filters, plan, pre, out)?;
        }
        if types.area {
            self.query_area_elements(plan, pre, out)?;
        }
        Ok(())
    }

    fn prepare_arounds(&self, plan: &Plan) -> Result<Vec<(AroundSource, f64)>> {
        let mut arounds = Vec::new();
        for (input, radius, points) in &plan.arounds {
            let mut src = self.around_source(input, points)?;
            // A source of a million ways takes seconds to index.
            self.check()?;
            src.prepare(*radius);
            self.check()?;
            arounds.push((src, *radius));
        }
        Ok(arounds)
    }

    fn query_relations(
        &mut self,
        types: &Types,
        filters: &[Filter],
        plan: &Plan,
        pre: SpatialInputs<'_>,
        out: &Set,
    ) -> Result<Vec<Relation>> {
        // With a single around clause the member path can reuse the nodes
        // and ways already selected by this statement.
        let found = (types.node && types.way && matches!(filters, [Filter::Around { .. }]))
            .then_some((&out.nodes[..], &out.ways[..]));
        match self.rel_spatial_by_members(filters, pre.1, found)? {
            Some(rplan) => self.query_type::<Relation>(&rplan, (pre.0, &[])),
            None => self.query_type::<Relation>(plan, pre),
        }
    }

    fn query_area_elements(
        &mut self,
        plan: &Plan,
        pre: SpatialInputs<'_>,
        out: &mut Set,
    ) -> Result<()> {
        out.areas = self.query_areas(plan)?;
        // `area` queries also return matching closed ways.
        let mut ways = self.query_type::<Way>(plan, pre)?;
        ways.retain(|w| !w.nodes.is_empty() && w.nodes.first() == w.nodes.last());
        out.ways = super::set::merge(&out.ways, &ways);
        Ok(())
    }

    /// The polygons of an `(area.set:id)` clause, built once for the
    /// statements that follow each other with the same input set (the same
    /// stored set, not only the same name) and id: the members of
    /// `(rel(area.c)[name="x"];rel(area.c)["name:en"="x"];...)` over a
    /// country each read the same tens of thousands of area tiles.
    fn shared_area_ctx(
        &mut self,
        set: &str,
        id: Option<Id>,
    ) -> Result<std::rc::Rc<super::area::AreaCtx>> {
        let input = self.get(set);
        if let Some((s, i, ctx)) = &self.area_ctx_last {
            if std::rc::Weak::ptr_eq(s, &std::rc::Rc::downgrade(&input)) && *i == id {
                #[cfg(test)]
                tests::AREA_CTX_SHARED.set(tests::AREA_CTX_SHARED.get() + 1);
                return Ok(ctx.clone());
            }
        }
        // the last one goes before the next is built
        self.area_ctx_last = None;
        self.area_ranges_last.clear();
        self.area_kept_bytes = 0;
        let ctx = std::rc::Rc::new(self.area_ctx(set, id)?);
        // Kept for the statements after this one only up to AREA_KEEP_MAX
        // and within the memory limit, and counted against it while kept:
        // the closed ways of a large input set go with their statement.
        let bytes = ctx.kept_bytes();
        if bytes <= area_keep_max() && self.check_memory(bytes).is_ok() {
            self.area_ctx_last = Some((std::rc::Rc::downgrade(&input), id, ctx.clone()));
            self.area_kept_bytes = bytes;
        }
        Ok(ctx)
    }

    /// The cell ranges to read for a statement whose only spatial clause is
    /// the shared `(area)` clause (`shared_area_ctx`), kept with it per
    /// element kind: what `spatial_rects` and `ranges_for` give for that
    /// single clause. The ranges of a country come from tens of thousands
    /// of tile rectangles, and every statement of
    /// `(rel(area.c)[name="x"];rel(area.c)["name:en"="x"];...)` needs them.
    /// None for every other statement.
    fn area_ranges(
        &mut self,
        kind: Kind,
        plan: &Plan,
        arounds: &[(AroundSource, f64)],
        area_ctxs: &[std::rc::Rc<super::area::AreaCtx>],
    ) -> Option<Vec<CodeRange>> {
        let [ctx] = area_ctxs else { return None };
        if !plan.bboxes.is_empty() || !plan.polys.is_empty() || !arounds.is_empty() {
            return None;
        }
        if !self
            .area_ctx_last
            .as_ref()
            .is_some_and(|(_, _, last)| std::rc::Rc::ptr_eq(last, ctx))
        {
            return None;
        }
        #[cfg(test)]
        tests::REGION.set(Some("area"));
        let arcs = ctx.has_implicit();
        // ways and relations lie in the same cells (`ranges_for`, `arc_ranges`)
        let kind = if kind == Kind::Node {
            Kind::Node
        } else {
            Kind::Way
        };
        if let Some((_, _, r)) = self
            .area_ranges_last
            .iter()
            .find(|(k, a, _)| *k == kind && *a == arcs)
        {
            #[cfg(test)]
            tests::AREA_RANGES_SHARED.set(tests::AREA_RANGES_SHARED.get() + 1);
            return Some(r.to_vec());
        }
        let r = std::rc::Rc::new(if arcs {
            arc_ranges(kind, &ctx.rects)
        } else {
            ctx.cell_ranges(kind).into_owned()
        });
        let bytes = (r.capacity() * std::mem::size_of::<CodeRange>()) as u64;
        if self.area_kept_bytes + bytes <= area_keep_max() && self.check_memory(bytes).is_ok() {
            self.area_ranges_last.push((kind, arcs, r.clone()));
            self.area_kept_bytes += bytes;
        }
        Some(r.to_vec())
    }

    fn around_source(&self, input: &Option<String>, points: &[(f64, f64)]) -> Result<AroundSource> {
        let mut src = AroundSource::default();
        if !points.is_empty() {
            src.add_line(points);
            return Ok(src);
        }
        let set = self.get(input.as_deref().unwrap_or("_"));
        for n in &set.nodes {
            src.points.push((n.pos.lat(), n.pos.lon()));
        }
        // The source is the union of the member geometries. Shared route
        // members only need one copy in the distance index.
        let (member_nodes, member_ways) = member_ids(set.rels.iter());
        self.check()?;
        if !member_nodes.is_empty() {
            let pos = self.f.node_positions(&member_nodes)?;
            src.points.extend(
                member_nodes
                    .iter()
                    .filter_map(|id| pos.get(id))
                    .map(|p| (p.lat(), p.lon())),
            );
        }
        let member_ways = if member_ways.is_empty() {
            Vec::new()
        } else {
            self.f.ways_untagged(&member_ways)?
        };
        self.add_around_ways(&mut src, &set.ways, &member_ways)?;
        Ok(src)
    }

    fn add_around_ways(
        &self,
        src: &mut AroundSource,
        ways: &[Way],
        member_ways: &[Way],
    ) -> Result<()> {
        let use_boxes = ways.len() + member_ways.len() >= lazy_min();
        let mut whole = Vec::new();
        for way in ways.iter().chain(member_ways) {
            if use_boxes && way.bbox.is_empty() {
                continue;
            }
            if use_boxes && lazy_way(way) {
                src.add_lazy(way);
            } else {
                whole.push(way);
            }
        }
        for geom in way_geoms(&self.f, &whole)? {
            src.add(&geom);
        }
        Ok(())
    }

    /// The vertices of the lazy ways of the source that come near one of
    /// the geometries, as a source of their own for `around_match_with`;
    /// None when there are none.
    fn around_fine(
        &self,
        src: &AroundSource,
        r: f64,
        geoms: &[EGeom],
    ) -> Result<Option<std::sync::Arc<AroundSource>>> {
        if !src.has_lazy() {
            return Ok(None);
        }
        if let Some(full) = src.lazy_full() {
            return Ok(Some(full));
        }
        let boxes: Vec<Rect> = geoms.iter().filter_map(geom_box).collect();
        let mut ways = src.lazy_near(&boxes);
        if ways.is_empty() {
            return Ok(None);
        }
        // Batches of candidates all over the region each come near most
        // ways: once as many were loaded as there are, all are loaded and
        // kept for the rest of the statement.
        let all = src.lazy_loaded(ways.len());
        if all {
            ways = src.lazy_all();
        }
        #[cfg(test)]
        tests::LAZY_LOADED.set(tests::LAZY_LOADED.get() + ways.len());
        self.check()?;
        let ids: Vec<Id> = ways.iter().flat_map(|w| w.iter().copied()).collect();
        let pos = self.f.node_positions(&ids)?;
        drop(ids);
        self.check()?;
        let mut fine = AroundSource::default();
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for w in ways {
            pts.clear();
            // a way with a missing node contributes nothing
            if w.iter()
                .all(|id| pos.get(id).map(|p| pts.push((p.lat(), p.lon()))).is_some())
            {
                fine.add_line(&pts);
            }
        }
        fine.prepare_index(r);
        let fine = std::sync::Arc::new(fine);
        if all {
            src.set_lazy_full(fine.clone());
        }
        Ok(Some(fine))
    }

    /// Which of the geometries pass the `around` test of the source.
    fn around_pass(&self, src: &AroundSource, r: f64, geoms: &[EGeom]) -> Result<Vec<bool>> {
        let fine = self.around_fine(src, r, geoms)?;
        Ok(super::par_map(geoms, 512, |g| {
            around_match_with(src, fine.as_deref(), g, r)
        }))
    }

    /// Candidate ids from all clauses that collect data directly.
    ///
    /// Input sets (`node.a.b`) are read in place: the elements of the
    /// smallest source that every input set holds (sets are sorted by id)
    /// and that pass the tag filters are the only ones copied. A statement
    /// such as `nwr.named[name~"x"]` over a large set, or `node._.stops`
    /// inside a loop, does not copy the sets it reads.
    fn collected<T: QElem>(&mut self, plan: &Plan) -> Result<Option<Vec<T>>> {
        let mut sources = self.direct_sources::<T>(plan)?;
        let inputs: Vec<_> = plan.inputs.iter().map(|name| self.get(name)).collect();
        let input_vecs: Vec<_> = inputs.iter().map(|s| T::from_set(s)).collect();
        self.collect_recursions::<T>(plan, &input_vecs, &mut sources)?;
        for op in &plan.recurse_ops {
            let inp = self.get("_");
            let mut r = self.recurse_constraint(*op, &inp)?;
            sources.push(std::mem::take(T::from_set_mut(&mut r)));
        }
        for set in &plan.pivots {
            sources.push(self.pivot_source::<T>(set)?);
        }
        if sources.is_empty() && inputs.is_empty() {
            return Ok(None);
        }
        if self.f.time() == NOW {
            Ok(Some(Self::current_intersection(plan, input_vecs, sources)))
        } else {
            self.past_intersection(plan, input_vecs, sources).map(Some)
        }
    }

    fn direct_sources<T: QElem>(&self, plan: &Plan) -> Result<Vec<Vec<T>>> {
        let mut sources = Vec::new();
        if let Some(mut given) = plan.given.lock().unwrap_or_else(|e| e.into_inner()).take() {
            sources.push(std::mem::take(T::from_set_mut(&mut given)));
        }
        if let Some(ids) = &plan.ids {
            sources.push(self.f.by_ids::<T>(ids)?);
        }
        for (since, until) in &plan.changed {
            let (since, until) = self.changed_span(*since, *until);
            let ids = self.f.changed_ids(T::KIND, since, until)?;
            sources.push(self.f.by_ids::<T>(&ids)?);
        }
        Ok(sources)
    }

    fn collect_recursions<T: QElem>(
        &mut self,
        plan: &Plan,
        inputs: &[&Vec<T>],
        sources: &mut Vec<Vec<T>>,
    ) -> Result<()> {
        // With an input set (`node.a(w.b)`), a down recursion that refers to
        // more elements than the smallest input set holds is tested on the
        // elements of that set: the elements `b` refers to are not fetched.
        let smallest = inputs.iter().copied().min_by_key(|v| v.len());
        let mut cands = None;
        for (kind, input, role, positions, count) in &plan.recurse {
            let inp = self.get(input);
            if let Some(base) = smallest.filter(|base| {
                Self::down_ref_count(*kind, &inp, positions.as_deref(), T::etype())
                    .is_some_and(|n| n > base.len())
            }) {
                let cands = cands.get_or_insert_with(|| base.iter().map(|e| e.id()).collect());
                if let Some(hit) = Self::down_refs_among(
                    *kind,
                    &inp,
                    role.as_deref(),
                    positions.as_deref(),
                    T::etype(),
                    cands,
                ) {
                    sources.push(
                        base.iter()
                            .filter(|e| hit.contains(&e.id()))
                            .cloned()
                            .collect(),
                    );
                    continue;
                }
            }
            let mut r = self.recurse_filter(
                *kind,
                &inp,
                role.as_deref(),
                positions.as_deref(),
                *count,
                T::etype(),
            )?;
            sources.push(std::mem::take(T::from_set_mut(&mut r)));
        }
        Ok(())
    }

    fn pivot_source<T: QElem>(&mut self, set: &str) -> Result<Vec<T>> {
        let inp = self.get(set);
        let mut r = self.pivot(&inp)?;
        let mut v = std::mem::take(T::from_set_mut(&mut r));
        if T::KIND == Kind::Way {
            // `way(pivot)` passes all ways of the input set through.
            v.extend(
                T::from_set(&inp)
                    .iter()
                    .filter(|e| e.expires() == NOW)
                    .cloned(),
            );
            v.sort_by_key(|e| e.set_key());
            v.dedup_by_key(|e| e.set_key());
        }
        Ok(v)
    }

    fn past_intersection<T: QElem>(
        &self,
        plan: &Plan,
        mut input_vecs: Vec<&Vec<T>>,
        mut sources: Vec<Vec<T>>,
    ) -> Result<Vec<T>> {
        // Elements of set inputs win: they may have another state than what
        // the other clauses read, which only restrict by id.
        input_vecs.sort_by_key(|s| s.len());
        sources.sort_by_key(|s| s.len());
        let from_sets = !input_vecs.is_empty() || !plan.pivots.is_empty();
        let mut it = input_vecs.into_iter();
        let mut acc = it.next().cloned().unwrap_or_else(|| sources.remove(0));
        for s in it {
            let keys: HashSet<(Id, Stamp)> = s.iter().map(|e| e.set_key()).collect();
            acc.retain(|e| keys.contains(&e.set_key()));
        }
        for s in sources {
            let ids: HashSet<Id> = s.iter().map(Stored::id).collect();
            acc.retain(|e| ids.contains(&e.id()));
        }
        if from_sets {
            acc = self.f.states_for_set(acc)?;
        }
        Ok(acc)
    }

    fn current_intersection<T: QElem>(
        plan: &Plan,
        mut input_vecs: Vec<&Vec<T>>,
        mut sources: Vec<Vec<T>>,
    ) -> Vec<T> {
        debug_assert!(input_vecs.iter().all(|v| v.is_sorted_by_key(|e| e.id())));
        let holds = |v: &Vec<T>, id: Id| v.binary_search_by_key(&id, |e| e.id()).is_ok();
        if sources.is_empty() {
            input_vecs.sort_by_key(|v| v.len());
            let (base, rest) = input_vecs.split_first().unwrap();
            let acc = base
                .iter()
                .filter(|e| {
                    rest.iter().all(|v| holds(v, e.id()))
                        && plan.tags.iter().all(|t| t.matches(e.tags_of()))
                })
                .cloned()
                .collect();
            return acc;
        }
        sources.sort_by_key(|s| s.len());
        let mut it = sources.into_iter();
        let mut acc = it.next().unwrap();
        for s in it {
            let ids: HashSet<Id> = s.iter().map(|e| e.id()).collect();
            acc.retain(|e| ids.contains(&e.id()));
        }
        acc.retain(|e| input_vecs.iter().all(|v| holds(v, e.id())));
        acc
    }

    /// The relations of the input sets of a statement (`rel.a.b`: those in
    /// every set) that pass `keep`, in the order of the first set.
    fn input_rels(&self, inputs: &[String], keep: impl Fn(&Relation) -> bool) -> Vec<Relation> {
        let Some((first, rest)) = inputs.split_first() else {
            return Vec::new();
        };
        let Some(first) = self.lookup(first) else {
            return Vec::new();
        };
        let rest: Vec<HashSet<Id>> = rest
            .iter()
            .map(|n| {
                self.lookup(n)
                    .map(|s| s.rels.iter().map(|r| r.id).collect())
                    .unwrap_or_default()
            })
            .collect();
        first
            .rels
            .iter()
            .filter(|r| rest.iter().all(|ids| ids.contains(&r.id)) && keep(r))
            .cloned()
            .collect()
    }

    /// The most restrictive single spatial clause, for range selection
    /// (`Region`).
    fn spatial_rects<'a>(
        &self,
        plan: &Plan,
        arounds: &'a [(AroundSource, f64)],
        area_ctxs: &'a [std::rc::Rc<super::area::AreaCtx>],
    ) -> Result<Option<Region<'a>>> {
        // the cost of an around cover is kept with its source
        type Opt<'a> = (
            &'static str,
            Cow<'a, [Rect]>,
            bool,
            Option<&'a AroundSource>,
        );
        let mut options: Vec<Opt<'a>> = plan
            .bboxes
            .iter()
            .map(|b| ("bbox", Cow::Owned(b.rects()), false, None))
            .collect();
        options.extend(
            plan.polys
                .iter()
                .map(|p| ("poly", Cow::Owned(p.bbox().rects()), false, None)),
        );
        options.extend(
            arounds
                .iter()
                .map(|(src, r)| ("around", src.bbox_rects(*r), true, Some(src))),
        );
        options.extend(
            area_ctxs
                .iter()
                .map(|c| ("area", Cow::Borrowed(&c.rects[..]), c.has_implicit(), None)),
        );
        let one = options.len() == 1;
        let mut costs = Vec::with_capacity(options.len());
        let mut best: Option<(u64, usize, &'static str, Cow<'a, [Rect]>, bool)> = None;
        for (i, (what, rects, arcs, cost)) in options.into_iter().enumerate() {
            let n = match cost {
                _ if one => 0,
                Some(src) => *src.cost.get_or_init(|| around_cost(src, &rects)),
                None => region_cost(&rects),
            };
            costs.push(n);
            if best.as_ref().is_none_or(|b| n < b.0) {
                best = Some((n, i, what, rects, arcs));
            }
        }
        #[cfg(test)]
        tests::REGION.set(best.as_ref().map(|b| b.2));
        Ok(best.map(|(_, chosen, _, rects, arcs)| Region {
            rects,
            arcs,
            chosen,
            costs,
        }))
    }

    fn query_type<T: QElem>(
        &mut self,
        plan: &Plan,
        (area_ctxs, arounds): SpatialInputs<'_>,
    ) -> Result<Vec<T>> {
        let (mut cands, meta_tested) = self.query_candidates::<T>(plan, area_ctxs, arounds)?;
        self.check()?;
        cands.retain(|e| plan.tags.iter().all(|t| t.matches(e.tags_of())));
        let ifs_early = plan.early_ifs();
        if ifs_early && !cands.is_empty() {
            cands = self.filter_if(cands, &plan.ifs)?;
        }
        if plan.has_spatial() && !cands.is_empty() {
            let spatial = Spatial::new(plan, area_ctxs, arounds);
            self.filter_spatial(&mut cands, &spatial)?;
        }
        cands = self.filter_remaining(cands, plan, meta_tested, ifs_early)?;
        cands.sort_by_key(|e| e.set_key());
        cands.dedup_by_key(|e| e.set_key());
        // filters above may have dropped most candidates; the set is kept
        cands.shrink_to_fit();
        Ok(cands)
    }

    /// The flag says whether the scan already tested the meta clauses.
    fn query_candidates<T: QElem>(
        &mut self,
        plan: &Plan,
        areas: &[std::rc::Rc<super::area::AreaCtx>],
        arounds: &[(AroundSource, f64)],
    ) -> Result<(Vec<T>, bool)> {
        if let Some(cands) = self.collected::<T>(plan)? {
            return Ok((cands, false));
        }
        let kind = T::KIND;
        let ranges = self.query_ranges(kind, plan, areas, arounds)?;
        self.check()?;
        self.read_candidates(plan, ranges.as_deref())
    }

    fn read_candidates<T: QElem>(
        &mut self,
        plan: &Plan,
        ranges: Option<&[CodeRange]>,
    ) -> Result<(Vec<T>, bool)> {
        let pairs = self.query_index(T::KIND, plan, ranges)?;
        if let Some((pairs, read)) = pairs {
            self.check()?;
            return Ok((self.at_tagged(plan, pairs, &read)?, false));
        }
        match ranges {
            Some(r) => self.scan_ranges(plan, r),
            None => Ok((self.scan_all(plan)?, false)),
        }
    }

    fn query_index<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        ranges: Option<&[CodeRange]>,
    ) -> Result<Option<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)>> {
        if let Some(found) = self.indexed_candidates(kind, plan, ranges)? {
            return Ok(Some(found));
        }
        let found = match ranges {
            Some(r) => {
                let pairs = self.regional_index(kind, plan, r)?;
                #[cfg(test)]
                tests::INDEXED.set(pairs.is_some());
                pairs
            }
            None => self.index_candidates(kind, plan, None)?,
        };
        found
            .map(|(pairs, read)| self.intersect_candidates(kind, ranges, pairs, read, plan))
            .transpose()
    }

    fn query_ranges(
        &mut self,
        kind: Kind,
        plan: &Plan,
        areas: &[std::rc::Rc<super::area::AreaCtx>],
        arounds: &[(AroundSource, f64)],
    ) -> Result<Option<Vec<CodeRange>>> {
        if let Some(r) = self.area_ranges(kind, plan, arounds, areas) {
            return Ok(Some(r));
        }
        let region = self.spatial_rects(plan, arounds, areas)?;
        self.check()?;
        Ok(region.map(|g| {
            let r = if g.arcs {
                arc_ranges(kind, &g.rects)
            } else {
                ranges_for(kind, &g.rects)
            };
            narrow_ranges(kind, plan, arounds.len(), areas, &g, r)
        }))
    }

    /// In a large region read the tag index. In a smaller one, give up
    /// after a number of steps based on the chunks a scan would read.
    fn regional_index<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        r: &[CodeRange],
    ) -> Result<Option<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)>> {
        if !plan.tags.iter().any(|t| {
            matches!(
                t,
                TagFilter::HasKey(_) | TagFilter::Regex { neg: false, .. }
            )
        }) {
            return Ok(None);
        }
        let (region, total) = self.f.chunk_share(kind, r)?;
        if total > 0 && region > (total as f64 * 0.1).ceil() as usize {
            self.index_candidates(kind, plan, Some(r))
        } else {
            self.probe_tags(kind, plan, r, region)
        }
    }

    fn probe_tags<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        r: &[CodeRange],
        region: usize,
    ) -> Result<Option<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)>> {
        #[cfg(test)]
        let region = tests::INDEX_STEPS.get().unwrap_or(region);
        // Anchored regexes read only values with their prefixes.
        let probes = plan
            .tags
            .iter()
            .filter(|t| anchored(t))
            .chain(
                plan.tags
                    .iter()
                    .filter(|t| matches!(t, TagFilter::HasKey(_))),
            )
            .chain(plan.tags.iter().filter(|t| unanchored(t)));
        for t in probes {
            self.check()?;
            // An index step of a key cost about half a chunk:
            // `["addr:housenumber"]` over a tenth of a continent gave
            // up after 90 ms on a scan of 180 ms.
            let steps = if anchored(t) {
                region
            } else {
                region / KEY_STEPS_PART
            };
            if let Some(p) = self.f.tag_candidates_bounded(kind, t, Some(r), steps)? {
                return Ok(Some((p, vec![t])));
            }
        }
        Ok(None)
    }

    fn scan_ranges<T: QElem>(&self, plan: &Plan, r: &[CodeRange]) -> Result<(Vec<T>, bool)> {
        if plan.tags.is_empty() && plan.tests_meta() && !self.f.in_attic::<T>()? {
            let inside: Vec<_> = plan.bboxes.iter().map(node_test).collect();
            let cands = self
                .f
                .in_ranges_by_meta::<T>(r, self.meta_test(plan)?, |e| {
                    e.point().is_none_or(|p| inside.iter().all(|t| t(p)))
                })?;
            return Ok((cands, true));
        }
        Ok((self.in_ranges_tagged(plan, r)?, false))
    }

    fn scan_all<T: QElem>(&mut self, plan: &Plan) -> Result<Vec<T>> {
        let by_user = !plan.users.is_empty() || !plan.uids.is_empty() || plan.tests_touched();
        if T::KIND != Kind::Relation && !by_user && !self.negated_tags_exist(T::KIND, plan)? {
            self.report("runtime error: Filters too weak in query statement: specify in addition a bbox, a tag filter, or similar.");
        }
        self.f
            .all::<T>(|e| plan.tags.iter().all(|t| t.matches(e.tags_of())))
    }

    fn filter_remaining<T: QElem>(
        &mut self,
        mut cands: Vec<T>,
        plan: &Plan,
        meta_tested: bool,
        ifs_early: bool,
    ) -> Result<Vec<T>> {
        if plan.tests_meta() && !meta_tested {
            let metas = self.f.metas_of(&cands.iter().collect::<Vec<_>>())?;
            let test = self.meta_test(plan)?;
            cands.retain(|e| metas.get(&e.set_key()).is_some_and(&test));
        }
        if plan.tests_touched() {
            cands = self.filter_touched(cands, plan)?;
        }
        if !ifs_early && !plan.ifs.is_empty() {
            cands = self.filter_if(cands, &plan.ifs)?;
        }
        Ok(cands)
    }

    fn filter_spatial<T: QElem>(&self, cands: &mut Vec<T>, spatial: &Spatial) -> Result<()> {
        // For nodes with only bbox clauses the point test is final.
        let only_bbox = spatial.only_bbox;
        #[cfg(test)]
        let only_bbox = only_bbox && !tests::NODE_BOX_PLAIN.get();
        let node_tests = only_bbox.then(|| {
            spatial
                .plan
                .bboxes
                .iter()
                .map(node_test)
                .collect::<Vec<_>>()
        });
        let mut keep = vec![true; cands.len()];
        let mut undecided = Vec::new();
        let mut boxes_tested = 0;
        for (i, e) in cands.iter().enumerate() {
            if let (Some(tests), Some(p)) = (&node_tests, e.point()) {
                keep[i] = tests.iter().all(|t| t(p));
                continue;
            }
            match self.test_stored_box(spatial, e, &mut boxes_tested)? {
                RectPos::Inside => {}
                RectPos::Apart => keep[i] = false,
                RectPos::Border => undecided.push(i),
            }
        }
        if !undecided.is_empty() {
            self.filter_undecided(spatial, cands, &mut undecided, &mut keep)?;
        }
        let mut flags = keep.into_iter();
        cands.retain(|_| flags.next().unwrap());
        Ok(())
    }

    fn test_stored_box<T: QElem>(
        &self,
        spatial: &Spatial,
        e: &T,
        tested: &mut usize,
    ) -> Result<RectPos> {
        let Some(b) = e.stored_bbox() else {
            return Ok(RectPos::Border);
        };
        if b.is_empty() || (e.spatially_empty() && spatial.areas.is_empty()) {
            return Ok(RectPos::Apart);
        }
        // An edge across the antimeridian leaves the box.
        if b.may_cross() {
            return Ok(RectPos::Border);
        }
        let bbox = spatial.bbox_position(&b);
        let poly = if bbox == RectPos::Apart || spatial.outside_bounds(&b) {
            RectPos::Apart
        } else {
            self.test_polygon_boxes(spatial, &b, tested)?
        };
        Ok(spatial.box_result(bbox, poly))
    }

    fn test_polygon_boxes(
        &self,
        spatial: &Spatial,
        b: &Rect,
        tested: &mut usize,
    ) -> Result<RectPos> {
        if spatial.plan.polys.is_empty() {
            return Ok(RectPos::Inside);
        }
        if !spatial.poly_boxes {
            return Ok(RectPos::Border);
        }
        // A box test can visit every edge of a polygon.
        *tested += 1;
        if *tested % 64 == 0 {
            self.check()?;
        }
        Ok(spatial.polygon_position(b))
    }

    fn filter_undecided<T: QElem>(
        &self,
        spatial: &Spatial,
        cands: &[T],
        indices: &mut [usize],
        keep: &mut [bool],
    ) -> Result<()> {
        // Group neighbours so few node chunks are read for two batches.
        if indices.len() > geom_batch() {
            indices.sort_by_cached_key(|&i| {
                cands[i]
                    .stored_bbox()
                    .map_or(0, |b| crate::geo::morton(b.y0 >> 16, b.x0 >> 16))
            });
        }
        let refs: Vec<&T> = indices.iter().map(|&i| &cands[i]).collect();
        let mut passed = self.test_geometries(spatial, &refs)?;
        if !spatial.areas.is_empty() {
            let live: Vec<usize> = (0..refs.len()).filter(|&j| passed[j]).collect();
            let live_refs: Vec<&T> = live.iter().map(|&j| refs[j]).collect();
            for ctx in spatial.areas {
                let ok = T::area_keep(self, ctx, &live_refs)?;
                for (k, &j) in live.iter().enumerate() {
                    passed[j] &= ok[k];
                }
            }
        }
        for (j, &i) in indices.iter().enumerate() {
            keep[i] = passed[j];
        }
        Ok(())
    }

    fn test_geometries<T: QElem>(&self, spatial: &Spatial, refs: &[&T]) -> Result<Vec<bool>> {
        // Area tests build their own geometries.
        if spatial.plan.bboxes.is_empty()
            && spatial.arounds.is_empty()
            && spatial.plan.polys.is_empty()
        {
            return Ok(vec![true; refs.len()]);
        }
        let polys = spatial.polys();
        let bboxes = &spatial.plan.bboxes;
        let arounds = spatial.arounds;
        let limits = &self.f.limits;
        let mut passed = Vec::with_capacity(refs.len());
        // Drop each batch and its lookups before reading the next one.
        for part in refs.chunks(geom_batch()) {
            self.check()?;
            let _scope = limits.mem_scope();
            let geoms = spatial.geometries(&self.f, part)?;
            let fine = arounds
                .iter()
                .map(|(src, r)| self.around_fine(src, *r, &geoms))
                .collect::<Result<Vec<_>>>()?;
            super::par_run::<_, _, anyhow::Error>(
                &geoms,
                512,
                |g| matches_geometry(g, bboxes, arounds, &fine, polys, limits),
                |k| {
                    passed.push(k);
                    Ok(())
                },
            )?;
        }
        Ok(passed)
    }

    /// `around` and `poly` on relations through their members. C++ matches
    /// a relation iff a member node passes the node test or a member way
    /// the way test (`around.cc:268-311`; for `poly` the member variants
    /// with `add_border = false`, `polygon_query.cc:93-127`), so the
    /// relations having a member among the nodes and ways that pass are the
    /// result, without building relation geometries (long routes cost
    /// seconds). Returns the plan without these clauses, restricted to those
    /// ids, or None when a region is large (its nodes would cost more than
    /// the geometries).
    ///
    /// `found`: the nodes and ways that pass the clause, when the statement
    /// has found them already (its only clause, also asked for nodes and
    /// ways). Else the member path reads them without their tags, which no
    /// test here looks at.
    fn rel_spatial_by_members(
        &mut self,
        filters: &[Filter],
        arounds: &[(AroundSource, f64)],
        found: Option<(&[Node], &[Way])>,
    ) -> Result<Option<Plan>> {
        let Some(member_tests) = spatial_clauses(filters, arounds) else {
            return Ok(None);
        };
        #[cfg(not(test))]
        let try_candidates = true;
        #[cfg(test)]
        let try_candidates = !tests::CANDIDATES_OFF.get();
        if try_candidates {
            if let Some(plan) = self.rel_spatial_by_candidates(filters, &member_tests)? {
                #[cfg(test)]
                tests::CANDIDATES.set(Some("answered"));
                return Ok(Some(plan));
            }
        }
        let ids = self.matching_relations(&member_tests, found)?;
        let rest: Vec<Filter> = filters
            .iter()
            .filter(|f| !matches!(f, Filter::Around { .. } | Filter::Poly(_)))
            .cloned()
            .collect();
        let mut plan = Plan::new(&rest)?;
        plan.ids = Some(intersect_ids(plan.ids.take(), ids));
        Ok(Some(plan))
    }

    fn matching_relations(
        &mut self,
        member_tests: &[SpatialClause],
        found: Option<(&[Node], &[Way])>,
    ) -> Result<Vec<Id>> {
        let mut ids = None;
        for (test, rects) in member_tests {
            let (nodes, ways) = match test {
                MemberTest::Around(src, r) => match found {
                    Some((nodes, ways)) => {
                        #[cfg(test)]
                        tests::AROUND_MEMBERS.set(Some("found"));
                        (
                            nodes.iter().map(|n| n.id).collect(),
                            ways.iter().map(|w| w.id).collect(),
                        )
                    }
                    None => {
                        #[cfg(test)]
                        tests::AROUND_MEMBERS.set(Some("read"));
                        self.around_members(src, *r)?
                    }
                },
                MemberTest::Poly(poly) => self.polygon_members(poly, rects)?,
            };
            let matches = self.relations_for_members(&nodes, &ways)?;
            ids = Some(intersect_ids(ids, matches));
        }
        Ok(ids.unwrap_or_default())
    }

    fn polygon_members(&self, test: &PolyTest, rects: &[Rect]) -> Result<(Vec<Id>, Vec<Id>)> {
        // ids and positions only: the tags are not tested
        let nodes = self.f.in_ranges_by::<Node>(
            &ranges_for(Kind::Node, rects),
            |v, p| codec::decode_nodes(v, p, false),
            |n| test.contains_member(n.pos),
        )?;
        // ways apart from the polygon fail without their vertices
        let boxes = way_boxes_on();
        let ways = self.f.in_ranges_by::<Way>(
            &ranges_for(Kind::Way, rects),
            |v, p| codec::decode_ways(v, p, false),
            |w| {
                meets_region(&w.bbox, rects) && !(boxes && test.rect_pos(&w.bbox) == RectPos::Apart)
            },
        )?;
        self.check()?;
        let pass = poly_member_ways(&self.f, test, &ways.iter().collect::<Vec<_>>())?;

        Ok((
            nodes.into_iter().map(|n| n.id).collect(),
            ways.into_iter()
                .zip(pass)
                .filter_map(|(w, keep)| keep.then_some(w.id))
                .collect(),
        ))
    }

    fn relations_for_members(&self, nodes: &[Id], ways: &[Id]) -> Result<Vec<Id>> {
        let mut ids = Vec::new();
        let current = self.f.time() == NOW;
        for (ty, members) in [(ElemType::Node, nodes), (ElemType::Way, ways)] {
            if current {
                // The plan decodes current relations once, after intersection.
                ids.extend(self.f.snap.relations_with_members(
                    crate::store::Index::Current,
                    ty,
                    members,
                )?);
            } else {
                ids.extend(
                    self.f
                        .rels_with_members(ty, members)?
                        .into_iter()
                        .map(|r| r.id),
                );
            }
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    /// The ids of the nodes and ways an `around` clause passes, as
    /// `query_type` finds them for the clause alone (the nodes in the tiles
    /// of its rectangles, the ways stored where an edge may meet them, then
    /// the stored box and the test on the vertices), decoded without their
    /// tags: for the member path of relations, which needs the ids only.
    fn around_members(&mut self, src: &AroundSource, r: f64) -> Result<(Vec<Id>, Vec<Id>)> {
        let rects = src.bbox_rects(r);
        // with lazy ways, the nodes in their boxes first
        let lazy = src.has_lazy();
        let nodes = self.f.in_ranges_by::<Node>(
            &ranges_for(Kind::Node, &rects),
            |v, p| codec::decode_nodes(v, p, false),
            |n| {
                if lazy {
                    src.near_box(&rects, &Rect::point(n.pos))
                } else {
                    around_match(src, &EGeom::Point(n.pos), r)
                }
            },
        )?;
        let mut node_ids: Vec<Id> = nodes.iter().map(|n| n.id).collect();
        if lazy {
            node_ids.clear();
            for part in nodes.chunks(geom_batch()) {
                self.check()?;
                let geoms: Vec<EGeom> = part.iter().map(|n| EGeom::Point(n.pos)).collect();
                let pass = self.around_pass(src, r, &geoms)?;
                node_ids.extend(part.iter().zip(pass).filter(|(_, p)| *p).map(|(n, _)| n.id));
            }
        }
        drop(nodes);
        self.check()?;
        // an edge across the antimeridian leaves the box
        let mut close = self.f.in_ranges_by::<Way>(
            &arc_ranges(Kind::Way, &rects),
            |v, p| codec::decode_ways(v, p, false),
            |w| around_way(w, src, &rects),
        )?;
        if close.len() > geom_batch() {
            close.sort_by_cached_key(|w| crate::geo::morton(w.bbox.y0 >> 16, w.bbox.x0 >> 16));
        }
        let mut way_ids = Vec::new();
        for part in close.chunks(geom_batch()) {
            self.check()?;
            let scope = self.f.limits.mem_scope();
            let geoms = way_geoms(&self.f, part)?;
            let pass = self.around_pass(src, r, &geoms)?;
            way_ids.extend(part.iter().zip(pass).filter(|(_, p)| *p).map(|(w, _)| w.id));
            drop(geoms);
            drop(scope);
        }
        Ok((node_ids, way_ids))
    }

    /// `around` and `poly` on relations starting from the relations a tag
    /// filter selects near the region of the first clause (tag index,
    /// restricted to the cells of the region): only their member nodes and
    /// ways get the node and way tests of `rel_spatial_by_members`, so the
    /// result is the same. A city centre holds 10^5 to 10^6 nodes and 10^5
    /// ways within a few km, while a route filter there selects a few
    /// hundred relations. A bbox clause cheaper to read than the region
    /// (`region_cost`; a few km of a long river) takes the place of the
    /// region. The index is read for a `key=value` filter or an anchored
    /// regex; without such a filter, or when that scan takes too many
    /// steps, the relations stored in the cells of the region are the
    /// candidates.
    ///
    /// A polygon decides a relation by its box where it can: the box holds
    /// every member node and the box of every member way, so with the box
    /// strictly inside a member node or a complete member way
    /// (`Relation::spatial`) passes, and with the box apart from it none
    /// does. Only the relations across a border need their members, which
    /// are looked up by id when they cost less than the nodes of the
    /// region, else picked out of the nodes and ways of the region (polygons
    /// only). Of the 2 x 10^4 relations of a polygon over a city centre, 10^3
    /// cross its border, with 4 x 10^5 members. The plan with matching
    /// relations (sorted by id), or None when the candidates or their
    /// members would cost more than the member path.
    fn rel_spatial_by_candidates(
        &self,
        filters: &[Filter],
        tests: &[SpatialClause],
    ) -> Result<Option<Plan>> {
        let Some((first, rects)) = tests.first() else {
            return Ok(None);
        };
        let rest: Vec<Filter> = filters
            .iter()
            .filter(|f| !matches!(f, Filter::Around { .. } | Filter::Poly(_)))
            .cloned()
            .collect();
        let mut plan = Plan::new(&rest)?;
        let (ranges, bbox) = first.candidate_ranges(rects, &plan);
        let budget = self.candidate_budget(rects, tests)?;
        let Some(mut rels) =
            self.relation_candidates(&plan, tests, &ranges, bbox.as_deref(), &budget)?
        else {
            #[cfg(test)]
            tests::CANDIDATES.set(Some("too_many_candidates"));
            return Ok(None);
        };
        let Some(members) = self.candidate_members(&rels, tests, &budget)? else {
            #[cfg(test)]
            tests::CANDIDATES.set(Some("too_many_members"));
            return Ok(None);
        };
        self.filter_candidates(&mut rels, tests, &members)?;
        plan.given = std::sync::Mutex::new(Some(Set {
            rels,
            ..Default::default()
        }));
        Ok(Some(plan))
    }

    fn filter_candidates(
        &self,
        rels: &mut Vec<Relation>,
        tests: &[SpatialClause],
        members: &CandidateMembers,
    ) -> Result<()> {
        self.check()?;
        let mut pass = vec![true; rels.len()];
        for (test, rs) in tests {
            let decided: Vec<_> = rels.iter().map(|r| test.by_box(&r.bbox)).collect();
            // The candidate filter already dropped boxes that fail.
            if decided.iter().all(Option::is_some) {
                continue;
            }
            let matches = self.match_members(members, test, rs)?;
            self.check()?;
            for ((p, rel), d) in pass.iter_mut().zip(rels.iter()).zip(decided) {
                *p &= d.unwrap_or_else(|| matches.any_in(rel));
            }
        }
        let mut pass = pass.into_iter();
        rels.retain(|_| pass.next().unwrap());
        Ok(())
    }

    fn candidate_budget(&self, rects: &[Rect], tests: &[SpatialClause]) -> Result<CandidateBudget> {
        const NODES_PER_CHUNK: usize = 500;
        const MEMBERS_PER_RELATION: usize = 50;
        // Cost: a member is a lookup by id, a node of the region a part of
        // a chunk read in order (about 500 per chunk), and the region path
        // also reads its ways. Long routes near a small region (100 m) have
        // more members than the region has nodes: keep the region path.
        let region_nodes = self
            .f
            .snap
            .chunks_in_ranges(Kind::Node, &ranges_for(Kind::Node, rects))?
            .len()
            * NODES_PER_CHUNK;
        // Candidates as many as their members (about 50 each) would cost.
        // The index scan may take as many steps (values, cell groups);
        // past that, as without a probe.
        let cap = (region_nodes / (MEMBER_COST * MEMBERS_PER_RELATION)).min(MAX_CANDIDATES);
        let scan_ok = tests
            .iter()
            .all(|(test, _)| matches!(test, MemberTest::Poly(_)));
        Ok(CandidateBudget {
            region_nodes,
            cap,
            scan_ok,
        })
    }

    fn relation_candidates(
        &self,
        plan: &Plan,
        tests: &[SpatialClause],
        ranges: &[CodeRange],
        bbox: Option<&[Rect]>,
        budget: &CandidateBudget,
    ) -> Result<Option<Vec<Relation>>> {
        let keep = |r: &Relation| keep_relation(r, &plan.tags, tests, bbox);
        // A statement on sets (`nwr.a(around:…)`) takes the relations of
        // its input sets as the candidates: the region may hold many more
        // (600 relations within 2.5 km of a town centre, 70 hiking routes
        // in the set).
        if !plan.inputs.is_empty() {
            #[cfg(test)]
            tests::CANDIDATES_FROM.set(Some("sets"));
            self.check()?;
            return Ok(Some(self.input_rels(&plan.inputs, keep)));
        }
        let pairs = self.relation_probe(plan, ranges, budget.cap)?;
        #[cfg(test)]
        tests::note_candidate_source(pairs.is_some(), bbox.is_some());
        let source = match pairs {
            Some(pairs) if pairs.len() > MAX_CANDIDATES => return Ok(None),
            Some(pairs) => Source::At(pairs),
            None => Source::Ranges(ranges),
        };
        self.check()?;
        let weight = |r: &Relation| {
            if needs_members(r, tests) {
                r.members.len()
            } else {
                0
            }
        };
        self.f
            .bounded::<Relation>(source, keep, weight, |n, members| budget.over(n, members))
    }

    /// An unanchored regex or a key filter would walk every value of its
    /// key (every name on the planet): those are tested on the relations
    /// stored in the cells of the region instead.
    fn relation_probe(
        &self,
        plan: &Plan,
        ranges: &[CodeRange],
        cap: usize,
    ) -> Result<Option<Vec<(Cell, Id)>>> {
        let probe = self
            .most_selective(Kind::Relation, plan, Some(ranges))?
            .or_else(|| plan.tags.iter().find(|t| anchored(t)));
        match probe {
            Some(t) if cap > 0 => {
                self.f
                    .tag_candidates_bounded(Kind::Relation, t, Some(ranges), cap)
            }
            _ => Ok(None),
        }
    }

    fn candidate_members(
        &self,
        rels: &[Relation],
        tests: &[SpatialClause],
        budget: &CandidateBudget,
    ) -> Result<Option<CandidateMembers>> {
        let (nids, wids) = member_ids(rels.iter().filter(|r| needs_members(r, tests)));
        let count = nids.len() + wids.len();
        let lookups = count * MEMBER_COST <= budget.region_nodes;
        #[cfg(test)]
        let lookups = lookups && !tests::MEMBER_SCAN.get();
        if !lookups && !budget.scan_ok {
            return Ok(None);
        }
        #[cfg(test)]
        tests::MEMBERS_FROM.set(if count == 0 {
            None
        } else if lookups {
            Some("ids")
        } else {
            Some("region")
        });
        Ok(Some(if !lookups {
            CandidateMembers::Region(MemberIds {
                nodes: nids.into_iter().collect(),
                ways: wids.into_iter().collect(),
            })
        } else if count == 0 {
            CandidateMembers::ById(Default::default(), Vec::new())
        } else {
            CandidateMembers::ById(self.f.node_positions(&nids)?, self.f.ways_untagged(&wids)?)
        }))
    }

    fn match_members(
        &self,
        members: &CandidateMembers,
        test: &MemberTest,
        rs: &[Rect],
    ) -> Result<MemberIds> {
        match (test, members) {
            (MemberTest::Around(src, r), CandidateMembers::ById(positions, ways)) => {
                let nodes = self.around_nodes(src, *r, positions)?;
                let close: Vec<_> = ways.iter().filter(|w| around_way(w, src, rs)).collect();
                let pass = self.around_pass(src, *r, &way_geoms(&self.f, &close)?)?;
                Ok(MemberIds::matching(nodes, &close, pass))
            }
            (MemberTest::Poly(poly), CandidateMembers::ById(positions, ways)) => {
                // Match the member path: nodes in the tiles, ways whose box meets the rectangles.
                let tiles = ranges_for(Kind::Node, rs);
                let nodes = positions
                    .iter()
                    .filter(|(_, p)| {
                        cell_in_ranges(Cell::tile(tile_of(**p)), &tiles)
                            && poly.contains_member(**p)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                let close: Vec<_> = ways.iter().filter(|w| meets_region(&w.bbox, rs)).collect();
                Ok(MemberIds::matching(
                    nodes,
                    &close,
                    poly_member_ways(&self.f, poly, &close)?,
                ))
            }
            (MemberTest::Poly(poly), CandidateMembers::Region(want)) => {
                self.poly_members_in_region(poly, rs, want)
            }
            (MemberTest::Around(..), CandidateMembers::Region(_)) => {
                unreachable!("only polygons can scan the region")
            }
        }
    }

    fn around_nodes(
        &self,
        src: &AroundSource,
        r: f64,
        positions: &Positions,
    ) -> Result<HashSet<Id>> {
        if !src.has_lazy() {
            return Ok(positions
                .iter()
                .filter(|(_, p)| around_match(src, &EGeom::Point(**p), r))
                .map(|(id, _)| *id)
                .collect());
        }
        let (ids, geoms): (Vec<Id>, Vec<EGeom>) = positions
            .iter()
            .map(|(id, p)| (*id, EGeom::Point(*p)))
            .unzip();
        let pass = self.around_pass(src, r, &geoms)?;
        Ok(ids
            .into_iter()
            .zip(pass)
            .filter(|(_, p)| *p)
            .map(|(id, _)| id)
            .collect())
    }

    fn poly_members_in_region(
        &self,
        poly: &PolyTest,
        rs: &[Rect],
        want: &MemberIds,
    ) -> Result<MemberIds> {
        let nodes = self.f.in_ranges_by::<Node>(
            &ranges_for(Kind::Node, rs),
            |v, p| codec::decode_nodes(v, p, false),
            |n| want.nodes.contains(&n.id) && poly.contains_member(n.pos),
        )?;
        let close = self.f.in_ranges_by::<Way>(
            &ranges_for(Kind::Way, rs),
            |v, p| codec::decode_ways(v, p, false),
            |w| want.ways.contains(&w.id) && meets_region(&w.bbox, rs),
        )?;
        self.check()?;
        let refs: Vec<_> = close.iter().collect();
        let pass = poly_member_ways(&self.f, poly, &refs)?;
        Ok(MemberIds::matching(
            nodes.iter().map(|n| n.id).collect(),
            &refs,
            pass,
        ))
    }

    /// Candidates from the tag index for a query without `key=value`
    /// filters on the planet, or in a large region (`within`), and the
    /// filters they come from; on the planet also for a long `key=value`
    /// list beside an unanchored regex. The first list with at most `MANY` elements
    /// is used alone, then the first with at most eight times as many:
    /// `way["name"~"^Rue de"]["highway"]` takes 1.4 s, and 2.7 s when it
    /// reads every road from the index. When all lists are longer, the
    /// elements in each of them.
    /// `node["place"]["name"~"Springfield"]`: 7.7 x 10^6 place
    /// nodes in 1.8 x 10^6 chunks (26 GB, 9 to 33 s), the node names 1.5 s;
    /// in the box of the US: 2.7 x 10^5 place nodes 0.6 s, the names 1.7 s.
    fn index_candidates<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        within: Option<&[CodeRange]>,
    ) -> Result<Option<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)>> {
        const MANY: usize = 500_000;
        #[cfg(test)]
        let many = tests::MANY.get().unwrap_or(MANY);
        #[cfg(not(test))]
        let many = MANY;
        let planet = within.is_none();
        let keyed = plan.tags.iter().any(|t| matches!(t, TagFilter::Eq(..)));
        let mut lists: Vec<&TagFilter> = plan
            .tags
            .iter()
            .filter(|t| match t {
                // it can walk the whole index
                TagFilter::KeyRegex { .. } => planet && !keyed,
                _ => t.is_positive(),
            })
            .collect();
        if lists.is_empty() {
            return Ok(None);
        }
        if planet {
            lists.sort_by_key(|t| !indexed_tag(t));
        }
        let mut one = None;
        if lists.len() > 1 {
            // A list that does not fit into the memory left is given up too:
            // the comparison of all lists needs less.
            let room = self.f.limits.pairs_room() / 2;
            'lists: for max in [many, 8 * many].map(|m| m.min(room)) {
                for t in &lists {
                    if let Some(pairs) = self.f.tag_candidates_in(kind, t, within, max)? {
                        one = Some((pairs, vec![*t]));
                        break 'lists;
                    }
                }
            }
        }
        let (pairs, read) = match one {
            Some(one) => one,
            None => {
                // The lists of a past date are read on one thread: reading
                // all took longer than decoding the elements of the first.
                if self.f.time() != NOW {
                    lists.truncate(1);
                }
                drop_implied_keys(&mut lists);
                (self.f.tag_candidates_all(kind, &lists, within)?, lists)
            }
        };
        #[cfg(test)]
        tests::INDEX_FILTER.set(Some(format!("{read:?}")));
        Ok(Some((pairs, read)))
    }

    /// The filter to read the tag index for, when there is a `key=value`
    /// filter: the `key=value` filter or anchored regex (`anchored`) with
    /// the fewest index entries. All tag filters are checked on the
    /// candidates afterwards, so the choice only changes the cost:
    /// `["leisure"="park"]["name"="X"]` reads one entry instead of every
    /// park, `["boundary"="administrative"]["name"~"^X$"]` the names
    /// starting with X instead of every boundary. Counting stops past
    /// 20,000 entries or steps (`tag_count_capped`); on equal counts the
    /// earlier filter wins, a `key=value` filter before a regex.
    pub(super) fn most_selective<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        ranges: Option<&[CodeRange]>,
    ) -> Result<Option<&'p TagFilter>> {
        Ok(self
            .most_selective_counted(kind, plan, ranges, false)?
            .map(|(t, _)| t))
    }

    /// `most_selective` with the count of its filter (`count_cap()` + 1:
    /// more; 0 when there was nothing to compare).
    fn most_selective_counted<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        ranges: Option<&[CodeRange]>,
        consider_keys: bool,
    ) -> Result<Option<(&'p TagFilter, usize)>> {
        let cap = count_cap();
        let mut eqs = plan.tags.iter().filter(|t| matches!(t, TagFilter::Eq(..)));
        let Some(first) = eqs.next() else {
            return Ok(None);
        };
        let rest: Vec<&TagFilter> = eqs
            .chain(plan.tags.iter().filter(|t| anchored(t)))
            .chain(
                plan.tags
                    .iter()
                    .filter(|t| consider_keys && matches!(t, TagFilter::HasKey(_))),
            )
            .collect();
        if rest.is_empty() {
            return Ok(Some((first, 0)));
        }
        let mut best = (self.f.tag_count_capped(kind, first, ranges, cap)?, first);
        for t in rest {
            if best.0 == 0 {
                break;
            }
            let n = self.f.tag_count_capped(kind, t, ranges, best.0.min(cap))?;
            if n < best.0 {
                best = (n, t);
            }
        }
        #[cfg(test)]
        tests::PROBE.set(Some(format!("{:?}", best.1)));
        Ok(Some((best.1, best.0)))
    }

    /// Candidates from the tag index when there is a `key=value` filter:
    /// the entries of the most selective equality, anchored regex or key
    /// presence filter, and the filters it read for them. Its counts stop
    /// at 20,000: when every filter has more, they are read in turn with a budget of index steps that grows
    /// eightfold from 160,000 to 1.3 x 10^6, and the first read to end
    /// gives the candidates (`way["highway"="residential"]["name"~
    /// "^Bahnhof"]`: the 4.6 x 10^4 names, not the 7 x 10^7 roads), else on
    /// the planet the elements in the lists of all of them, and in a region
    /// the filter `most_selective` chose. When those are many (over `NARROW`),
    /// each other filter keeps only the candidates it lists too
    /// (`intersect_candidates`): `way["boundary"="administrative"]
    /// ["name"~"^Z"]` reads 1.4 x 10^6 boundary ways and 3.6 x 10^5 names
    /// from the index and decodes the 700 in both.
    pub(super) fn indexed_candidates<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        ranges: Option<&[CodeRange]>,
    ) -> Result<Option<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)>> {
        let Some((probe, count)) = self.most_selective_counted(kind, plan, ranges, true)? else {
            return Ok(None);
        };
        let intersect = |pairs, first| {
            self.intersect_candidates(kind, ranges, pairs, vec![first], plan)
                .map(Some)
        };
        if ranges.is_none() && self.compares_regex(kind, plan, probe, count)? {
            return match self.index_candidates(kind, plan, None)? {
                Some((pairs, read)) if read.len() == 1 => intersect(pairs, read[0]),
                found => Ok(found),
            };
        }
        if count > count_cap() {
            if let Some((pairs, first)) = self.bounded_candidates(kind, plan, ranges, probe)? {
                return intersect(pairs, first);
            }
            if ranges.is_none() && self.f.time() == NOW {
                return self.all_tag_lists(kind, plan).map(Some);
            }
        }
        intersect(self.f.tag_candidates(kind, probe, ranges)?, probe)
    }

    /// Whether `index_candidates` chooses between a `key=value` list and an
    /// unanchored regex. Not in a region: its elements lie in few chunks,
    /// and the regex walks the values of the whole planet.
    fn compares_regex(
        &self,
        kind: Kind,
        plan: &Plan,
        probe: &TagFilter,
        count: usize,
    ) -> Result<bool> {
        if self.f.time() != NOW || !plan.tags.iter().any(unanchored) {
            return Ok(false);
        }
        let cap = count_cap();
        // `most_selective_counted` does not count a filter without others.
        Ok(count > cap || count == 0 && self.f.tag_count_capped(kind, probe, None, cap)? > cap)
    }

    fn bounded_candidates<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
        ranges: Option<&[CodeRange]>,
        probe: &'p TagFilter,
    ) -> Result<Option<(Vec<(Cell, Id)>, &'p TagFilter)>> {
        for budget in [8 * count_cap(), 64 * count_cap()] {
            let indexed = plan.tags.iter().filter(|t| indexed_tag(t));
            let keys = plan
                .tags
                .iter()
                .filter(|t| matches!(t, TagFilter::HasKey(_)));
            let others = indexed.chain(keys).filter(|t| !std::ptr::eq(*t, probe));
            for t in std::iter::once(probe).chain(others) {
                self.check()?;
                if let Some(pairs) = self.f.tag_candidates_bounded(kind, t, ranges, budget)? {
                    return Ok(Some((pairs, t)));
                }
            }
        }
        Ok(None)
    }

    fn all_tag_lists<'p>(
        &self,
        kind: Kind,
        plan: &'p Plan,
    ) -> Result<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)> {
        let mut lists: Vec<&TagFilter> = plan
            .tags
            .iter()
            .filter(|t| matches!(t, TagFilter::HasKey(_)) || indexed_tag(t))
            .collect();
        drop_implied_keys(&mut lists);
        #[cfg(test)]
        tests::INDEX_FILTER.set(Some(format!("{lists:?}")));
        Ok((self.f.tag_candidates_all(kind, &lists, None)?, lists))
    }

    /// Keeps the candidates that the other tag filters list too, while there
    /// are many. A filter is read for at most `STEPS` index steps per cell
    /// with candidates: decoding the elements of a cell costs more than that.
    fn intersect_candidates<'p>(
        &self,
        kind: Kind,
        ranges: Option<&[CodeRange]>,
        mut pairs: Vec<(Cell, Id)>,
        mut read: Vec<&'p TagFilter>,
        plan: &'p Plan,
    ) -> Result<(Vec<(Cell, Id)>, Vec<&'p TagFilter>)> {
        const NARROW: usize = 1_000;
        const STEPS: usize = 64;

        #[cfg(not(test))]
        let narrow = NARROW;
        #[cfg(test)]
        let narrow = tests::NARROW.get().unwrap_or(NARROW);
        let mut lists: Vec<&TagFilter> = plan
            .tags
            .iter()
            .filter(|t| t.is_positive() && !matches!(t, TagFilter::KeyRegex { .. }))
            .collect();
        drop_implied_keys(&mut lists);
        lists.retain(|t| !read.iter().any(|r| std::ptr::eq(*r, *t)));
        lists.sort_by_key(|t| !indexed_tag(t));
        for t in lists {
            if pairs.len() <= narrow {
                break;
            }
            self.check()?;
            // A key has many values: a seek for every range and value costs
            // more than passing over the other cells.
            let within = ranges.filter(|_| indexed_tag(t));
            let cells = pairs.chunk_by(|a, b| a.0 == b.0).count();
            if let Some(both) = self
                .f
                .tag_intersect(kind, t, within, &pairs, cells * STEPS)?
            {
                pairs = both;
                read.push(t);
            }
        }
        #[cfg(test)]
        tests::READ.set(tests::READ.get().max(read.len()));
        #[cfg(test)]
        tests::FIRST.set(Some(format!("{:?}", read[0])));
        Ok((pairs, read))
    }

    /// The elements at candidate pairs from the tag index, which `read`
    /// selected. The other tag filters of the plan are tested on the tags
    /// before an element is decoded whole, and a chunk where a value they
    /// need does not occur is not read further (`value_literals`):
    /// `area["name"~"x"]["boundary"="administrative"]` decodes the closed
    /// ways among 1.4 x 10^6 boundary ways only for the few with such a
    /// name, and reads the tags only in the chunks with the name in them.
    pub(super) fn at_tagged<T: Stored>(
        &self,
        plan: &Plan,
        pairs: Vec<(Cell, Id)>,
        read: &[&TagFilter],
    ) -> Result<Vec<T>> {
        let rest: Vec<&TagFilter> = plan
            .tags
            .iter()
            .filter(|t| !read.iter().any(|r| std::ptr::eq(*r, *t)))
            .collect();
        #[cfg(test)]
        tests::TESTED_FIRST.set(rest.len());
        if rest.is_empty() {
            return self.f.at::<T>(pairs);
        }
        let needs = rest
            .iter()
            .filter_map(|t| t.value_literals())
            .map(|lits| literal_search(&lits))
            .collect::<Result<Vec<_>>>()?;
        let chunk = |data: &[u8]| needs.iter().all(|re| re.is_match(data));
        let keep = |tags: &Tags| rest.iter().all(|t| t.matches(tags));
        let tags: Vec<codec::Need> = rest.iter().filter_map(|t| t.need()).collect();
        self.f.at_where::<T>(
            pairs,
            Some(TagTest {
                chunk: &chunk,
                keep: &keep,
                needs: &tags,
            }),
        )
    }

    /// The elements stored in the ranges that pass the tag filters of the
    /// plan. The tags are tested before an element is decoded whole
    /// (`Fetch::in_ranges_tagged`): a chunk without a key the filters need
    /// in its key table (`TagTest::needs`), or where a value they need does
    /// not occur (`TagFilter::value_literals`, as for index candidates in
    /// `at_tagged`), is not read further. `nwr(area.a)[name][name~"x"]`
    /// builds the few elements with such a name, not every element of the
    /// region.
    fn in_ranges_tagged<T: QElem>(&self, plan: &Plan, ranges: &[CodeRange]) -> Result<Vec<T>> {
        #[cfg(test)]
        let plain = tests::RANGES_PLAIN.get();
        #[cfg(not(test))]
        let plain = false;
        if plan.tags.is_empty() || plain {
            // The cells of the ranges reach beyond the boxes of the
            // statement: the nodes outside a box are dropped chunk by
            // chunk, before they are collected and sorted (`node(bbox)`
            // reads up to several times the nodes it returns).
            #[cfg(test)]
            if tests::NODE_BOX_PLAIN.get() {
                return self
                    .f
                    .in_ranges::<T>(ranges, |e| plan.tags.iter().all(|t| t.matches(e.tags_of())));
            }
            let inside: Vec<_> = plan.bboxes.iter().map(node_test).collect();
            return self.f.in_ranges::<T>(ranges, |e| {
                plan.tags.iter().all(|t| t.matches(e.tags_of()))
                    && e.point().is_none_or(|p| inside.iter().all(|t| t(p)))
            });
        }
        let needs = plan
            .tags
            .iter()
            .filter_map(|t| t.value_literals())
            .map(|lits| literal_search(&lits))
            .collect::<Result<Vec<_>>>()?;
        let chunk = |data: &[u8]| needs.iter().all(|re| re.is_match(data));
        let keep = |t: &Tags| plan.tags.iter().all(|f| f.matches(t));
        self.f
            .in_ranges_tagged::<T>(ranges, &plan.tags, &chunk, &keep)
    }

    /// The test of `newer`, `user` and `uid`.
    fn meta_test<'p>(
        &self,
        plan: &'p Plan,
    ) -> Result<impl Fn(&Meta) -> bool + Sync + Send + use<'p, 's, W>> {
        let mut uid_sets: Vec<HashSet<u32>> = plan
            .uids
            .iter()
            .map(|u| u.iter().copied().filter(|x| *x != 0).collect())
            .collect();
        for names in &plan.users {
            uid_sets.push(self.f.snap.uids_for_names(names)?.into_iter().collect());
        }
        Ok(move |m: &Meta| {
            plan.newer.iter().all(|t| m.timestamp >= *t)
                && uid_sets.iter().all(|s| s.contains(&m.uid))
        })
    }

    fn negated_tags_exist(&self, kind: Kind, plan: &Plan) -> Result<bool> {
        for t in &plan.tags {
            let probe = match t {
                TagFilter::Ne(k, vs) => TagFilter::Eq(k.clone(), vs.clone()),
                TagFilter::NotKey(k) => TagFilter::HasKey(k.clone()),
                TagFilter::Regex {
                    key,
                    re,
                    neg: true,
                    prefixes,
                    literals,
                } => TagFilter::Regex {
                    key: key.clone(),
                    re: re.clone(),
                    neg: false,
                    prefixes: prefixes.clone(),
                    literals: literals.clone(),
                },
                TagFilter::NotKeyRegex(key) => TagFilter::KeyRegex {
                    key: key.clone(),
                    value: super::filter::compile_regex(".*", Flags::default())?,
                    value_prefixes: None,
                },
                _ => continue,
            };
            if self.f.tag_exists(kind, &probe)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn abort(&self, msg: impl Into<String>) -> anyhow::Error {
        Abort(msg.into()).into()
    }
}

/// Takes out the `[key]` filters whose list holds every element of another
/// one: `way["highway"]["highway"~"^(primary|secondary)$"]` does not need
/// the list of all roads.
fn drop_implied_keys(lists: &mut Vec<&TagFilter>) {
    let valued: Vec<&str> = lists
        .iter()
        .filter_map(|t| match t {
            TagFilter::Eq(key, _)
            | TagFilter::Regex {
                key, neg: false, ..
            } => Some(&key[..]),
            _ => None,
        })
        .collect();
    lists.retain(|t| !matches!(t, TagFilter::HasKey(key) if valued.contains(&&key[..])));
}

/// Where `most_selective` stops counting the entries of a filter: 20,000.
fn count_cap() -> usize {
    #[cfg(test)]
    if let Some(c) = tests::COUNT_CAP.get() {
        return c;
    }
    20_000
}

/// Most bytes the polygons of an `(area)` clause (beyond its database
/// areas) and their cell ranges hold while they are kept for the
/// statements after it (`shared_area_ctx`): 64 MiB.
const AREA_KEEP_MAX: u64 = 64 << 20;

fn area_keep_max() -> u64 {
    #[cfg(test)]
    if let Some(c) = tests::AREA_KEEP_MAX.get() {
        return c;
    }
    AREA_KEEP_MAX
}

/// A search for any of the byte strings.
fn literal_search(lits: &[&[u8]]) -> Result<regex::bytes::Regex> {
    let alts: Vec<String> = lits
        .iter()
        .map(|l| l.iter().map(|b| format!("\\x{b:02x}")).collect())
        .collect();
    Ok(regex::bytes::RegexBuilder::new(&alts.join("|"))
        .unicode(false)
        .build()?)
}

/// Count reads of each set, including the inputs of
/// statements and filters, loop variables, and the sets of evaluators.
fn count_reads(stmts: &[Stmt], reads: &mut std::collections::HashMap<String, usize>) {
    for s in stmts {
        let mut read = |name: &str| *reads.entry(name.to_owned()).or_default() += 1;
        match &s.kind {
            StmtKind::Query { filters, .. } => {
                for f in filters {
                    filter_reads(f, &mut read);
                }
            }
            StmtKind::Union(v) => {
                // a union reads the result of each member
                for m in v {
                    read(&m.into);
                }
                count_reads(v, reads);
            }
            StmtKind::Difference(a, b) => {
                read(&a.into);
                read(&b.into);
                count_reads(std::slice::from_ref(a), reads);
                count_reads(std::slice::from_ref(b), reads);
            }
            StmtKind::Recurse { input, .. }
            | StmtKind::Out { input, .. }
            | StmtKind::IsIn { input, .. }
            | StmtKind::MapToArea { input } => read(input),
            StmtKind::Item { set } => read(set),
            StmtKind::Foreach { input, var, body }
            | StmtKind::Complete {
                input, var, body, ..
            } => {
                read(input);
                read(var.as_deref().unwrap_or("_"));
                count_reads(body, reads);
            }
            StmtKind::For {
                input,
                var,
                key,
                body,
            } => {
                read(input);
                read(var.as_deref().unwrap_or("_"));
                expr_reads(key, &mut read);
                count_reads(body, reads);
            }
            StmtKind::If { cond, then, els } => {
                expr_reads(cond, &mut read);
                count_reads(then, reads);
                count_reads(els, reads);
            }
            StmtKind::Make { entries: es, .. } => entry_reads(es, &mut read),
            StmtKind::Convert {
                input, entries: es, ..
            } => {
                read(input);
                entry_reads(es, &mut read);
            }
            StmtKind::Retro { date, body } => {
                expr_reads(date, &mut read);
                count_reads(body, reads);
            }
            StmtKind::Compare { input, delta, body } => {
                read(input);
                if let Some(delta) = delta {
                    expr_reads(delta, &mut read);
                }
                count_reads(body, reads);
            }
            StmtKind::Timeline { .. } | StmtKind::Unsupported(_) => {}
        }
    }
}

fn filter_reads(f: &Filter, read: &mut impl FnMut(&str)) {
    match f {
        Filter::Around { input, .. } => read(input.as_deref().unwrap_or("_")),
        Filter::Area { set, .. } | Filter::Pivot(set) | Filter::Input(set) => read(set),
        Filter::Recurse { input, .. } => read(input),
        Filter::RecurseOp(_) => read("_"),
        Filter::If(e) => expr_reads(e, read),
        Filter::HasKey(_)
        | Filter::NotKey(_)
        | Filter::Eq(..)
        | Filter::Ne(..)
        | Filter::Regex { .. }
        | Filter::KeyRegex { .. }
        | Filter::NotKeyRegex(_)
        | Filter::BBox(_)
        | Filter::Ids(_)
        | Filter::Poly(_)
        | Filter::Newer(_)
        | Filter::User(_)
        | Filter::Uid(_)
        | Filter::UidTouched(_)
        | Filter::UserTouched(_)
        | Filter::Changed { .. } => {}
    }
}

fn expr_reads(e: &Expr, read: &mut impl FnMut(&str)) {
    match e {
        Expr::Lit(_) | Expr::Tag(_) | Expr::Generic => {}
        Expr::Call(_, args) => args.iter().for_each(|a| expr_reads(a, read)),
        Expr::Agg { set, args, .. } => {
            read(set.as_deref().unwrap_or("_"));
            args.iter().for_each(|a| expr_reads(a, read));
        }
        Expr::SetProp { set, .. } => read(set),
        Expr::Unary(_, a) => expr_reads(a, read),
        Expr::Binary(_, a, b) => {
            expr_reads(a, read);
            expr_reads(b, read);
        }
        Expr::Ternary(a, b, c) => {
            expr_reads(a, read);
            expr_reads(b, read);
            expr_reads(c, read);
        }
    }
}

fn entry_reads(entries: &[MakeEntry], read: &mut impl FnMut(&str)) {
    for e in entries {
        if let MakeKey::Generic { from: Some(set) } = &e.key {
            read(set);
        }
        if let Some(v) = &e.value {
            expr_reads(v, read);
        }
    }
}

/// Whether a statement (with the statements inside it) reads the set.
pub(super) fn reads_set(s: &Stmt, set: &str) -> bool {
    let mut reads = std::collections::HashMap::new();
    count_reads(std::slice::from_ref(s), &mut reads);
    reads.contains_key(set)
}

/// The statement that answers `b` without storing the result of `a`, for
/// the pair `nwr(area.c)[name]->.s; nwr.s[name~"x"];`: a query into a named
/// set, then a query that takes that set and tests tags only. Every filter
/// of a query is a test of the element alone, so the second result is
/// what the filters of both statements pass, of the types both name. The
/// tag filters of `b` then run where the elements are decoded, before the
/// spatial tests of `a` (the area test of every named element of a city
/// costs far more than the regex).
///
/// Only for pairs where the fused statement behaves as `a` does: element
/// types only, `a` not a standalone criterion (those ignore the global
/// bbox) and with a clause that keeps it from the "filters too weak"
/// remark. The caller checks that nothing else reads the set of `a`.
fn fused(a: &Stmt, b: &Stmt) -> Option<Stmt> {
    let (
        StmtKind::Query {
            types: ta,
            filters: fa,
        },
        StmtKind::Query {
            types: tb,
            filters: fb,
        },
    ) = (&a.kind, &b.kind)
    else {
        return None;
    };
    if a.into == "_" || ta.area || ta.derived || tb.area || tb.derived || is_standalone(ta, fa) {
        return None;
    }
    let is_tag = |f: &Filter| {
        matches!(
            f,
            Filter::HasKey(_)
                | Filter::NotKey(_)
                | Filter::Eq(..)
                | Filter::Ne(..)
                | Filter::Regex { .. }
                | Filter::KeyRegex { .. }
                | Filter::NotKeyRegex(_)
        )
    };
    let strong = |f: &Filter| {
        matches!(
            f,
            Filter::HasKey(_)
                | Filter::Eq(..)
                | Filter::KeyRegex { .. }
                | Filter::Regex { neg: false, .. }
        ) || matches!(
            f,
            Filter::BBox(_)
                | Filter::Ids(_)
                | Filter::Around { .. }
                | Filter::Poly(_)
                | Filter::Area { .. }
                | Filter::Recurse { .. }
                | Filter::RecurseOp(_)
                | Filter::Input(_)
        )
    };
    if fa.iter().any(|f| matches!(f, Filter::Pivot(_))) || !fa.iter().any(strong) {
        return None;
    }
    let inputs = fb.iter().filter(|f| matches!(f, Filter::Input(_))).count();
    let tags: Vec<Filter> = fb.iter().filter(|f| is_tag(f)).cloned().collect();
    if inputs != 1
        || tags.is_empty()
        || tags.len() + 1 != fb.len()
        || !fb
            .iter()
            .any(|f| matches!(f, Filter::Input(s) if *s == a.into))
    {
        return None;
    }
    let types = Types {
        node: ta.node && tb.node,
        way: ta.way && tb.way,
        relation: ta.relation && tb.relation,
        area: false,
        derived: false,
    };
    let mut filters = fa.clone();
    filters.extend(tags);
    Some(Stmt {
        kind: StmtKind::Query { types, filters },
        into: b.into.clone(),
        line: a.line,
    })
}

/// Every statement list that `exec_block` runs: the script and the bodies
/// of loops and `if`. The members of a union are not such a list: the
/// union reads the result of each.
fn for_each_block(stmts: &mut Vec<Stmt>, f: &mut dyn FnMut(&mut Vec<Stmt>)) {
    for s in stmts.iter_mut() {
        match &mut s.kind {
            StmtKind::Foreach { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::Complete { body, .. } => for_each_block(body, f),
            StmtKind::If { then, els, .. } => {
                for_each_block(then, f);
                for_each_block(els, f);
            }
            _ => {}
        }
    }
    f(stmts);
}

/// Replace each pair of statements `fused` accepts by its statement, when
/// the only reads of the set between them are the second statements of
/// such pairs (so no statement sees that the set is not stored).
pub fn fuse_filter_pairs(stmts: &mut Vec<Stmt>) {
    #[cfg(test)]
    if tests::FUSE_OFF.get() {
        return;
    }
    let mut reads = std::collections::HashMap::new();
    count_reads(stmts, &mut reads);
    let mut pairs: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for_each_block(stmts, &mut |block| {
        for w in block.windows(2) {
            if fused(&w[0], &w[1]).is_some() {
                *pairs.entry(w[0].into.clone()).or_default() += 1;
            }
        }
    });
    pairs.retain(|set, n| reads.get(set) == Some(n));
    if pairs.is_empty() {
        return;
    }
    for_each_block(stmts, &mut |block| {
        let mut i = 0;
        while i + 1 < block.len() {
            match fused(&block[i], &block[i + 1]) {
                Some(f) if pairs.contains_key(&block[i].into) => {
                    #[cfg(test)]
                    tests::FUSED.set(tests::FUSED.get() + 1);
                    block[i] = f;
                    block.remove(i + 1);
                }
                _ => i += 1,
            }
        }
    });
}

/// A regex filter with literal prefixes (`^X`): the tag index has its
/// candidates under the values with those prefixes.
pub(super) fn anchored(t: &TagFilter) -> bool {
    matches!(
        t,
        TagFilter::Regex {
            neg: false,
            prefixes: Some(_),
            ..
        }
    )
}

/// A regex filter that has to be tested on every value of its key.
fn unanchored(t: &TagFilter) -> bool {
    matches!(t, TagFilter::Regex { neg: false, .. }) && !anchored(t)
}

fn indexed_tag(t: &TagFilter) -> bool {
    matches!(t, TagFilter::Eq(..)) || anchored(t)
}

/// The part of the chunks of a small region that a key filter or an
/// unanchored regex may take in index steps (`query_type`); an anchored
/// regex reads only the values with its prefixes and may take as many as
/// the region has chunks.
const KEY_STEPS_PART: usize = 8;

/// Closed ways (rectangles) of an `(area)` clause up to which its cell
/// ranges are worked out to narrow the ranges of another clause
/// (`narrow_ranges`); the ranges of DB areas are kept with them.
const NARROW_IMPLICIT_RECTS: usize = 10_000;

/// How many times the region cost of the chosen clause another clause may
/// cost and still narrow its ranges (`narrow_ranges`). A much larger
/// clause leaves out few of its cells, and its ranges (a large box, an
/// area beside an `around` clause, read whole) cost more than they save:
/// those of all of Russia take 26 ms (ways), for a box of a few streets
/// inside it.
const NARROW_COST_MAX: u64 = 8;

/// The region of a statement (`spatial_rects`): the rectangles of the
/// clause with the lowest cost (`region_cost`, `around_cost`), whether its
/// test follows great-circle edges (`around`, implicit areas:
/// `arc_ranges`), which clause it is in the order bbox, poly, around,
/// area, and the cost of each clause in that order (0 for a single one).
struct Region<'a> {
    rects: Cow<'a, [Rect]>,
    arcs: bool,
    chosen: usize,
    costs: Vec<u64>,
}

/// The ranges of the clause `spatial_rects` chose (`ranges`), without the
/// cells that the ranges of another `bbox`, `poly` or `(area)` clause of
/// the statement leave out. The ranges of a clause, as they are read when
/// it is the only one, hold the cell of every element that passes it; an
/// element of the answer passes every clause, so its cell lies in the
/// ranges of each. A country area with a global `[bbox:]` beside it read
/// every way in the box, also in the countries around it; the cells in
/// both lie along the border. Only the clauses up to `NARROW_COST_MAX` times
/// the cost of the chosen one take part, a DB area with the ranges of its
/// part near the chosen clause (`ranges_near`). `around` clauses are left
/// as they are: their ranges cost more.
fn narrow_ranges(
    kind: Kind,
    plan: &Plan,
    n_arounds: usize,
    area_ctxs: &[std::rc::Rc<super::area::AreaCtx>],
    region: &Region,
    mut ranges: Vec<CodeRange>,
) -> Vec<CodeRange> {
    #[cfg(test)]
    if tests::NARROW_OFF.get() {
        return ranges;
    }
    #[cfg(test)]
    let given = ranges.clone();
    let limit = region.costs[region.chosen].saturating_mul(NARROW_COST_MAX);
    let take = |i: usize| {
        let t = i != region.chosen && region.costs[i] <= limit;
        #[cfg(test)]
        tests::NARROW_CLAUSES.set(tests::NARROW_CLAUSES.get() + t as usize);
        t
    };
    let (nb, np) = (plan.bboxes.len(), plan.polys.len());
    for (i, b) in plan.bboxes.iter().enumerate() {
        if take(i) {
            ranges = intersect_ranges(&ranges, &ranges_for(kind, &b.rects()));
        }
    }
    for (i, p) in plan.polys.iter().enumerate() {
        if take(nb + i) {
            ranges = intersect_ranges(&ranges, &ranges_for(kind, &p.bbox().rects()));
        }
    }
    for (i, c) in area_ctxs.iter().enumerate() {
        if !take(nb + np + n_arounds + i) {
            continue;
        }
        // as `area_ranges` takes them for the clause alone
        if c.has_implicit() {
            if c.rects.len() <= NARROW_IMPLICIT_RECTS {
                ranges = intersect_ranges(&ranges, &arc_ranges(kind, &c.rects));
            }
        } else if region.arcs {
            ranges = intersect_ranges(&ranges, &c.cell_ranges(kind));
        } else {
            // the part of the area near the chosen clause: a small box in
            // a country reads none of its other ranges
            ranges = intersect_ranges(&ranges, &ranges_near(kind, &c.rects, &region.rects));
        }
    }
    #[cfg(test)]
    tests::NARROWED.set(ranges != given);
    ranges
}

/// A spatial clause of a relation statement as `rel_spatial_by_members`
/// tests it on the member nodes and ways.
enum MemberTest<'a> {
    Around(&'a AroundSource, f64),
    Poly(PolyTest),
}

type SpatialClause<'a> = (MemberTest<'a>, Cow<'a, [Rect]>);
type Positions = rustc_hash::FxHashMap<Id, crate::geo::Pt>;

fn intersect_ids(prev: Option<Vec<Id>>, ids: Vec<Id>) -> Vec<Id> {
    let Some(mut prev) = prev else {
        return ids;
    };
    prev.retain(|i| ids.binary_search(i).is_ok());
    prev
}

fn spatial_clauses<'a>(
    filters: &[Filter],
    arounds: &'a [(AroundSource, f64)],
) -> Option<Vec<SpatialClause<'a>>> {
    // About 0.01 square degrees (10 x 7 km in central Europe).
    const MAX_REGION: f64 = 1e12;
    let size = |rects: &[Rect]| -> f64 {
        rects
            .iter()
            .map(|x| (x.y1 - x.y0) as f64 * (x.x1 - x.x0) as f64)
            .sum()
    };
    let mut next_around = arounds.iter();
    let mut tests = Vec::new();
    for filter in filters {
        let clause = match filter {
            Filter::Poly(pts) => {
                let poly = Polygon { pts: pts.clone() };
                let rects = poly.bbox().rects();
                (MemberTest::Poly(poly.prepare()), Cow::Owned(rects))
            }
            Filter::Around { .. } => {
                let (src, r) = next_around.next()?;
                (MemberTest::Around(src, *r), src.bbox_rects(*r))
            }
            _ => continue,
        };
        if size(&clause.1) > MAX_REGION {
            return None;
        }
        tests.push(clause);
    }
    (!tests.is_empty() && next_around.next().is_none()).then_some(tests)
}

const MAX_CANDIDATES: usize = 20_000;
const MEMBER_COST: usize = 4;

struct CandidateBudget {
    region_nodes: usize,
    cap: usize,
    scan_ok: bool,
}

impl CandidateBudget {
    /// Up to the estimate the candidates are kept whatever their
    /// members. More are kept while they and the members they need cost
    /// less than the nodes of the region, a candidate costing as a
    /// member (the buildings or multipolygons of a city: 10^4 relations
    /// with a few ways each); the reading stops once they cost more (the
    /// thousands of routes near a city centre, 10^6 members). With
    /// polygons only, members past that are picked out of the region,
    /// and the reading stops at twice as many members as the region has
    /// nodes: decoding a member costs a fraction of reading a node.
    fn over(&self, n: usize, members: usize) -> bool {
        n > MAX_CANDIDATES
            || if self.scan_ok {
                members > 2 * self.region_nodes
            } else {
                n > self.cap && (n + members) * MEMBER_COST > self.region_nodes
            }
    }
}

impl MemberTest<'_> {
    fn candidate_ranges(&self, rects: &[Rect], plan: &Plan) -> (Vec<CodeRange>, Option<Vec<Rect>>) {
        let cost = match self {
            Self::Around(src, _) => around_cost(src, rects),
            Self::Poly(_) => region_cost(rects),
        };
        let bbox = plan
            .bboxes
            .iter()
            .map(|b| b.rects())
            .map(|rs| (region_cost(&rs), rs))
            .filter(|(n, _)| *n < cost)
            .min_by_key(|(n, _)| *n)
            .map(|(_, rs)| rs);
        let ranges = match (&bbox, self) {
            (Some(rs), _) => ranges_for(Kind::Relation, rs),
            (None, Self::Around(..)) => arc_ranges(Kind::Relation, rects),
            (None, Self::Poly(_)) => ranges_for(Kind::Relation, rects),
        };
        (ranges, bbox)
    }

    fn near(&self, b: &Rect, rs: &[Rect]) -> bool {
        match self {
            // Around follows great-circle edges.
            Self::Around(src, _) => b.may_cross() || src.near_box(rs, &b.arc_box()),
            Self::Poly(_) => meets_region(b, rs),
        }
    }

    fn by_box(&self, b: &Rect) -> Option<bool> {
        match self {
            Self::Poly(p) if rel_boxes_on() && !b.may_cross() => match p.rect_pos(b) {
                RectPos::Inside => Some(true),
                RectPos::Apart => Some(false),
                RectPos::Border => None,
            },
            _ => None,
        }
    }
}

// An edge across the antimeridian leaves its box and needs a geometry test.
fn meets_region(b: &Rect, rs: &[Rect]) -> bool {
    b.may_cross() || rs.iter().any(|r| r.grow(1).intersects(b))
}

fn keep_relation(
    r: &Relation,
    tags: &[TagFilter],
    tests: &[SpatialClause],
    bbox: Option<&[Rect]>,
) -> bool {
    r.spatial
        && !r.bbox.is_empty()
        && tags.iter().all(|t| t.matches(&r.tags))
        && tests
            .iter()
            .all(|(test, rs)| test.near(&r.bbox, rs) && test.by_box(&r.bbox) != Some(false))
        && bbox.is_none_or(|rs| meets_region(&r.bbox, rs))
}

fn around_way(w: &Way, src: &AroundSource, rs: &[Rect]) -> bool {
    !w.missing && !w.bbox.is_empty() && (w.bbox.may_cross() || src.near_box(rs, &w.bbox.arc_box()))
}

fn needs_members(r: &Relation, tests: &[SpatialClause]) -> bool {
    tests.iter().any(|(test, _)| test.by_box(&r.bbox).is_none())
}

enum CandidateMembers {
    ById(Positions, Vec<Way>),
    Region(MemberIds),
}

struct MemberIds {
    nodes: HashSet<Id>,
    ways: HashSet<Id>,
}

impl MemberIds {
    fn matching(nodes: HashSet<Id>, close: &[&Way], pass: Vec<bool>) -> Self {
        let ways = close
            .iter()
            .zip(pass)
            .filter(|(_, p)| *p)
            .map(|(w, _)| w.id)
            .collect();
        Self { nodes, ways }
    }

    fn any_in(&self, rel: &Relation) -> bool {
        rel.members.iter().any(|m| match m.mtype {
            ElemType::Node => self.nodes.contains(&m.id),
            ElemType::Way => self.ways.contains(&m.id),
            _ => false,
        })
    }
}

// Defer loading short ways until a candidate comes near. The box of
// a long way can cover many tiles far from the line.
fn lazy_way(w: &Way) -> bool {
    !w.bbox.may_cross()
        && (w.bbox.y1 >> 16) - (w.bbox.y0 >> 16) < LAZY_TILES
        && (w.bbox.x1 >> 16) - (w.bbox.x0 >> 16) < LAZY_TILES
}

fn member_ids<'a>(rels: impl Iterator<Item = &'a Relation>) -> (Vec<Id>, Vec<Id>) {
    let (mut nids, mut wids) = (Vec::new(), Vec::new());
    for r in rels {
        for m in &r.members {
            match m.mtype {
                ElemType::Node => nids.push(m.id),
                ElemType::Way => wids.push(m.id),
                _ => {}
            }
        }
    }
    nids.sort_unstable();
    nids.dedup();
    wids.sort_unstable();
    wids.dedup();
    (nids, wids)
}

/// The member way test of `poly` on relations (C++ `add_border = false`);
/// ways with a missing node never match.
fn poly_member_way(poly: &PolyTest, v: &[Option<crate::geo::Pt>]) -> bool {
    if v.is_empty() || v.iter().any(|p| p.is_none()) {
        return false;
    }
    let pts: Vec<crate::geo::Pt> = v.iter().flatten().copied().collect();
    if pts.len() == 1 {
        poly.contains_pt(pts[0])
    } else {
        poly.matches_line(&pts, false)
    }
}

/// `poly_member_way` for each of the ways. A way with its box strictly
/// inside the polygon passes and one with its box apart from it fails
/// without its vertices; only those of the others are looked up. In a city
/// polygon most ways are inside or apart: the vertices of all would be
/// 10^6 node lookups.
fn poly_member_ways(f: &Fetch, poly: &PolyTest, ways: &[&Way]) -> Result<Vec<bool>> {
    let mut pass = vec![false; ways.len()];
    let mut border = Vec::new();
    let boxes = way_boxes_on();
    for (i, w) in ways.iter().enumerate() {
        if i % 1024 == 0 {
            f.limits.check()?;
        }
        match if boxes {
            poly.rect_pos(&w.bbox)
        } else {
            RectPos::Border
        } {
            RectPos::Inside if !w.missing && !w.nodes.is_empty() => pass[i] = true,
            RectPos::Apart => {}
            _ => border.push(i),
        }
    }
    let refs: Vec<&Way> = border.iter().map(|&i| ways[i]).collect();
    let verts = super::geom::way_vertices(f, &refs)?;
    for i in border {
        f.limits.check()?;
        pass[i] = poly_member_way(poly, &verts[&ways[i].id]);
    }
    Ok(pass)
}

/// Whether the way tests of `poly` on relations decide by the box of a way
/// where they can (`poly_member_ways`); off in tests to compare.
fn way_boxes_on() -> bool {
    #[cfg(test)]
    return !tests::WAY_BOXES_OFF.get();
    #[cfg(not(test))]
    true
}

/// Whether `rel_spatial_by_candidates` decides relations by their box
/// where it can; off in tests to compare.
fn rel_boxes_on() -> bool {
    #[cfg(test)]
    return !tests::REL_BOXES_OFF.get();
    #[cfg(not(test))]
    true
}

/// Elements whose geometries a spatial test builds at a time (`query_type`).
fn geom_batch() -> usize {
    #[cfg(test)]
    if let Some(n) = tests::GEOM_BATCH.get() {
        return n;
    }
    1 << 16
}

/// Whether relation geometry for the spatial tests may leave out the
/// members far from every region; off in tests to compare.
fn reduce_rel_geoms(_plan: &Plan) -> bool {
    #[cfg(test)]
    return !tests::NEAR_GEOMS_OFF.get();
    #[cfg(not(test))]
    true
}

/// Cost of reading a region, for choosing where to read: the level-16
/// tiles of its rectangles (see `tile_runs`: those of small rectangles
/// count once, larger ones count whole), and a sixteenth of a tile for
/// each rectangle, which its ranges cost to prepare. Many small rectangles
/// along a long `around` source (a river with radius 0) cover more tiles
/// than their area says, and those of a cluster of points share tiles.
fn region_cost(rects: &[Rect]) -> u64 {
    let tiles: u64 = tile_runs(rects)
        .iter()
        .map(|r| {
            ((r.y1 >> 16) - (r.y0 >> 16) + 1) as u64 * ((r.x1 >> 16) - (r.x0 >> 16) + 1) as u64
        })
        .sum();
    tiles + rects.len() as u64 / 16
}

/// Ways an `around` source must have in a set before it takes them by
/// their stored box (`AroundSource::add_lazy`): the vertices of fewer are
/// looked up faster than their boxes are sorted out.
fn lazy_min() -> usize {
    #[cfg(test)]
    if let Some(n) = tests::LAZY_MIN.get() {
        return n;
    }
    2000
}

/// Level-16 tiles in each direction that the box of a lazy way of an
/// `around` source spans at most (about 2 km).
const LAZY_TILES: u32 = 3;

/// The box of a geometry for `AroundSource::lazy_near`, with the bulge of
/// its edges; None when it does not have a point that an `around` test can pass (a
/// way with a missing node never passes).
fn geom_box(g: &EGeom) -> Option<Rect> {
    let line = |b: &mut Rect, v: &[Option<crate::geo::Pt>]| {
        if v.iter().all(|p| p.is_some()) {
            v.iter().flatten().for_each(|p| b.extend(*p));
        }
    };
    let mut b = Rect::EMPTY;
    match g {
        EGeom::Point(p) => return Some(Rect::point(*p)),
        EGeom::Line(v) => line(&mut b, v),
        EGeom::Multi { points, lines } => {
            points.iter().for_each(|p| b.extend(*p));
            lines.iter().for_each(|l| line(&mut b, l));
        }
        EGeom::Empty => {}
    }
    (!b.is_empty()).then(|| b.arc_box())
}

/// `around_match` on the source and on the vertices of its lazy ways near
/// the element (`Engine::around_fine`).
fn around_match_with(src: &AroundSource, fine: Option<&AroundSource>, g: &EGeom, r: f64) -> bool {
    around_match(src, g, r) || fine.is_some_and(|f| around_match(f, g, r))
}

/// `region_cost` of the cover of an `around` source, with each segment
/// counted twice: the cover held a rectangle for each vertex and each
/// segment when the costs were set, and they decide between this region
/// and a bbox. Counted so, a cover of more than 2^20 tiles is not sorted
/// into distinct tiles (`tile_runs` does not either) and costs the sum
/// of its rectangles. With the plain count, the two rivers of a set
/// (10^5 segments, 10^6 tiles) cost less than a bbox over a canyon that
/// holds little data: the statement sorted the tiles three times and read
/// the rivers, 0.48 s for 0.25 s.
fn around_cost(src: &AroundSource, rects: &[Rect]) -> u64 {
    const MAX_TILES: u64 = 1 << 20;
    let segments = src.segments.len() as u64;
    let items = (rects.len() as u64).max(1);
    let tiles: u64 = rects
        .iter()
        .filter(|r| !r.is_empty())
        .map(|r| {
            ((r.y1 >> 16) - (r.y0 >> 16) + 1) as u64 * ((r.x1 >> 16) - (r.x0 >> 16) + 1) as u64
        })
        .sum();
    // the share of the segments in the rectangles, once more
    let twice = |n: u64| n + (n as u128 * segments.min(items) as u128 / items as u128) as u64;
    if twice(tiles) > MAX_TILES {
        return twice(tiles) + twice(rects.len() as u64) / 16;
    }
    region_cost(rects) + segments / 16
}

/// `around` test per spec §6, on the points and segments of the source
/// (not its lazy ways: `around_match_with`).
pub fn around_match(src: &AroundSource, g: &EGeom, r: f64) -> bool {
    // Lazy ways are tested by `around_match_with`.
    if src.points.is_empty() && src.segments.is_empty() {
        return false;
    }
    let test = AroundTest::new(src, r);
    let mut cand = Vec::new();
    match g {
        EGeom::Point(p) => test.point(p.lat(), p.lon()),
        EGeom::Line(v) => test.way(v, &mut cand),
        EGeom::Multi { points, lines } => {
            points.iter().any(|p| test.point(p.lat(), p.lon()))
                || lines.iter().any(|l| test.way(l, &mut cand))
        }
        EGeom::Empty => false,
    }
}

struct AroundTest<'a> {
    src: &'a AroundSource,
    r: f64,
    lat_reach: f64,
    sin_reach: f64,
}

impl<'a> AroundTest<'a> {
    fn new(src: &'a AroundSource, r: f64) -> Self {
        // Two points are at least as far from each other as their latitudes,
        // and as one is from the meridian of the other (the arc sine of the
        // cosine of its latitude times the sine of the longitudes apart): past
        // the radius by more than the rounding of the distance (5 cm; from a
        // radius of 1 m on), the distance is not computed. A source with a
        // radius of hundreds of km has thousands of points in the grid cell of
        // each candidate.
        const DEG: f64 = 40_000_000.0 / 360.0;
        let reach = (r + 0.05) * (1.0 + 1e-9);
        let (lat_reach, sin_reach) = if r >= 1.0 && reach / crate::geo::ARC_TO_METER < 1.5 {
            (
                reach / DEG,
                (reach / crate::geo::ARC_TO_METER).sin() * (1.0 + 1e-12),
            )
        } else {
            (f64::INFINITY, f64::INFINITY)
        };
        Self {
            src,
            r,
            lat_reach,
            sin_reach,
        }
    }

    fn near_point(
        &self,
        lat: f64,
        lon: f64,
        cos_lat: &std::cell::OnceCell<f64>,
        c: &(f64, f64),
    ) -> bool {
        use crate::geo::great_circle_dist;
        let Self {
            r,
            lat_reach,
            sin_reach,
            ..
        } = *self;
        if (c.0 - lat).abs() > lat_reach {
            return false;
        }
        let dlon = (c.1 - lon).abs();
        if dlon <= 90.0
            && *cos_lat.get_or_init(|| lat.to_radians().cos()) * dlon.to_radians().sin() > sin_reach
        {
            return false;
        }
        (r > 0.0 && great_circle_dist(c.0, c.1, lat, lon) <= r)
            || ((c.0 - lat).abs() < 1e-7 && (c.1 - lon).abs() < 1e-7)
    }

    // Items past the segments are lazy ways.
    fn indexed(
        &self,
        ids: impl Iterator<Item = u32>,
        point: impl Fn(usize) -> bool,
        segment: impl Fn(usize, &crate::geo::Segment) -> bool,
    ) -> bool {
        let np = self.src.points.len();
        ids.map(|id| id as usize).any(|i| {
            if i < np {
                point(i)
            } else {
                self.src
                    .segments
                    .get(i - np)
                    .is_some_and(|s| segment(i - np, s))
            }
        })
    }

    fn point(&self, lat: f64, lon: f64) -> bool {
        use crate::geo::{Segment, cartesian};
        let src = self.src;
        let cp = std::cell::OnceCell::new();
        let cos_lat = std::cell::OnceCell::new();
        let near_point = |c: &(f64, f64)| self.near_point(lat, lon, &cos_lat, c);
        // The first end is needed only if the previous segment did not end there.
        let near_segment = |i: usize, s: &Segment| {
            near_point(&s.b)
                || (src.first_end(i) && near_point(&s.a))
                || self.near_edge(s, lat, lon, cp.get_or_init(|| cartesian(lat, lon)))
        };
        match &src.index {
            None => {
                src.points.iter().any(near_point)
                    || src
                        .segments
                        .iter()
                        .enumerate()
                        .any(|(i, s)| near_segment(i, s))
            }
            Some(ix) => self.indexed(
                ix.at_point(lat, lon),
                |i| near_point(&src.points[i]),
                near_segment,
            ),
        }
    }

    fn near_edge(&self, s: &crate::geo::Segment, lat: f64, lon: f64, cp: &crate::geo::V3) -> bool {
        use crate::geo::great_circle_dist;
        let r = self.r;
        s.line_dist(cp) <= r && {
            let ab = great_circle_dist(s.a.0, s.a.1, s.b.0, s.b.1);
            let lim = (ab * ab + r * r).sqrt();
            great_circle_dist(lat, lon, s.a.0, s.a.1) <= lim
                && great_circle_dist(lat, lon, s.b.0, s.b.1) <= lim
        }
    }

    fn segment(&self, seg: crate::geo::Segment, cand: &mut Vec<u32>) -> bool {
        use crate::geo::{Segment, great_circle_dist};
        let (src, r, a, b) = (self.src, self.r, seg.a, seg.b);
        let ab = great_circle_dist(a.0, a.1, b.0, b.1);
        let lim = (ab * ab + r * r).sqrt();
        let near_at = |c: &(f64, f64), cc: &crate::geo::V3| {
            seg.line_dist(cc) <= r
                && great_circle_dist(c.0, c.1, a.0, a.1) <= lim
                && great_circle_dist(c.0, c.1, b.0, b.1) <= lim
        };
        let near_point = |i: usize| near_at(&src.points[i], &src.point_c(i));
        let near_segment = |i: usize, t: &Segment| {
            near_at(&t.b, &t.cb) || (src.first_end(i) && near_at(&t.a, &t.ca)) || t.intersects(&seg)
        };
        match &src.index {
            Some(ix) if ix.near_segment(&seg, cand) => {
                self.indexed(cand.iter().copied(), near_point, near_segment)
            }
            _ => {
                (0..src.points.len()).any(near_point)
                    || src
                        .segments
                        .iter()
                        .enumerate()
                        .any(|(i, t)| near_segment(i, t))
            }
        }
    }

    fn way(&self, v: &[Option<crate::geo::Pt>], cand: &mut Vec<u32>) -> bool {
        use crate::geo::{Segment, cartesian};
        if v.is_empty() || v.iter().any(|p| p.is_none()) {
            return false;
        }
        let pts: Vec<(f64, f64)> = v.iter().flatten().map(|p| (p.lat(), p.lon())).collect();
        if pts.iter().any(|p| self.point(p.0, p.1)) {
            return true;
        }
        if pts.len() < 2 {
            return false;
        }
        // a vertex is an end of two segments
        let carts: Vec<crate::geo::V3> = pts.iter().map(|p| cartesian(p.0, p.1)).collect();
        (1..pts.len()).any(|k| {
            self.segment(
                Segment::with_cartesian(pts[k - 1], pts[k], carts[k - 1], carts[k]),
                cand,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Pt;
    use std::cell::Cell;

    #[test]
    fn id_filters_intersect_sorted_unique_ids() {
        let filters = [
            Filter::Ids(vec![8, 2, 7, 2, 1]),
            Filter::Ids(vec![2, 8, 2, 4]),
            Filter::Ids(vec![1, 7]),
        ];
        assert_eq!(Plan::new(&filters[..2]).unwrap().ids, Some(vec![2, 8]));
        assert_eq!(Plan::new(&filters).unwrap().ids, Some(vec![]));
        assert_eq!(Plan::new(&[]).unwrap().ids, None);
    }

    thread_local! {
        /// Turns off the candidate path of relation `around` on this thread.
        pub(super) static CANDIDATES_OFF: Cell<bool> = const { Cell::new(false) };
        /// What the candidate path did in the last query: answered, or why
        /// it left the query to the member path; None when not tried.
        pub(super) static CANDIDATES: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// Where the candidate path started in the last query: "tags" or "bbox".
        pub(super) static CANDIDATES_FROM: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// The clause whose region the last element query read: bbox,
        /// poly, around or area.
        pub(super) static REGION: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// Elements per batch of the geometry tests, in place of 65,536.
        pub(super) static GEOM_BATCH: Cell<Option<usize>> = const { Cell::new(None) };
        /// Turns off the reduced relation geometry (`rel_geoms_near`).
        pub(super) static NEAR_GEOMS_OFF: Cell<bool> = const { Cell::new(false) };
        /// Ways and relations of `query_type` that a polygon decided by
        /// their box, passed or failed (counted on).
        pub(super) static POLY_BOXES: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        /// The filter `most_selective` chose last, when it compared filters.
        pub(super) static PROBE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        /// Turns off the way box tests of `poly` on relations (`way_boxes_on`).
        pub(super) static WAY_BOXES_OFF: Cell<bool> = const { Cell::new(false) };
        /// Turns off the relation box tests of `poly` (`rel_boxes_on`).
        pub(super) static REL_BOXES_OFF: Cell<bool> = const { Cell::new(false) };
        /// Makes the candidate path pick the members of polygon clauses
        /// out of the region.
        pub(super) static MEMBER_SCAN: Cell<bool> = const { Cell::new(false) };
        /// Where the candidate path took the members it tested: "ids" or
        /// "region"; None when the boxes decided every relation.
        pub(super) static MEMBERS_FROM: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// Where the member path took the nodes and ways of its last
        /// `around` clause: "found" (those of the statement) or "read".
        pub(super) static AROUND_MEMBERS: Cell<Option<&'static str>> = const { Cell::new(None) };
        /// `lazy_min` on this thread.
        pub(super) static LAZY_MIN: Cell<Option<usize>> = const { Cell::new(None) };
        /// Lazy ways of `around` sources whose vertices were loaded.
        pub(super) static LAZY_LOADED: Cell<usize> = const { Cell::new(0) };
        /// Whether the last element query with a region and without a
        /// `key=value` filter took its candidates from the tag index.
        pub(super) static INDEXED: Cell<bool> = const { Cell::new(false) };
        /// Index steps a key or regex filter may take in a small region,
        /// in place of the chunk count of the region.
        pub(super) static INDEX_STEPS: Cell<Option<usize>> = const { Cell::new(None) };
        /// Turns off `narrow_ranges`.
        pub(super) static NARROW_OFF: Cell<bool> = const { Cell::new(false) };
        /// Whether the last `narrow_ranges` with more than one clause left
        /// out cells of the ranges it was given.
        pub(super) static NARROWED: Cell<bool> = const { Cell::new(false) };
        /// Clauses that narrowed the ranges of the chosen one, counted.
        pub(super) static NARROW_CLAUSES: Cell<usize> = const { Cell::new(0) };
        /// The most filters that gave the candidates of an element query
        /// with a `key=value` filter since it was last reset
        /// (`indexed_candidates`).
        pub(super) static READ: Cell<usize> = const { Cell::new(0) };
        /// Candidates over which `indexed_candidates` reads the other
        /// filters, in place of 20,000.
        pub(super) static NARROW: Cell<Option<usize>> = const { Cell::new(None) };
        /// Where `most_selective` stops counting, in place of 20,000.
        pub(super) static COUNT_CAP: Cell<Option<usize>> = const { Cell::new(None) };
        /// The filter whose candidates `indexed_candidates` read first,
        /// last time.
        pub(super) static FIRST: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        /// How many tag filters the last decoding of index candidates
        /// tested before decoding an element whole (`at_tagged`).
        pub(super) static TESTED_FIRST: Cell<usize> = const { Cell::new(0) };
        /// The filter whose candidates `index_candidates` read last.
        pub(super) static INDEX_FILTER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        /// Makes a region scan decode every element before the tag filters
        /// (`in_ranges_tagged`).
        pub(super) static RANGES_PLAIN: Cell<bool> = const { Cell::new(false) };
        /// `(area)` clauses that took the polygons of the clause before
        /// (`shared_area_ctx`).
        pub(super) static AREA_CTX_SHARED: Cell<usize> = const { Cell::new(0) };
        /// Statements that took the cell ranges of the shared `(area)`
        /// clause from the statement before (`area_ranges`).
        pub(super) static AREA_RANGES_SHARED: Cell<usize> = const { Cell::new(0) };
        /// In place of `AREA_KEEP_MAX`.
        pub(super) static AREA_KEEP_MAX: Cell<Option<u64>> = const { Cell::new(None) };
        /// Turns off `fuse_filter_pairs`.
        pub(in crate::exec) static FUSE_OFF: Cell<bool> = const { Cell::new(false) };
        /// Nodes meet their boxes as geometries after the scan, as ways do.
        pub(super) static NODE_BOX_PLAIN: Cell<bool> = const { Cell::new(false) };
        /// Pairs `fuse_filter_pairs` replaced since it was last reset.
        pub(in crate::exec) static FUSED: Cell<usize> = const { Cell::new(0) };
        /// Candidates of a first `[key]` filter over which
        /// `index_candidates` reads a regex, in place of 500,000.
        pub(super) static MANY: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// A 30 x 30 grid of nodes 0.002 degrees apart in Paris (node 466 at
    /// 48.85, 2.35), 40,000 untagged nodes 0.0001 degrees apart around the
    /// centre (the density of a city, which the cost estimate assumes), a
    /// way along each row (1000 + row) and column (2000 + column), way 3000
    /// (466, 467), way 3001 with a missing node, and the given relations,
    /// as OSM XML.
    fn grid_osm(relations: &str) -> String {
        grid_osm_with("", "", relations)
    }

    /// `grid_osm` with more nodes (ids from 200,000) and ways (from 4000).
    fn grid_osm_with(nodes: &str, ways: &str, relations: &str) -> String {
        let mut x =
            String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<osm version=\"0.6\">\n");
        let m = r#"version="1" timestamp="2020-01-01T00:00:00Z" uid="1" user="a" changeset="1""#;
        let id = |i: usize, j: usize| i * 30 + j + 1;
        for i in 0..30 {
            for j in 0..30 {
                x += &format!(
                    "<node id=\"{}\" lat=\"{:.3}\" lon=\"{:.3}\" {m}/>\n",
                    id(i, j),
                    48.82 + i as f64 * 0.002,
                    2.32 + j as f64 * 0.002
                );
            }
        }
        for i in 0..200 {
            for j in 0..200 {
                x += &format!(
                    "<node id=\"{}\" lat=\"{:.5}\" lon=\"{:.5}\" {m}/>\n",
                    100_000 + i * 200 + j,
                    48.84005 + i as f64 * 0.0001,
                    2.34005 + j as f64 * 0.0001
                );
            }
        }
        x += &nodes.replace("{m}", m);
        let way = |wid: usize, nodes: &[usize]| {
            let nds: String = nodes.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
            format!("<way id=\"{wid}\" {m}>{nds}<tag k=\"highway\" v=\"residential\"/></way>\n")
        };
        for i in 0..30 {
            x += &way(1000 + i, &(0..30).map(|j| id(i, j)).collect::<Vec<_>>());
        }
        for j in 0..30 {
            x += &way(2000 + j, &(0..30).map(|i| id(i, j)).collect::<Vec<_>>());
        }
        x += &way(3000, &[466, 467]);
        x += &way(3001, &[466, 999_999]);
        x += &ways.replace("{m}", m);
        x += &relations.replace("{m}", m);
        x += "</osm>\n";
        x
    }

    fn relation(id: usize, members: &[(&str, usize)], tags: &[(&str, &str)]) -> String {
        let ms: String = members
            .iter()
            .map(|(t, r)| format!("<member type=\"{t}\" ref=\"{r}\" role=\"\"/>"))
            .collect();
        let ts: String = tags
            .iter()
            .map(|(k, v)| format!("<tag k=\"{k}\" v=\"{v}\"/>"))
            .collect();
        format!("<relation id=\"{id}\" {{m}}>{ms}{ts}</relation>\n")
    }

    fn grid_db(name: &str, relations: &str) -> (crate::store::Db, std::path::PathBuf) {
        osm_db(name, &grid_osm(relations))
    }

    /// The geometry tests of a statement run on batches of candidates,
    /// ordered by place when they are many: the answers are those of one
    /// batch, whatever its size.
    #[test]
    fn geometry_tests_in_batches() {
        let rels = relation(5000, &[("way", 1003), ("node", 466)], &[("type", "route")])
            + &relation(5001, &[("way", 2020)], &[("type", "route")])
            + &relation(5002, &[("node", 100_000)], &[]);
        let (db, dir) = grid_db("batches", &rels);
        let queries = [
            "way(poly:\"48.83 2.33 48.87 2.33 48.87 2.37 48.83 2.36\");out ids;",
            "nwr(poly:\"48.83 2.33 48.87 2.33 48.85 2.37\");out ids;",
            "way(around:300,48.85,2.35);out ids;",
            "nwr(around:150,48.84,2.34,48.86,2.36);out ids;",
            "way(1003)->.a;way(around.a:100);out ids;",
            "way(1003)->.a;nwr(around.a:250);out ids;",
            "way(48.8,2.3,48.9,2.4)->.a;way.a(48.83,2.33,48.85,2.35);out ids;",
            "way(48.8,2.3,48.9,2.4)->.a;way.a(poly:\"48.83 2.33 48.87 2.33 48.85 2.37\");out ids;",
            "way(48.83,2.33,48.85,2.35)(around:900,48.85,2.35);out ids;",
            "way(48.8,2.3,48.9,2.4)->.a;way(id:1003,1005)->.b;way.a(around.b:500);out ids;",
            "rel(48.83,2.33,48.85,2.35);out ids;",
            "rel(around:2000,48.85,2.35);out ids;",
        ];
        let whole: Vec<String> = queries.iter().map(|q| output(&db, q)).collect();
        assert!(
            whole[0].contains("<way id=\"1010\"/>") && whole[2].contains("<way id=\"3000\"/>"),
            "{}",
            whole[0]
        );
        for n in [1, 3, 7, 50] {
            GEOM_BATCH.set(Some(n));
            for (q, want) in queries.iter().zip(&whole) {
                assert_eq!(&output(&db, q), want, "{n} {q}");
            }
        }
        GEOM_BATCH.set(None);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn osm_db(name: &str, osm_xml: &str) -> (crate::store::Db, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("overpass-relaround-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let osm = dir.join("grid.osm");
        std::fs::write(&osm, osm_xml).unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        let mut report = crate::import::ImportReport::default();
        crate::import::import_file(&db, &osm, &mut report).unwrap();
        crate::import::set_base_timestamp(&db, Some("test"), &report).unwrap();
        (db, dir)
    }

    #[test]
    fn bbox_edge_way_is_selected_and_keeps_clipped_geometry() {
        let (db, dir) = osm_db(
            "bbox-edge",
            r#"<osm version="0.6">
            <node id="1" lat="0.1" lon="0.0" version="1" timestamp="2024-01-01T00:00:00Z"/>
            <node id="2" lat="0.1" lon="1.0" version="1" timestamp="2024-01-01T00:00:00Z"/>
            <way id="10" version="1" timestamp="2024-01-01T00:00:00Z"><nd ref="1"/><nd ref="2"/></way>
        </osm>"#,
        );
        for q in [
            "way(0.1,0.4,0.2,0.6);out ids;",
            "[bbox:0.1,0.4,0.2,0.6];way;out ids;",
        ] {
            let out = output(&db, q);
            let doc = roxmltree::Document::parse(&out).unwrap();
            let ids: Vec<_> = doc
                .descendants()
                .filter(|n| n.has_tag_name("way"))
                .map(|n| n.attribute("id").unwrap())
                .collect();
            assert_eq!(ids, ["10"], "{q}");
        }
        assert_eq!(
            output(&db, "way(10);out geom(0.1,0.4,0.2,0.6);"),
            output(&db, "way(10);out geom;")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Output of the query with the candidate path on or off, and what the
    /// candidate path did.
    fn run_q(db: &crate::store::Db, q: &str, off: bool) -> (String, Option<&'static str>) {
        CANDIDATES_OFF.set(off);
        CANDIDATES.set(None);
        CANDIDATES_FROM.set(None);
        let out = output(db, q);
        CANDIDATES_OFF.set(false);
        (out, CANDIDATES.get())
    }

    /// A down recursion in a statement with input sets (`node.a(w.b)`), tested
    /// on the input set, gives what the recursion gives on its own
    /// (`node(w.b)->.x; node.a.x;`), for positions, roles and every type.
    #[test]
    fn down_recursion_on_input_sets_matches_the_recursion() {
        let dir = std::env::temp_dir().join(format!("overpass-downrec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        let file =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/data/monaco.osm.gz");
        let mut report = crate::import::ImportReport::default();
        crate::import::import_file(&db, &file, &mut report).unwrap();
        crate::import::set_base_timestamp(&db, Some("test"), &report).unwrap();
        let sets = "way[highway]->.b;node[highway]->.a;node[name]->.a2;rel[type=route]->.c;way[name]->.wn;rel[type]->.rt;";
        let pairs = [
            ("node.a(w.b)", "node(w.b)->.x;node.a.x"),
            ("node.a.a2(w.b)", "node(w.b)->.x;node.a.a2.x"),
            ("node.a(w.b:1,-1)", "node(w.b:1,-1)->.x;node.a.x"),
            ("node.a(w.b:2)", "node(w.b:2)->.x;node.a.x"),
            ("node.a2(r.c)", "node(r.c)->.x;node.a2.x"),
            ("node.a2(r.c:\"stop\")", "node(r.c:\"stop\")->.x;node.a2.x"),
            ("way.wn(r.c)", "way(r.c)->.x;way.wn.x"),
            ("way.wn(r.c:\"\")", "way(r.c:\"\")->.x;way.wn.x"),
            ("rel.rt(r.rt)", "rel(r.rt)->.x;rel.rt.x"),
            (
                "node.a(w.b)[highway=crossing]",
                "node(w.b)->.x;node.a.x[highway=crossing]",
            ),
            ("node.a(w.b)(r.c)", "node(w.b)->.x;node(r.c)->.y;node.a.x.y"),
        ];
        for (new, old) in pairs {
            let a = output(
                &db,
                &format!("[out:csv(::type,::id;false)];{sets}{new};out;"),
            );
            let b = output(
                &db,
                &format!("[out:csv(::type,::id;false)];{sets}{old};out;"),
            );
            assert_eq!(a, b, "{new}");
            assert!(!a.is_empty() || new.contains("crossing"), "{new}: empty");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Output of the query with the hooks as set on this thread.
    fn output(db: &crate::store::Db, q: &str) -> String {
        let opts = crate::exec::RunOptions {
            cli: true,
            ..Default::default()
        };
        let out = match crate::exec::run(db, q, Vec::new(), &opts) {
            Ok(p) => p.w,
            Err((Some(p), _)) => p.w,
            Err((None, e)) => panic!("{q}: {e}"),
        };
        String::from_utf8(out).unwrap()
    }

    pub(super) fn note_candidate_source(tags: bool, bbox: bool) {
        CANDIDATES_FROM.set(Some(match (tags, bbox) {
            (true, _) => "tags",
            (_, true) => "bbox",
            _ => "cells",
        }));
    }

    /// Runs the query both ways: the outputs must be equal; returns the
    /// output (ids for csv queries) and what the candidate path did.
    fn both_ways(db: &crate::store::Db, q: &str) -> (Vec<String>, Option<&'static str>) {
        let (members, _) = run_q(db, q, true);
        let (cands, what) = run_q(db, q, false);
        assert_eq!(cands, members, "{q}");
        (cands.lines().map(String::from).collect(), what)
    }

    /// The candidate path of relation `around` gives the member path's
    /// answers, and it is used where it should be.
    #[test]
    fn rel_around_candidates_match_member_path() {
        let rels = [
            relation(1, &[("way", 1015)], &[("route", "bus")]),
            relation(2, &[("way", 1000)], &[("route", "bus")]),
            relation(3, &[("node", 466)], &[("route", "tram")]),
            relation(4, &[("way", 3001), ("node", 1)], &[("route", "bus")]),
            relation(5, &[("relation", 1)], &[("route", "bus")]),
            relation(6, &[("node", 999_998), ("way", 1029)], &[("route", "bus")]),
            // box over the centre, members 3 km away
            relation(7, &[("way", 1000), ("way", 1029)], &[("route", "bus")]),
            relation(8, &[("way", 3000)], &[("type", "multipolygon")]),
            relation(9, &[("way", 2015), ("way", 1000)], &[("route", "bus")]),
            // 586 m east of the centre
            relation(10, &[("node", 470)], &[("route", "bus")]),
            relation(11, &[("node", 466)], &[("route", "bus"), ("name", "X")]),
        ]
        .concat();
        let (db, dir) = grid_db("match", &rels);
        let c = "[out:csv(::id;false)];";
        // query, what the candidate path does (None: not checked), ids
        type Case<'a> = (&'a str, Option<&'a str>, Option<&'a [&'a str]>);
        let cases: &[Case] = &[
            (
                "relation[\"route\"=\"bus\"](around:500,48.85,2.35);out ids;",
                Some("answered"),
                Some(&["1", "9", "11"]),
            ),
            (
                "relation[\"route\"~\"^(bus|tram)$\"](around:500,48.85,2.35);out ids;",
                Some("answered"),
                Some(&["1", "3", "9", "11"]),
            ),
            (
                "relation[route](around:600,48.85,2.35);out ids;",
                Some("answered"),
                Some(&["1", "3", "9", "10", "11"]),
            ),
            (
                "relation[\"route\"=\"bus\"][\"name\"=\"X\"](around:500,48.85,2.35);out ids;",
                Some("answered"),
                Some(&["11"]),
            ),
            (
                "relation[\"route\"=\"bus\"](around:500,48.85,2.35)(around:300,48.851,2.351);out ids;",
                Some("answered"),
                None,
            ),
            (
                "way(1015)->.w;relation[\"route\"=\"bus\"](around.w:50);out ids;",
                Some("answered"),
                None,
            ),
            // 10 relations against a 100 m circle: either path
            (
                "node(466);relation[route](around:100);out ids;",
                None,
                Some(&["1", "3", "9", "11"]),
            ),
            (
                "relation[\"route\"=\"bus\"](around:0,48.85,2.35);out ids;",
                None,
                Some(&["1", "9", "11"]),
            ),
            // no tag filter the index can use: the relations of the cells
            (
                "relation(around:500,48.85,2.35);out ids;",
                Some("answered"),
                Some(&["1", "3", "8", "9", "11"]),
            ),
            (
                "relation[!\"route\"](around:500,48.85,2.35);out ids;",
                Some("answered"),
                Some(&["8"]),
            ),
        ];
        for (q, what, ids) in cases {
            let q = format!("{c}{q}");
            let (out, did) = both_ways(&db, &q);
            if let Some(w) = what {
                assert_eq!(did, Some(*w), "{q}");
            }
            if let Some(ids) = ids {
                assert_eq!(
                    out,
                    ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    "{q}"
                );
            }
        }
        // A statement on sets: the relations of the sets are the candidates.
        let on_sets: &[(&str, &[&str])] = &[
            (
                "relation[route]->.r;nwr.r(around:500,48.85,2.35);out ids;",
                &["1", "3", "9", "11"],
            ),
            (
                "relation[route]->.r;relation[\"route\"=\"bus\"]->.b;rel.r.b(around:500,48.85,2.35);out ids;",
                &["1", "9", "11"],
            ),
            (
                "relation[\"type\"=\"multipolygon\"]->.m;rel.m(around:500,48.85,2.35);out ids;",
                &["8"],
            ),
            (
                "relation[route];rel._[\"route\"=\"bus\"](around:600,48.85,2.35);out ids;",
                &["1", "9", "10", "11"],
            ),
            ("rel.none(around:500,48.85,2.35);out ids;", &[]),
        ];
        for (q, ids) in on_sets {
            let q = format!("{c}{q}");
            let (out, did) = both_ways(&db, &q);
            assert_eq!(
                (did, CANDIDATES_FROM.get()),
                (Some("answered"), Some("sets")),
                "{q}"
            );
            assert_eq!(
                out,
                ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{q}"
            );
        }
        // and with a polygon: the answer of the statement with the tag
        // filter of the set in place of the set
        let poly = "(poly:\"48.84 2.34 48.86 2.34 48.86 2.36 48.84 2.36\")";
        for tags in ["[route]", "[\"route\"=\"bus\"]"] {
            let q = format!("{c}relation{tags}->.r;rel.r{poly};out ids;");
            let (out, did) = both_ways(&db, &q);
            assert_eq!(
                (did, CANDIDATES_FROM.get()),
                (Some("answered"), Some("sets")),
                "{q}"
            );
            let (direct, _) = both_ways(&db, &format!("{c}relation{tags}{poly};out ids;"));
            assert!(!direct.is_empty(), "{q}");
            assert_eq!(out, direct, "{q}");
        }
        // With a polygon too; not tried for regions over MAX_REGION.
        let q = "relation[\"route\"=\"bus\"](poly:\"48.84 2.34 48.86 2.34 48.86 2.36\")(around:500,48.85,2.35);out ids;";
        assert_eq!(
            both_ways(&db, &format!("{c}{q}")).1,
            Some("answered"),
            "{q}"
        );
        let q = "relation[\"route\"=\"bus\"](around:20000,48.85,2.35);out ids;";
        assert_eq!(both_ways(&db, &format!("{c}{q}")).1, None, "{q}");
        // Full output with geometry and tags.
        both_ways(
            &db,
            "relation[\"route\"=\"bus\"](around:500,48.85,2.35);out geom;",
        );
        both_ways(
            &db,
            "[out:json];relation[route](around:600,48.85,2.35);out geom(48.845,2.345,48.855,2.355);",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The member path of `around` takes the nodes and ways of a statement
    /// with that one clause and nothing else, and reads them without their
    /// tags otherwise: the relations are those of the candidate path and
    /// of the three statements by type.
    #[test]
    fn rel_around_members_from_the_statement() {
        let rels = [
            relation(1, &[("way", 1015)], &[("route", "bus")]),
            relation(2, &[("way", 1000)], &[("route", "bus")]),
            relation(3, &[("node", 466)], &[("route", "tram")]),
            relation(4, &[("way", 3001), ("node", 1)], &[("route", "bus")]),
            relation(5, &[("relation", 1)], &[("route", "bus")]),
            relation(6, &[("node", 999_998), ("way", 1029)], &[("route", "bus")]),
            relation(7, &[("way", 1000), ("way", 1029)], &[("route", "bus")]),
            relation(8, &[("way", 3000)], &[("type", "multipolygon")]),
        ]
        .concat();
        let (db, dir) = grid_db("found", &rels);
        let c = "[out:csv(::type,::id;false)];";
        let around = "(around:500,48.85,2.35)";
        // query, where the member path takes its nodes and ways
        let cases: &[(String, Option<&str>)] = &[
            (format!("nwr{around};out ids;"), Some("found")),
            (
                format!("(node{around};way{around};rel{around};);out ids;"),
                Some("read"),
            ),
            (format!("rel{around};out ids;"), Some("read")),
            (format!("nwr[route]{around};out ids;"), Some("read")),
            (
                format!("nwr{around}(48.84,2.34,48.86,2.36);out ids;"),
                Some("read"),
            ),
            (format!("nw{around};out ids;"), None),
            (
                "way(1015)->.w;nwr(around.w:50);out ids;".to_string(),
                Some("found"),
            ),
            (
                "way(1015)->.w;rel(around.w:50);out ids;".to_string(),
                Some("read"),
            ),
            (
                "node(466);nwr(around:100);out ids;".to_string(),
                Some("found"),
            ),
            (
                format!("nwr{around}(around:300,48.851,2.351);out ids;"),
                Some("read"),
            ),
            (
                format!("[bbox:48.84,2.34,48.86,2.36];nwr{around};out ids;"),
                Some("read"),
            ),
            (format!("nr{around};out ids;"), Some("read")),
            (format!("wr{around};out ids;"), Some("read")),
        ];
        let mut outs = Vec::new();
        for (q, from) in cases {
            let q = format!(
                "{}{q}",
                if q.starts_with('[') {
                    c.trim_end_matches(';')
                } else {
                    c
                }
            );
            AROUND_MEMBERS.set(None);
            let (members, _) = run_q(&db, &q, true);
            assert_eq!(AROUND_MEMBERS.get(), *from, "{q}");
            let (cands, _) = run_q(&db, &q, false);
            assert_eq!(members, cands, "{q}");
            outs.push(members);
        }
        assert!(
            outs[0].contains("relation\t1\n")
                && outs[0].contains("relation\t3\n")
                && outs[0].contains("relation\t8\n")
                && !outs[0].contains("relation\t2\n"),
            "{}",
            outs[0]
        );
        assert_eq!(outs[0], outs[1]);
        assert!(outs[6].contains("relation\t1\n"), "{}", outs[6]);
        assert!(outs[6].ends_with(&outs[7]), "{} {}", outs[6], outs[7]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A large set of ways as an `around` source is taken by the stored
    /// boxes of its ways, and the vertices are loaded for the ways near the
    /// candidates: the answers are those of the source with all vertices,
    /// on both paths of relations, in batches, and few ways are loaded for
    /// candidates in one corner.
    #[test]
    fn around_lazy_ways_match_loaded_ways() {
        let m = "{m}";
        // 150 small ways on the dense grid (rows and columns 20 apart): an
        // L of three nodes, every tenth closed, one with a missing node
        let dense = |i: usize, j: usize| 100_000 + i * 200 + j;
        let mut ways = String::new();
        for k in 0..150 {
            let (i, j) = (5 + (k / 15) * 20, 5 + (k % 15) * 13);
            let mut nds = vec![dense(i, j), dense(i + 3, j), dense(i + 3, j + 4)];
            if k % 10 == 0 {
                nds.push(dense(i, j));
            }
            if k == 77 {
                nds.push(999_997);
            }
            let nds: String = nds.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
            ways += &format!(
                "<way id=\"{}\" {m}>{nds}<tag k=\"small\" v=\"yes\"/></way>\n",
                5000 + k
            );
        }
        // a way of one node, and one across the antimeridian
        ways += &format!(
            "<way id=\"5200\" {m}><nd ref=\"{}\"/><tag k=\"small\" v=\"yes\"/></way>\n",
            dense(190, 190)
        );
        ways += &format!(
            "<way id=\"5201\" {m}><nd ref=\"300001\"/><nd ref=\"300002\"/><tag k=\"small\" v=\"yes\"/></way>\n"
        );
        let nodes = format!(
            "<node id=\"300001\" lat=\"10.0\" lon=\"179.9995\" {m}/>\n<node id=\"300002\" lat=\"10.0\" lon=\"-179.9995\" {m}/>\n<node id=\"300003\" lat=\"10.0003\" lon=\"180.0\" {m}><tag k=\"probe\" v=\"yes\"/></node>\n"
        );
        let members: Vec<_> = (5000..5150)
            .chain([5200, 5201])
            .map(|id| ("way", id))
            .chain([("node", 466)])
            .collect();
        let rels = [
            relation(1, &[("way", 1015)], &[("route", "bus")]),
            relation(2, &[("way", 1000)], &[("route", "bus")]),
            relation(3, &[("node", 466)], &[("route", "tram")]),
            relation(4, &[("node", dense(8, 5))], &[("route", "tram")]),
            relation(5, &[("way", 5003), ("way", 1029)], &[("route", "bus")]),
            relation(6, &[("way", 5077)], &[]),
            relation(7, &[("node", 300_003)], &[]),
            relation(8, &members, &[]),
            relation(9, &[("way", 5003), ("way", 5201), ("node", 466)], &[]),
        ]
        .concat();
        let (db, dir) = osm_db("lazy", &grid_osm_with(&nodes, &ways, &rels));
        let c = "[out:csv(::type,::id;false)];";
        let s = "way[small]->.s;";
        let queries = [
            format!("{s}node(around.s:10);out ids;"),
            format!("{s}node(around.s:0);out ids;"),
            format!("{s}way(around.s:0);out ids;"),
            format!("{s}way(around.s:12);out ids;"),
            format!("{s}nwr(around.s:30);out ids;"),
            format!("{s}nwr(around.s:0);out ids;"),
            format!("{s}rel(around.s:25);out ids;"),
            format!("{s}rel[route](around.s:60);out ids;"),
            format!("{s}nwr[highway](around.s:5);out ids;"),
            format!("{s}node(around.s:15)(48.845,2.345,48.85,2.35);out ids;"),
            format!("{s}node(around.s:20)(around:300,48.85,2.35);out ids;"),
            format!("{s}way[small](around.s:40);out ids;"),
            format!("{s}node(around.s:2000);out count;"),
            format!("{s}nwr[probe](around.s:100);out ids;"),
            format!("({s}node(466);way(1003);rel(3);)->.s;nwr(around.s:20);out ids;"),
            format!("{s}way(1010)->.t;node(around.s:20)(around.t:100);out ids;"),
            format!("{s}node(around.s:10)->.a;way[small](around.a:0);out ids;"),
        ];
        let mut loaded = 0;
        for q in &queries {
            let q = format!("{c}{q}");
            LAZY_MIN.set(Some(usize::MAX));
            let (want, _) = run_q(&db, &q, false);
            assert!(want.lines().count() > 0, "{q}");
            for (min, batch, off) in [
                (1, None, false),
                (1, None, true),
                (1, Some(7), false),
                (100, Some(40), true),
                (usize::MAX, None, true),
            ] {
                LAZY_MIN.set(Some(min));
                GEOM_BATCH.set(batch);
                LAZY_LOADED.set(0);
                let (got, _) = run_q(&db, &q, off);
                assert_eq!(
                    got, want,
                    "{q} (lazy from {min} ways, batch {batch:?}, candidates off: {off})"
                );
                assert!(min < 1000 || LAZY_LOADED.get() == 0, "{q}");
                // per source at most all ways once more than there are
                assert!(
                    LAZY_LOADED.get() <= 2 * 2 * 153,
                    "{q}: {} (batch {batch:?})",
                    LAZY_LOADED.get()
                );
                loaded += LAZY_LOADED.get();
            }
            GEOM_BATCH.set(None);
        }
        assert!(loaded > 1000, "{loaded}");
        // candidates in one corner of the grid: the ways near the nodes of
        // the tiles read for it, not all 152
        LAZY_MIN.set(Some(1));
        LAZY_LOADED.set(0);
        let out = output(
            &db,
            &format!("{c}{s}node(around.s:10)(48.84,2.34,48.8412,2.3412);out ids;"),
        );
        assert!(out.lines().count() > 5, "{out}");
        assert!(
            (1..=40).contains(&LAZY_LOADED.get()),
            "{}",
            LAZY_LOADED.get()
        );
        for filter in ["node(around.s:0)", "nwr[probe](around.s:100)"] {
            let want = output(
                &db,
                &format!("{c}(way[small];node(466);)->.s;{filter};out ids;"),
            );
            let got = output(&db, &format!("{c}rel(id:8,9)->.s;{filter};out ids;"));
            assert!(!want.is_empty(), "{filter}");
            assert_eq!(got, want, "{filter}");
        }
        LAZY_MIN.set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// More relations with the tag near a small region than the estimate of
    /// 50 members each allows: they answer while they and their members
    /// cost less than the nodes of the region, else the member path does.
    #[test]
    fn rel_around_many_candidates_use_member_path() {
        // nodes 466 (the centre) and 467 (147 m east), in one or two tiles
        let few: String = (0..40)
            .map(|k| relation(100 + k, &[("node", 466 + k % 2)], &[("route", "bus")]))
            .collect();
        // and the 900 nodes of the grid each
        let many: String = (0..40)
            .map(|k| {
                let mut members = vec![("node", 466 + k % 2)];
                members.extend((1..=900).map(|n| ("node", n)));
                relation(100 + k, &members, &[("route", "bus")])
            })
            .collect();
        for (name, rels, what) in [
            ("many-few", few, "answered"),
            ("many-members", many, "too_many_candidates"),
        ] {
            let (db, dir) = grid_db(name, &rels);
            let (out, did) = both_ways(
                &db,
                "[out:csv(::id;false)];relation[\"route\"=\"bus\"](around:50,48.85,2.35);out ids;",
            );
            assert_eq!(
                (did, CANDIDATES_FROM.get()),
                (Some(what), Some("tags")),
                "{name}"
            );
            assert_eq!(
                out.len(),
                if name == "many-few" { 20 } else { 40 },
                "{out:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A relation with more members than the region has nodes (a long
    /// route near a small circle), also in a set: the member path answers.
    #[test]
    fn rel_around_many_members_use_member_path() {
        let mut members: Vec<(&str, usize)> = (1..=900).map(|n| ("node", n)).collect();
        members.extend((0..30).map(|i| ("way", 1000 + i)));
        members.extend((0..30).map(|j| ("way", 2000 + j)));
        let (db, dir) = grid_db("members", &relation(1, &members, &[("route", "bus")]));
        let (out, did) = both_ways(
            &db,
            "[out:csv(::id;false)];relation[\"route\"=\"bus\"](around:30,48.85,2.35);out ids;",
        );
        assert_eq!(did, Some("too_many_members"));
        assert_eq!(out, vec!["1".to_string()]);
        // the same with the relation in a set
        let (out, did) = both_ways(
            &db,
            "[out:csv(::id;false)];relation[\"route\"=\"bus\"]->.r;rel.r(around:30,48.85,2.35);out ids;",
        );
        assert_eq!(
            (did, CANDIDATES_FROM.get()),
            (Some("too_many_members"), Some("sets"))
        );
        assert_eq!(out, vec!["1".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bbox clause over fewer tiles than an `around` region is the region
    /// read, also when the around rectangles have less area (a line with
    /// radius 0), with the answers of reading the around region; a cluster
    /// of points in fewer tiles than the bbox is read instead.
    #[test]
    fn around_with_bbox_reads_the_smaller_region() {
        let rels = [
            relation(1, &[("node", 3)], &[("waterway", "weir")]),
            relation(2, &[("way", 2002)], &[("waterway", "dam")]),
        ]
        .concat();
        let (db, dir) = grid_db("region", &rels);
        let c = "[out:csv(::type,::id;false)];";
        let cb = "[out:csv(::type,::id;false)][bbox:48.819,2.323,48.821,2.327];";
        // way 1000 runs along 48.82 from 2.32 to 2.378 (ten tiles); the
        // small bbox holds two of its nodes, the large one the whole grid
        let (small, large) = ("(48.819,2.323,48.821,2.327)", "(48.80,2.30,48.90,2.40)");
        // query, region read, the same query reading the around region first
        let cases = [
            (
                format!("{c}way(1000)->.w;nwr(around.w:0){small};out ids;"),
                "bbox",
                format!("way(1000)->.w;nwr(around.w:0)->.a;nwr.a{small};out ids;"),
            ),
            (
                format!("{c}way(1000)->.w;way(around.w:20){small};out ids;"),
                "bbox",
                format!("way(1000)->.w;way(around.w:20)->.a;way.a{small};out ids;"),
            ),
            (
                format!("{c}way(1000)->.w;way(around.w:0){large};out ids;"),
                "around",
                format!("way(1000)->.w;way(around.w:0)->.a;way.a{large};out ids;"),
            ),
            (
                format!("{c}node(466)->.p;way(around.p:10){large};out ids;"),
                "around",
                format!("node(466)->.p;way(around.p:10)->.a;way.a{large};out ids;"),
            ),
            (
                format!("{cb}way(1000)->.w;way(around.w:0);out ids;"),
                "bbox",
                format!("way(1000)->.w;way(around.w:0)->.a;way.a{small};out ids;"),
            ),
            // 400 nodes of the dense centre: rectangles over about 1600
            // tiles one by one, 9 together
            (
                format!("{c}node(48.849,2.349,48.851,2.351)->.p;way(around.p:200){large};out ids;"),
                "around",
                format!(
                    "node(48.849,2.349,48.851,2.351)->.p;way(around.p:200)->.a;way.a{large};out ids;"
                ),
            ),
        ];
        for (q, region, reference) in &cases {
            REGION.set(None);
            let out = output(&db, q);
            assert_eq!(REGION.get(), Some(*region), "{q}");
            assert_eq!(out, output(&db, &format!("{c}{reference}")), "{q}");
            assert!(!out.is_empty(), "{q}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With a bbox clause over fewer tiles than the `around` region, the
    /// candidate path starts from the bbox and gives the member path's
    /// answers; too many relations or members leave the query to the member
    /// path.
    #[test]
    fn rel_around_candidates_from_bbox() {
        // Way 1015 runs along 48.85 from 2.32 to 2.378, through the dense
        // centre; the bbox holds its nodes 453 and 454 (2.324, 2.326),
        // where ways 2002 and 2003 cross it.
        let rels = [
            relation(1, &[("way", 2002)], &[("waterway", "dam")]),
            relation(2, &[("node", 453)], &[("waterway", "weir")]),
            // on the line, outside the bbox
            relation(3, &[("node", 466)], &[("waterway", "dam")]),
            relation(4, &[("way", 1000), ("way", 2003)], &[("bridge", "yes")]),
            relation(5, &[("way", 3001)], &[("waterway", "dam")]),
            relation(6, &[("way", 2029)], &[("waterway", "dam")]),
            relation(7, &[("way", 2002), ("way", 1029)], &[("name", "X")]),
        ]
        .concat();
        let (db, dir) = grid_db("frombbox", &rels);
        let c = "[out:csv(::id;false)];way(1015)->.w;";
        let bbox = "(48.845,2.321,48.855,2.327)";
        // query, what the candidate path does, where it starts, ids
        type Case = (
            String,
            &'static str,
            Option<&'static str>,
            Option<&'static [&'static str]>,
        );
        let cases: Vec<Case> = vec![
            (
                format!("rel(around.w:0){bbox};out ids;"),
                "answered",
                Some("bbox"),
                Some(&["1", "2", "4", "7"]),
            ),
            (
                format!(
                    "rel(around.w:0){bbox}[~\"^(bridge|waterway)$\"~\"dam|weir|yes\"];out ids;"
                ),
                "answered",
                Some("bbox"),
                Some(&["1", "2", "4"]),
            ),
            (
                format!("rel(around.w:0){bbox}[waterway!=weir][!name];out ids;"),
                "answered",
                Some("bbox"),
                Some(&["1", "4"]),
            ),
            (
                format!("rel(around.w:50){bbox}[waterway=dam];out ids;"),
                "answered",
                Some("tags"),
                Some(&["1"]),
            ),
            (
                format!("rel(around.w:0)(around.w:30){bbox};out ids;"),
                "answered",
                Some("bbox"),
                Some(&["1", "2", "4", "7"]),
            ),
            (
                "[bbox:48.845,2.321,48.855,2.327];way(1015)->.w;rel(around.w:0);out ids;"
                    .to_string(),
                "answered",
                Some("bbox"),
                Some(&["1", "2", "4", "7"]),
            ),
            (
                format!("rel(around.w:0){bbox}[name=Y];out ids;"),
                "answered",
                Some("tags"),
                Some(&[]),
            ),
            // the bbox has more tiles than the line
            (
                "rel(around.w:0)(48.80,2.30,48.90,2.40);out ids;".to_string(),
                "answered",
                Some("cells"),
                Some(&["1", "2", "3", "4", "6", "7"]),
            ),
        ];
        for (q, what, from, ids) in &cases {
            let q = if q.starts_with('[') {
                format!("[out:csv(::id;false)]{q}")
            } else {
                format!("{c}{q}")
            };
            let (out, did) = both_ways(&db, &q);
            assert_eq!(did, Some(*what), "{q}");
            assert_eq!(CANDIDATES_FROM.get(), *from, "{q}");
            if let Some(ids) = ids {
                assert_eq!(
                    out,
                    ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    "{q}"
                );
            }
        }
        both_ways(&db, &format!("{c}rel(around.w:0){bbox};out geom;"));
        let _ = std::fs::remove_dir_all(&dir);
        // Fallbacks: more relations in the bbox than the line's nodes would
        // cost, and a relation with more members.
        let many: String = (0..2000)
            .map(|k| relation(100 + k, &[("node", 453 + k % 2)], &[]))
            .collect();
        let (db, dir) = grid_db("frombbox-many", &many);
        let (out, did) = both_ways(&db, &format!("{c}rel(around.w:0){bbox};out ids;"));
        assert_eq!(
            (did, CANDIDATES_FROM.get()),
            (Some("too_many_candidates"), Some("bbox"))
        );
        assert_eq!(out.len(), 2000);
        let _ = std::fs::remove_dir_all(&dir);
        let mut members: Vec<(&str, usize)> = (1..=900).map(|n| ("node", n)).collect();
        members.extend((100_000..120_000).map(|n| ("node", n)));
        members.extend((0..30).map(|j| ("way", 2000 + j)));
        let (db, dir) = grid_db("frombbox-members", &relation(1, &members, &[]));
        let (out, did) = both_ways(&db, &format!("{c}rel(around.w:0){bbox};out ids;"));
        assert_eq!(
            (did, CANDIDATES_FROM.get()),
            (Some("too_many_members"), Some("bbox"))
        );
        assert_eq!(out, vec!["1".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Relation geometry without the member ways far from every region
    /// gives the answers of the full geometry: ways near Orléans, 110 km
    /// from the grid, one across the antimeridian, missing ways and nodes.
    #[test]
    fn rel_geoms_near_match_full_geometry() {
        let m = "{m}";
        let mut nodes = String::new();
        for k in 0..10 {
            nodes += &format!(
                "<node id=\"{}\" lat=\"{:.3}\" lon=\"1.900\" {m}/>\n",
                200_001 + k,
                47.9 + k as f64 * 0.001
            );
        }
        nodes += &format!(
            "<node id=\"200011\" lat=\"10.0\" lon=\"179.999\" {m}/>\n<node id=\"200012\" lat=\"10.0\" lon=\"-179.999\" {m}/>\n"
        );
        nodes += &format!("<node id=\"200013\" lat=\"47.9\" lon=\"1.95\" {m}/>\n");
        // north of Paris; a way 200 degrees wide, taken across the
        // antimeridian; north of the antimeridian polygon below
        nodes += &format!(
            "<node id=\"200014\" lat=\"49.5\" lon=\"2.35\" {m}/>\n<node id=\"200015\" lat=\"10.0\" lon=\"-100.0\" {m}/>\n<node id=\"200016\" lat=\"10.0\" lon=\"100.0\" {m}/>\n<node id=\"200017\" lat=\"10.5\" lon=\"179.9\" {m}/>\n"
        );
        let way = |id: usize, nds: &[usize]| {
            format!(
                "<way id=\"{id}\" {m}>{}</way>\n",
                nds.iter()
                    .map(|n| format!("<nd ref=\"{n}\"/>"))
                    .collect::<String>()
            )
        };
        let ways = [
            way(4000, &[200_001, 200_002, 200_003, 200_004, 200_005]),
            way(4001, &[200_006, 200_007, 200_008, 200_009, 200_010]),
            way(4002, &[200_011, 200_012]),
            way(4003, &[200_015, 200_016]),
        ]
        .concat();
        let rels = [
            relation(21, &[("way", 1000), ("way", 4000)], &[("route", "bus")]),
            relation(22, &[("way", 4000), ("node", 200_013)], &[("route", "bus")]),
            relation(23, &[("way", 4002), ("way", 1015)], &[("route", "ferry")]),
            relation(24, &[("way", 4002)], &[("route", "ferry")]),
            relation(25, &[("way", 3001), ("way", 4001)], &[]),
            relation(26, &[("node", 466), ("way", 4001)], &[]),
            relation(27, &[("relation", 21), ("way", 4001)], &[]),
            relation(28, &[("way", 999_000), ("node", 1)], &[]),
            relation(29, &[("way", 4000), ("node", 200_014)], &[("route", "bus")]),
            relation(30, &[("way", 4003), ("node", 200_017)], &[]),
        ]
        .concat();
        let (db, dir) = osm_db("near-geoms", &grid_osm_with(&nodes, &ways, &rels));
        // polygons larger than rel_spatial_by_members takes: over Paris, and
        // across the antimeridian
        let big = "(poly:\"48.7 2.2 48.7 2.5 49.0 2.5 49.0 2.2\")";
        let anti = "(poly:\"9.8 179.8 9.8 -179.8 10.2 -179.8 10.2 179.8\")";
        let (paris, orleans) = ("(around:20000,48.85,2.35)", "(47.85,1.85,47.95,1.96)");
        // query, ids (None: not checked)
        let cases: &[(String, Option<&[&str]>)] = &[
            (
                format!("rel{paris};out ids;"),
                Some(&["21", "23", "26", "28"]),
            ),
            (format!("rel{paris}{orleans};out ids;"), Some(&["21", "26"])),
            (
                "rel(around:20000,47.9,1.9);out ids;".to_string(),
                Some(&["21", "22", "25", "26", "27", "29"]),
            ),
            (
                "rel(around:20000,47.9,1.9)(48.80,2.30,48.90,2.40);out ids;".to_string(),
                Some(&["21", "26"]),
            ),
            (
                "way(1000)->.w;rel(around.w:20000);out ids;".to_string(),
                Some(&["21", "23", "26", "28"]),
            ),
            (
                format!("rel(48.80,2.30,48.90,2.40){orleans};out ids;"),
                Some(&["21", "26"]),
            ),
            (
                "rel(around:20000,10.0,179.99);out ids;".to_string(),
                Some(&["23", "24"]),
            ),
            (format!("rel[route=bus]{paris};out geom;"), None),
            (format!("rel{paris};out center;"), None),
            (
                format!("[bbox:47.85,1.85,47.95,1.96];rel{paris};out bb;"),
                None,
            ),
            (
                format!("rel{big};out ids;"),
                Some(&["21", "23", "26", "28"]),
            ),
            (format!("rel{big}{orleans};out ids;"), Some(&["21", "26"])),
            (format!("rel{anti};out ids;"), Some(&["23", "24", "30"])),
            (format!("rel[route=bus]{big};out geom;"), None),
            (format!("nwr{big}[route];out center;"), None),
        ];
        let c = "[out:csv(::id;false)];";
        for (q, ids) in cases {
            let q = if ids.is_some() {
                format!("{c}{q}")
            } else {
                q.clone()
            };
            CANDIDATES.set(None);
            let reduced = output(&db, &q);
            assert_eq!(CANDIDATES.get(), None, "{q}");
            NEAR_GEOMS_OFF.set(true);
            let full = output(&db, &q);
            NEAR_GEOMS_OFF.set(false);
            assert_eq!(reduced, full, "{q}");
            if let Some(ids) = ids {
                assert_eq!(reduced.lines().collect::<Vec<_>>(), *ids, "{q}");
            }
        }
        // the way of relation 21 near Orleans is stored apart from the polygon
        output(&db, &format!("rel[route=bus]{big};out ids;"));
        assert_eq!(super::super::geom::NEAR_WAYS_READ.get(), 1);
        super::super::geom::NEAR_WAYS_READ.set(0);
        let out = output(
            &db,
            &format!("{c}rel[route=bus](48.7,2.2,49.0,2.5);out ids;"),
        );
        assert_eq!(out.lines().collect::<Vec<_>>(), ["21"]);
        assert_eq!(super::super::geom::NEAR_WAYS_READ.get(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The grid test of stored boxes never rejects a box that meets the
    /// rectangles of the source, and rejects boxes far from it.
    #[test]
    fn around_near_box_is_conservative() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let grow = |r: &Rect| Rect {
            y0: r.y0.saturating_sub(1),
            x0: r.x0.saturating_sub(1),
            y1: r.y1.saturating_add(1),
            x1: r.x1.saturating_add(1),
        };
        for (radius, spread, center_lon) in [
            (50.0, 0.05, 7.0),
            (0.0, 0.01, 7.0),
            (2000.0, 0.5, 7.0),
            (300.0, 0.2, 179.9),
        ] {
            let lon = |r: f64| {
                let v: f64 = center_lon + (r - 0.5) * spread;
                if v > 180.0 { v - 360.0 } else { v }
            };
            let mut src = AroundSource::default();
            for _ in 0..60 {
                src.points.push((50.0 + (rnd() - 0.5) * spread, lon(rnd())));
            }
            for _ in 0..40 {
                let a = (50.0 + (rnd() - 0.5) * spread, lon(rnd()));
                let b = (a.0 + (rnd() - 0.5) * spread * 0.3, lon(rnd()));
                src.segments
                    .push(crate::geo::Segment::new(a.0, a.1, b.0, b.1));
            }
            src.prepare(radius);
            let rects = src.bbox_rects(radius);
            let (mut met, mut rejected) = (0, 0);
            for k in 0..4000 {
                let size = spread * [0.0, 0.001, 0.01, 0.3][k % 4];
                let p = Pt::from_ll(50.0 + (rnd() - 0.5) * spread * 1.5, lon(rnd()));
                let q = Pt::from_ll(
                    (p.lat() + rnd() * size).min(89.0),
                    lon(rnd()).clamp(p.lon(), p.lon() + size),
                );
                let b = Rect {
                    y0: p.y.min(q.y),
                    x0: p.x.min(q.x),
                    y1: p.y.max(q.y),
                    x1: p.x.max(q.x),
                };
                if b.may_cross() {
                    continue;
                }
                let linear = rects.iter().any(|r| grow(r).intersects(&b));
                let near = src.near_box(&rects, &b);
                assert!(near || !linear, "{b:?} radius {radius}");
                met += linear as usize;
                rejected += !near as usize;
            }
            assert!(
                met > 0 && rejected > 0,
                "radius {radius}: {met} met, {rejected} rejected"
            );
        }
    }

    /// The grid index must give the same answers as testing every item.
    #[test]
    fn around_index_matches_linear_scan() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        for (radius, spread, center_lon) in [
            (50.0, 0.05, 7.0),
            (2000.0, 0.5, 7.0),
            (0.0, 0.01, 7.0),
            (300.0, 0.2, 179.9),
            (5000.0, 2.0, 0.0),
        ] {
            let lon = |r: f64| {
                let v: f64 = center_lon + (r - 0.5) * spread;
                if v > 180.0 { v - 360.0 } else { v }
            };
            let mut src = AroundSource::default();
            for _ in 0..60 {
                src.points.push((50.0 + (rnd() - 0.5) * spread, lon(rnd())));
            }
            for _ in 0..40 {
                let a = (50.0 + (rnd() - 0.5) * spread, lon(rnd()));
                let b = (a.0 + (rnd() - 0.5) * spread * 0.3, lon(rnd()));
                src.segments
                    .push(crate::geo::Segment::new(a.0, a.1, b.0, b.1));
            }
            let mut plain = AroundSource::default();
            plain.points = src.points.clone();
            plain.segments = src.segments.clone();
            src.prepare(radius);
            assert!(src.index.is_some());
            let mut hits = 0;
            for _ in 0..400 {
                let p = Pt::from_ll(50.0 + (rnd() - 0.5) * spread * 1.2, lon(rnd()));
                let q = Pt::from_ll(50.0 + (rnd() - 0.5) * spread * 1.2, lon(rnd()));
                for g in [EGeom::Point(p), EGeom::Line(vec![Some(p), Some(q)])] {
                    let a = around_match(&plain, &g, radius);
                    assert_eq!(a, around_match(&src, &g, radius));
                    hits += a as usize;
                }
            }
            assert!(hits > 0);
        }
    }

    /// A long segment is covered in pieces (`segment_spans`): every point
    /// and line the test passes lies in the rectangles and in the cells of
    /// the index, the index answers as the scan of all items, and a
    /// diagonal takes a fraction of the area of its one box.
    #[test]
    fn around_long_segments_are_covered_in_pieces() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let grow = |r: &Rect| Rect {
            y0: r.y0.saturating_sub(1),
            x0: r.x0.saturating_sub(1),
            y1: r.y1.saturating_add(1),
            x1: r.x1.saturating_add(1),
        };
        let area = |rs: &[Rect]| -> f64 {
            rs.iter()
                .map(|r| (r.y1 - r.y0) as f64 * (r.x1 - r.x0) as f64)
                .sum()
        };
        // radius, ends, whether the cover is cut
        let cases: &[(f64, (f64, f64), (f64, f64), bool)] = &[
            (25.0, (51.17571, 7.21023), (51.24529, 6.40653), true),
            (10_000.0, (48.5, 2.5), (46.0, 7.7), true),
            (0.0, (47.0, 8.0), (47.3, 8.4), true),
            (5000.0, (60.0, 10.0), (70.0, 40.0), true),
            (300.0, (-30.0, -60.0), (-35.0, -50.0), true),
            (300.0, (10.0, 170.0), (12.0, 179.5), true),
            // along a meridian, along a parallel, short, across the antimeridian, near a pole
            (300.0, (10.0, 20.0), (12.0, 20.001), false),
            (300.0, (10.0, 20.0), (10.001, 22.0), false),
            (300.0, (10.0, 20.0), (10.004, 20.004), false),
            (300.0, (10.0, 179.0), (12.0, -179.0), false),
            (300.0, (86.0, 20.0), (88.0, 60.0), false),
        ];
        for &(radius, a, b, cut) in cases {
            let mut src = AroundSource::default();
            src.add_line(&[a, b]);
            let rects = src.bbox_rects(radius).into_owned();
            assert_eq!(rects.len() > 2, cut, "{a:?} {b:?}");
            if cut {
                let one = Rect {
                    y0: rects.iter().map(|r| r.y0).min().unwrap(),
                    x0: rects.iter().map(|r| r.x0).min().unwrap(),
                    y1: rects.iter().map(|r| r.y1).max().unwrap(),
                    x1: rects.iter().map(|r| r.x1).max().unwrap(),
                };
                assert!(
                    area(&rects) < area(&[one]) / 3.0,
                    "{a:?} {b:?}: {} pieces",
                    rects.len()
                );
            }
            // 39 more segments, so that the index is built
            let mut many = AroundSource::default();
            many.add_line(&[a, b]);
            for _ in 0..39 {
                let c = (a.0 + (rnd() - 0.5) * 2.0, a.1 + (rnd() - 0.5) * 0.5);
                many.add_line(&[c, (c.0 + (rnd() - 0.5) * 2.0, c.1 + (rnd() - 0.5) * 2.0)]);
            }
            let mut plain = AroundSource::default();
            plain.segments = many.segments.clone();
            many.prepare(radius);
            assert!(many.index.is_some());
            let many_rects = many.bbox_rects(radius);
            let deg = radius * 360.0 / 40_000_000.0;
            let mut hits = 0;
            for k in 0..3000 {
                // near the arc: within 1.5 radii of a point between the ends, and past the ends
                let t = rnd() * 1.02 - 0.01;
                let off = if k % 3 == 0 { 1.5 } else { 1.05 };
                // a point of the arc
                let (ca, cb) = (
                    crate::geo::cartesian(a.0, a.1),
                    crate::geo::cartesian(b.0, b.1),
                );
                let v = ca.scale(1.0 - t).add(&cb.scale(t));
                let v = v.scale(1.0 / v.dot(&v).sqrt());
                let (alat, alon) = (v.0.asin().to_degrees(), v.1.atan2(v.2).to_degrees());
                let lat =
                    alat + (rnd() - 0.5) * 2.0 * off * deg + (rnd() - 0.5) * 0.02 * (k % 2) as f64;
                let lon = alon + (rnd() - 0.5) * 2.0 * off * deg / lat.to_radians().cos();
                let p = Pt::from_ll(
                    lat.clamp(-89.9, 89.9),
                    if lon > 180.0 {
                        lon - 360.0
                    } else if lon < -180.0 {
                        lon + 360.0
                    } else {
                        lon
                    },
                );
                let q = Pt::from_ll(
                    (p.lat() + (rnd() - 0.5) * 0.01).clamp(-89.9, 89.9),
                    (p.lon() + (rnd() - 0.5) * 0.01).clamp(-180.0, 180.0),
                );
                for g in [EGeom::Point(p), EGeom::Line(vec![Some(p), Some(q)])] {
                    let hit = around_match(&src, &g, radius);
                    let mut bx = Rect::point(p);
                    if matches!(g, EGeom::Line(_)) {
                        bx.extend(q);
                    }
                    let bx = bx.arc_box();
                    if hit {
                        assert!(
                            rects.iter().any(|r| grow(r).intersects(&bx)),
                            "{g:?} outside the cover of {a:?} {b:?}"
                        );
                        assert!(
                            many.near_box(&many_rects, &bx),
                            "{g:?} outside the cells of {a:?} {b:?}"
                        );
                    }
                    assert_eq!(
                        around_match(&plain, &g, radius),
                        around_match(&many, &g, radius),
                        "{g:?} {a:?} {b:?}"
                    );
                    hits += hit as usize;
                }
            }
            assert!(hits > 100, "{a:?} {b:?}: {hits}");
        }
    }

    /// The vertices of a line are tested once, with the segment that ends
    /// there: the answers are those of segments tested at both ends, with
    /// and without the index.
    #[test]
    fn around_line_vertices_are_tested_once() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        for (radius, step, n) in [
            (30.0, 0.002, 80),
            (0.0, 0.002, 80),
            (500.0, 0.02, 80),
            (30.0, 0.002, 6),
            (2000.0, 0.3, 40),
        ] {
            // two lines of n vertices each, and a node
            let mut line = AroundSource::default();
            let mut both_ends = AroundSource::default();
            for l in 0..2 {
                let mut p = (47.0 + l as f64 * step, 8.0);
                let mut pts = vec![p];
                for _ in 1..n {
                    p = (p.0 + (rnd() - 0.5) * step, p.1 + rnd() * step);
                    pts.push(p);
                }
                line.add_line(&pts);
                for w in pts.windows(2) {
                    both_ends
                        .segments
                        .push(crate::geo::Segment::new(w[0].0, w[0].1, w[1].0, w[1].1));
                }
            }
            line.points.push((47.0, 8.0 + step));
            both_ends.points.push((47.0, 8.0 + step));
            assert_eq!(line.segments.len(), 2 * (n - 1));
            assert!(
                line.first_end(0)
                    && !line.first_end(1)
                    && line.first_end(n - 1)
                    && !line.first_end(n)
            );
            let mut indexed = AroundSource::default();
            indexed.points = line.points.clone();
            for l in 0..2 {
                let pts: Vec<(f64, f64)> = std::iter::once(line.segments[l * (n - 1)].a)
                    .chain(
                        line.segments[l * (n - 1)..(l + 1) * (n - 1)]
                            .iter()
                            .map(|s| s.b),
                    )
                    .collect();
                indexed.add_line(&pts);
            }
            indexed.prepare(radius);
            assert_eq!(indexed.index.is_some(), n > 20);
            let deg = radius * 360.0 / 40_000_000.0;
            let mut hits = 0;
            for k in 0..6000 {
                // near a vertex (also exactly on it), and anywhere near the lines
                let v = line.segments[(rnd() * line.segments.len() as f64) as usize];
                let v = if k % 2 == 0 { v.a } else { v.b };
                let p = match k % 3 {
                    0 => Pt::from_ll(
                        v.0 + (rnd() - 0.5) * 2.2 * deg,
                        v.1 + (rnd() - 0.5) * 3.2 * deg,
                    ),
                    1 => Pt::from_ll(v.0, v.1),
                    _ => Pt::from_ll(
                        47.0 + (rnd() - 0.5) * step * 4.0,
                        8.0 + rnd() * step * n as f64 * 0.5,
                    ),
                };
                let q = Pt::from_ll(
                    p.lat() + (rnd() - 0.5) * step * 0.2,
                    p.lon() + (rnd() - 0.5) * step * 0.2,
                );
                for g in [
                    EGeom::Point(p),
                    EGeom::Line(vec![Some(p), Some(q)]),
                    EGeom::Line(vec![Some(q), Some(Pt::from_ll(q.lat() + deg, q.lon()))]),
                ] {
                    let want = around_match(&both_ends, &g, radius);
                    assert_eq!(
                        around_match(&line, &g, radius),
                        want,
                        "{g:?} radius {radius}"
                    );
                    assert_eq!(
                        around_match(&indexed, &g, radius),
                        want,
                        "{g:?} radius {radius} (index)"
                    );
                    hits += want as usize;
                }
            }
            assert!(hits > 500 && hits < 17_500, "radius {radius}: {hits}");
        }
    }

    /// The bounds that spare the distance of two points (their latitudes,
    /// the meridian of one) never change the answer of the distance
    /// itself: points at the radius and close to it on both sides, in all
    /// directions, for radii from under a metre to a quarter of the globe,
    /// up to high latitudes and across the antimeridian.
    #[test]
    fn around_point_bounds_keep_the_answers() {
        use crate::geo::great_circle_dist;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let exact = |c: (f64, f64), p: Pt, r: f64| {
            (r > 0.0 && great_circle_dist(c.0, c.1, p.lat(), p.lon()) <= r)
                || ((c.0 - p.lat()).abs() < 1e-7 && (c.1 - p.lon()).abs() < 1e-7)
        };
        let (mut inside, mut outside) = (0, 0);
        for radius in [
            0.0f64,
            0.3,
            1.0,
            1.5,
            25.0,
            300.0,
            3000.0,
            50_000.0,
            666_888.0,
            3_000_000.0,
            9_000_000.0,
            12_000_000.0,
        ] {
            for (lat, lon) in [
                (0.0, 0.0),
                (47.0, 8.0),
                (-33.0, 151.0),
                (10.0, 179.9999),
                (84.0, -30.0),
                (-89.0, 100.0),
                (63.5, -179.99),
            ] {
                let mut src = AroundSource::default();
                src.points.push((lat, lon));
                // a segment far away, so that the segment tests run too
                src.add_line(&[
                    (-lat * 0.5 + 1.0, lon * 0.5 + 2.0),
                    (-lat * 0.5 + 1.001, lon * 0.5 + 2.001),
                ]);
                let deg = radius * 360.0 / 40_000_000.0;
                for k in 0..4000 {
                    // around the radius: far, near, and within the rounding of the coordinates
                    let f = match k % 4 {
                        0 => rnd() * 2.0,
                        1 => 1.0 + (rnd() - 0.5) * 1e-3,
                        2 => 1.0 + (rnd() - 0.5) * 1e-6,
                        _ => 1.0 + (rnd() - 0.5) * 4e-7 / deg.max(1e-7),
                    };
                    let dir = rnd() * std::f64::consts::TAU;
                    let plat = (lat + dir.sin() * deg * f).clamp(-90.0, 90.0);
                    let scale = plat.to_radians().cos().max(1e-6);
                    let mut plon = lon + dir.cos() * deg * f / scale;
                    while plon > 180.0 {
                        plon -= 360.0;
                    }
                    while plon < -180.0 {
                        plon += 360.0;
                    }
                    let p = Pt::from_ll(plat, plon);
                    let want = exact((lat, lon), p, radius)
                        || exact(src.segments[0].a, p, radius)
                        || exact(src.segments[0].b, p, radius);
                    let far = great_circle_dist(
                        src.segments[0].a.0,
                        src.segments[0].a.1,
                        p.lat(),
                        p.lon(),
                    ) > radius + 1000.0;
                    if far {
                        assert_eq!(
                            around_match(&src, &EGeom::Point(p), radius),
                            want,
                            "radius {radius} at {lat} {lon}: {} {}",
                            p.lat(),
                            p.lon()
                        );
                        inside += want as usize;
                        outside += !want as usize;
                    }
                }
            }
        }
        assert!(inside > 20_000 && outside > 20_000, "{inside} {outside}");
    }

    /// The cost of an `around` cover: that of its distinct tiles and its
    /// rectangles while it is small, with the segments counted twice; the
    /// sum of the rectangles, unsorted, from 2^20 tiles on.
    #[test]
    fn around_cost_of_small_and_large_covers() {
        let line = |n: usize| {
            let mut src = AroundSource::default();
            let pts: Vec<(f64, f64)> = (0..=n)
                .map(|k| (47.0 + k as f64 * 0.0002, 8.0 + (k % 7) as f64 * 0.0001))
                .collect();
            src.add_line(&pts);
            src.prepare(1000.0);
            src
        };
        // 1000 segments along 20 km: a few hundred distinct tiles
        let small = line(1000);
        let rects = small.bbox_rects(1000.0);
        let cost = around_cost(&small, &rects);
        assert_eq!(cost, region_cost(&rects) + 1000 / 16);
        assert!(cost < 2000, "{cost}");
        // 40,000 segments of 20 tiles each: under 2^20 tiles, over it counted
        // twice, where the distinct tiles are a few thousand
        let large = line(40_000);
        let rects = large.bbox_rects(1000.0);
        let cost = around_cost(&large, &rects);
        assert!(
            cost > 1 << 20 && region_cost(&rects) < 100_000,
            "{cost} {}",
            region_cost(&rects)
        );
        // 60,000: `region_cost` does not sort them either
        let large = line(60_000);
        let rects = large.bbox_rects(1000.0);
        assert_eq!(around_cost(&large, &rects), 2 * region_cost(&rects));
        // nodes count once
        let mut nodes = AroundSource::default();
        nodes.points = (0..1000).map(|k| (47.0 + k as f64 * 0.001, 8.0)).collect();
        nodes.prepare(100.0);
        let rects = nodes.bbox_rects(100.0);
        assert_eq!(around_cost(&nodes, &rects), region_cost(&rects));
    }

    /// Tagged nodes in the dense centre of the grid (ids from 200,001; 20
    /// rows of 20, 0.0002 degrees apart), ways along the rows (ids from
    /// 4000), and 20,000 nodes with a note far away, so that the centre
    /// holds few of the chunks.
    fn tagged_grid(name: &str) -> (crate::store::Db, std::path::PathBuf) {
        tagged_grid_with(name, "", "")
    }

    fn tagged_grid_with(
        name: &str,
        more: &str,
        rels: &str,
    ) -> (crate::store::Db, std::path::PathBuf) {
        let m = "{m}";
        let mut nodes = String::new();
        for k in 0..20_000 {
            nodes += &format!(
                "<node id=\"{}\" lat=\"{:.4}\" lon=\"{:.4}\" {m}><tag k=\"note\" v=\"far away from the grid, number {k}\"/><tag k=\"far\" v=\"yes\"/></node>\n",
                300_000 + k,
                10.0 + (k / 200) as f64 * 0.01,
                10.0 + (k % 200) as f64 * 0.01
            );
        }
        for k in 0..400 {
            let place = match k % 40 {
                7 => "<tag k=\"place\" v=\"town\"/>",
                8 => "<tag k=\"place\" v=\"townland\"/>",
                9 => "<tag k=\"place\" v=\"village\"/>",
                _ => "",
            };
            let (lat, lon) = (
                48.84805 + (k / 20) as f64 * 0.0002,
                2.34805 + (k % 20) as f64 * 0.0002,
            );
            nodes += &format!(
                "<node id=\"{}\" lat=\"{lat:.5}\" lon=\"{lon:.5}\" {m}><tag k=\"name\" v=\"{}{k}\"/>{place}</node>\n",
                200_001 + k,
                ["Alpha", "alpha", "Beta", "Gamma"][k % 4]
            );
        }
        let mut ways = String::new();
        for i in 0..20 {
            let nds: String = (0..20)
                .map(|j| format!("<nd ref=\"{}\"/>", 200_001 + i * 20 + j))
                .collect();
            ways += &format!(
                "<way id=\"{}\" {m}>{nds}<tag k=\"highway\" v=\"{}\"/><tag k=\"name\" v=\"Way {i}\"/></way>\n",
                4000 + i,
                ["primary", "secondary", "service"][i % 3]
            );
        }
        osm_db(name, &grid_osm_with(&nodes, &(ways + more), rels))
    }

    /// Comparisons of `lat()` and `lon()` of a node with a literal give
    /// what the same comparison of the strings gives (`Evaluator::cmp_fast`;
    /// `lat()+""` is the same string on the general path).
    #[test]
    fn coordinate_comparisons_as_numbers_equal_the_strings() {
        let (db, dir) = grid_db("cmp-fast", "");
        let mut entries = Vec::new();
        for lit in [
            "48.85",
            "48.8500000",
            "48.850",
            "48.8499999",
            "2.35",
            "2.3500001",
            "48",
            "\"\"",
            "\"abc\"",
            "\" 48.85\"",
            "\"48.85 \"",
            "\"0x30\"",
            "\"4.885e1\"",
            "\"nan\"",
            "\"inf\"",
            "-0",
        ] {
            for op in ["<", "<=", ">", ">=", "==", "!="] {
                for f in ["lat()", "lon()"] {
                    let k = entries.len();
                    entries.push(format!("a{k}=({f}{op}{lit}?1:0),b{k}=(({f}+\"\"){op}{lit}?1:0),c{k}={lit}{op}{f},d{k}={lit}{op}({f}+\"\")"));
                }
            }
        }
        let n = entries.len();
        let cols: Vec<String> = (0..n)
            .flat_map(|k| {
                [
                    format!("a{k}"),
                    format!("b{k}"),
                    format!("c{k}"),
                    format!("d{k}"),
                ]
            })
            .collect();
        let q = format!(
            "[out:csv({};false)];node(48.846,2.346,48.854,2.354);convert r {};out;",
            cols.join(","),
            entries.join(",")
        );
        let out = output(&db, &q);
        assert!(out.lines().count() > 20, "{out}");
        let (mut ones, mut zeros) = (0, 0);
        for line in out.lines() {
            let v: Vec<&str> = line.split('\t').collect();
            assert_eq!(v.len(), 4 * n);
            for k in 0..n {
                assert_eq!(v[4 * k], v[4 * k + 1], "{} in {line}", entries[k]);
                assert_eq!(v[4 * k + 2], v[4 * k + 3], "{} in {line}", entries[k]);
                ones += (v[4 * k] == "1") as usize;
                zeros += (v[4 * k] == "0") as usize;
            }
        }
        assert!(ones > 100 && zeros > 100);
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// rv-scan: tag filters give the answers of filtering a set in memory
    /// on every path: region scans with key and value tests of the chunk
    /// (`in_ranges_tagged`, and with `RANGES_PLAIN`), the tag index on one
    /// and on several threads (`FirstPairs`), for keys and values with
    /// non-ASCII letters, empty keys and values, keys inside longer keys,
    /// long (truncated) values, regexes that match the empty string, `,i`.
    #[test]
    #[ignore = "randomized, about 5 s: cargo test --release --lib rv_tag_filters_on_all_paths -- --ignored"]
    fn rv_tag_filters_on_all_paths() {
        use crate::exec::fetch::PAR_SCAN_VALUES;
        let mut x = 0x5151_2468_ace0_1357u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n.max(1)
        };
        let long1 = "x".repeat(250);
        let long2 = format!("{}Zürich", "y".repeat(201));
        let keys = [
            "name",
            "name:en",
            "Name",
            "NAME",
            "highway",
            "high",
            "addr:street",
            "k",
            "",
            "ü",
            "Ü",
            "straße",
            "STRASSE",
            "a.b",
            "a+b",
            "x y",
            "ключ",
            "name_old",
            "e\\f",
            "q\"t",
        ];
        let vals = [
            "",
            "a",
            "ab",
            "Zürich",
            "zürich",
            "ZÜRICH",
            "Main Street",
            "main street",
            "MAIN",
            "Straße",
            "STRASSE",
            "İstanbul",
            "istanbul",
            "ıi",
            "Kelvin",
            "\u{212a}elvin",
            "ſea",
            "Sea",
            "улица",
            "УЛИЦА",
            "日本",
            "🙂",
            long1.as_str(),
            long2.as_str(),
            "a\u{301}",
            "ǅ",
            "ǆ",
            "Ǆ",
            "1",
            "12",
            "a.b",
            "a*b",
            "line\nbreak",
            "e\\f",
            "q\"t",
            "primary",
            "secondary",
        ];
        let res = [
            "^Zür",
            "zürich",
            "ZÜRICH",
            "^$",
            ".",
            "^.$",
            "^..?$",
            "a",
            "ab",
            "^a",
            "b$",
            "Sea",
            "sea",
            "kelvin",
            "^K",
            "straße",
            "STRASSE",
            "ss",
            "улица",
            "^У",
            "日",
            "🙂",
            "x{3}",
            "^x+$",
            "(Main|Sea)",
            "[Mm]ain",
            "Mai?n",
            ".*",
            "a*",
            "^(a|ab)$",
            "[[:alpha:]]+",
            "[[:upper:]]",
            "\\.",
            "a\\*b",
            "İ",
            "ı",
            "i",
            "I",
            "ǅ",
            "ǆ",
            "\u{301}",
            "line.break",
            "e\\\\f",
            "q\"t",
            "Zürich$",
            "^y+Z",
            "rich",
            "^prim",
            "ary$",
            "^ZÜR",
            "ICH$",
        ];
        let kres = [
            "^name", "name:", ":en$", "^.ame$", "^NAME$", "^$", "high", "^high$", "^k$", "^ü$",
            "e\\\\f", ".", "^STR", "straße", "^a.b$", "^a\\+b$", "x y", "ключ", "q\"t", "^n",
            "AME",
        ];
        let xml = |s: &str| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\n', "&#10;")
        };
        let ql = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let tags = |next: &mut dyn FnMut(u64) -> u64| -> String {
            let mut t = String::new();
            let mut used = Vec::new();
            for _ in 0..next(5) {
                let k = keys[next(keys.len() as u64) as usize];
                if used.contains(&k) {
                    continue;
                }
                used.push(k);
                t += &format!(
                    "<tag k=\"{}\" v=\"{}\"/>",
                    xml(k),
                    xml(vals[next(vals.len() as u64) as usize])
                );
            }
            t
        };
        let mut nodes = String::new();
        let n = 15_000u64;
        for i in 0..n {
            let (lat, lon) = (
                46.0 + next(400_000) as f64 * 1e-6,
                7.0 + next(400_000) as f64 * 1e-6,
            );
            let t = if next(2) == 0 {
                tags(&mut next)
            } else {
                String::new()
            };
            nodes += &format!(
                "<node id=\"{}\" lat=\"{lat:.6}\" lon=\"{lon:.6}\" {{m}}>{t}</node>\n",
                300_000 + i
            );
        }
        let mut ways = String::new();
        for w in 0..2500u64 {
            let first = next(n);
            let nds: String = (0..2 + next(3))
                .map(|k| {
                    format!(
                        "<nd ref=\"{}\"/>",
                        300_000
                            + if next(8) == 0 {
                                next(n)
                            } else {
                                (first + k) % n
                            }
                    )
                })
                .collect();
            ways += &format!(
                "<way id=\"{}\" {{m}}>{nds}{}</way>\n",
                10_000 + w,
                tags(&mut next)
            );
        }
        let mut rels = String::new();
        for r in 0..300u64 {
            let mem: String = (0..1 + next(3))
                .map(|_| {
                    if next(2) == 0 {
                        format!(
                            "<member type=\"node\" ref=\"{}\" role=\"\"/>",
                            300_000 + next(n)
                        )
                    } else {
                        format!(
                            "<member type=\"way\" ref=\"{}\" role=\"\"/>",
                            10_000 + next(2500)
                        )
                    }
                })
                .collect();
            rels += &format!(
                "<relation id=\"{}\" {{m}}>{mem}{}</relation>\n",
                20_000 + r,
                tags(&mut next)
            );
        }
        let (db, dir) = osm_db("rv-tags", &grid_osm_with(&nodes, &ways, &rels));
        let run = |q: &str| -> Option<String> {
            let opts = crate::exec::RunOptions {
                cli: true,
                ..Default::default()
            };
            match crate::exec::run(&db, q, Vec::new(), &opts) {
                Ok(p) => Some(String::from_utf8(p.w).unwrap()),
                Err((Some(p), _)) => Some(String::from_utf8(p.w).unwrap()),
                Err((None, _)) => None,
            }
        };
        let c = "[out:csv(::type,::id;false)];";
        let (mut compared, mut nonempty, mut skipped) = (0, 0, 0);
        for round in 0..700 {
            let mut f = String::new();
            let mut positive = false;
            for _ in 0..1 + next(3) {
                let k = ql(keys[next(keys.len() as u64) as usize]);
                let v = (0..1 + next(4))
                    .map(|_| format!("\"{}\"", ql(vals[next(vals.len() as u64) as usize])))
                    .collect::<Vec<_>>()
                    .join("|");
                let re = ql(res[next(res.len() as u64) as usize]);
                let ci = if next(2) == 0 { ",i" } else { "" };
                f += &match next(10) {
                    0 => {
                        positive = true;
                        format!("[\"{k}\"]")
                    }
                    1 => format!("[!\"{k}\"]"),
                    2 => {
                        positive = true;
                        format!("[\"{k}\"={v}]")
                    }
                    3 => format!("[\"{k}\"!={v}]"),
                    4 | 5 => {
                        positive = true;
                        format!("[\"{k}\"~\"{re}\"{ci}]")
                    }
                    6 => format!("[\"{k}\"!~\"{re}\"{ci}]"),
                    7 => format!("[!~\"{}\"]", ql(kres[next(kres.len() as u64) as usize])),
                    _ => {
                        positive = true;
                        format!(
                            "[~\"{}\"~\"{re}\"{ci}]",
                            ql(kres[next(kres.len() as u64) as usize])
                        )
                    }
                };
            }
            let ty = ["node", "way", "rel", "nwr"][next(4) as usize];
            let (s, w) = (46.0 + next(37) as f64 * 0.01, 7.0 + next(37) as f64 * 0.01);
            let size = [0.03, 0.15, 0.5][next(3) as usize];
            let bbox = format!("({s:.2},{w:.2},{:.2},{:.2})", s + size, w + size);
            PAR_SCAN_VALUES.set(if round % 3 == 0 { Some(2) } else { None });
            FUSE_OFF.set(true);
            let reference = run(&format!("{c}{ty}{bbox}->.s;{ty}.s{f};out;"));
            FUSE_OFF.set(false);
            let Some(reference) = reference else {
                skipped += 1;
                continue;
            };
            let q = format!("{c}{ty}{f}{bbox};out;");
            let tagged = run(&q).unwrap();
            RANGES_PLAIN.set(true);
            let plain = run(&q).unwrap();
            RANGES_PLAIN.set(false);
            assert_eq!(plain, reference, "round {round}: {q} (plain)");
            assert_eq!(tagged, reference, "round {round}: {q}");
            compared += 1;
            nonempty += !reference.is_empty() as usize;
            if positive {
                FUSE_OFF.set(true);
                let reference = run(&format!(
                    "{c}({ty}(-90,-180,90,180);way(3001);)->.s;{ty}.s{f};out;"
                ))
                .unwrap();
                FUSE_OFF.set(false);
                let q = format!("{c}{ty}{f};out;");
                let global = run(&q).unwrap();
                if !global.contains("Filters too weak") {
                    assert_eq!(global, reference, "round {round}: {q}");
                    compared += 1;
                }
            }
        }
        PAR_SCAN_VALUES.set(None);
        assert!(
            compared > 700 && nonempty > 150 && skipped < 100,
            "{compared} compared, {nonempty} not empty, {skipped} skipped"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A region scan that tests the tags before it decodes an element gives
    /// the answers of decoding every element first.
    #[test]
    fn region_scan_tests_tags_first() {
        let rels = [
            relation(
                1,
                &[("way", 4001), ("node", 200_010)],
                &[("type", "route"), ("route", "bus"), ("name", "Line 1")],
            ),
            relation(2, &[("way", 4002)], &[("type", "route"), ("route", "tram")]),
            relation(
                3,
                &[("node", 200_020)],
                &[("type", "site"), ("name", "Beta site")],
            ),
        ]
        .concat();
        let m = "{m}";
        let mut nodes = String::new();
        for k in 0..400 {
            let place = if k % 40 == 7 {
                "<tag k=\"place\" v=\"town\"/>"
            } else {
                ""
            };
            let (lat, lon) = (
                48.84805 + (k / 20) as f64 * 0.0002,
                2.34805 + (k % 20) as f64 * 0.0002,
            );
            nodes += &format!(
                "<node id=\"{}\" lat=\"{lat:.5}\" lon=\"{lon:.5}\" {m}><tag k=\"name\" v=\"{}{k}\"/>{place}</node>\n",
                200_001 + k,
                ["Alpha", "alpha", "Beta", "Gamma"][k % 4]
            );
        }
        let mut ways = String::new();
        for i in 0..20 {
            let nds: String = (0..20)
                .map(|j| format!("<nd ref=\"{}\"/>", 200_001 + i * 20 + j))
                .collect();
            ways += &format!(
                "<way id=\"{}\" {m}>{nds}<tag k=\"highway\" v=\"{}\"/><tag k=\"name\" v=\"Way {i}\"/></way>\n",
                4000 + i,
                ["primary", "secondary", "service"][i % 3]
            );
        }
        let (db, dir) = osm_db("scan-tags", &grid_osm_with(&nodes, &ways, &rels));
        let c = "[out:csv(::type,::id,name;false)];";
        let bbox = "(48.84,2.34,48.86,2.36)";
        for (q, n) in [
            (format!("nwr[name]{bbox};out;"), 422),
            (format!("nwr[name][name~\"^alpha\",i]{bbox};out;"), 200),
            (format!("nwr[name~\"Way 1|Beta\"]{bbox};out;"), 112),
            (format!("node[place]{bbox};out;"), 10),
            (format!("node[!place][name~\"7$\"]{bbox};out;"), 30),
            (
                format!("way[highway][highway!=\"residential\"]{bbox};out;"),
                20,
            ),
            (
                format!("way[highway~\"^(primary|service)$\"][name]{bbox};out;"),
                13,
            ),
            (format!("way[highway!~\"res\"]{bbox};out;"), 20),
            (format!("way[~\"^high\"~\"^sec\"]{bbox};out;"), 7),
            (format!("rel[route]{bbox};out;"), 2),
            (format!("rel[type][!route]{bbox};out;"), 1),
            (format!("nwr[name][nosuchkey]{bbox};out;"), 0),
            (format!("nwr[name~\"nosuchvalue\"]{bbox};out;"), 0),
            (
                "node[name](around:30,48.85,2.35);out;".to_string(),
                usize::MAX,
            ),
        ] {
            RANGES_PLAIN.set(true);
            let plain = output(&db, &format!("{c}{q}"));
            RANGES_PLAIN.set(false);
            let tagged = output(&db, &format!("{c}{q}"));
            assert_eq!(tagged, plain, "{q}");
            assert!(
                tagged.lines().count() == n || (n == usize::MAX && tagged.lines().count() > 0),
                "{q}: {}",
                tagged.lines().count()
            );
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Statements that follow each other with the same area set build its
    /// polygons once; another set, or the set stored again, builds anew.
    #[test]
    fn area_polygons_shared_by_consecutive_statements() {
        let id = |i: usize, j: usize| i * 30 + j + 1;
        let (mut ways, mut rels) = (String::new(), String::new());
        for k in 0..4 {
            let (i, j) = (k * 4, k * 4);
            let nds: String = [
                id(i, j),
                id(i, j + 3),
                id(i + 3, j + 3),
                id(i + 3, j),
                id(i, j),
            ]
            .iter()
            .map(|n| format!("<nd ref=\"{n}\"/>"))
            .collect();
            ways += &format!("<way id=\"{}\" {{m}}>{nds}</way>\n", 5000 + k);
            let name = format!("Town {k}");
            rels += &relation(
                10 + k,
                &[("way", 5000 + k)],
                &[
                    ("type", "boundary"),
                    ("boundary", "administrative"),
                    ("admin_level", "8"),
                    ("name", name.as_str()),
                ],
            );
        }
        let (db, dir) = osm_db("area-shared", &grid_osm_with("", &ways, &rels));
        crate::update::areas::make_areas(&db).unwrap();
        let c = "[out:csv(::type,::id;false)];";
        let run = |q: &str| {
            AREA_CTX_SHARED.set(0);
            let out = output(&db, &format!("{c}{q}"));
            (out, AREA_CTX_SHARED.get())
        };
        let (one, n) = run("area[name=\"Town 1\"]->.a;nwr(area.a);out ids;");
        assert_eq!(n, 0);
        assert!(one.lines().count() > 10, "{one}");
        // the members of a union, and the statement after it
        AREA_RANGES_SHARED.set(0);
        let (three, n) = run(
            "area[name=\"Town 1\"]->.a;(node(area.a);way(area.a);rel(area.a););out ids;way(area.a);out ids;",
        );
        assert_eq!(n, 3);
        // the ranges of the ways for the relations and for the ways a
        // second time; with another clause, not shared
        assert_eq!(AREA_RANGES_SHARED.get(), 2);
        let (boxed, _) = run(
            "area[name=\"Town 1\"]->.a;way(area.a);out ids;way(area.a)(48.82,2.32,48.88,2.38);out ids;",
        );
        assert_eq!(AREA_RANGES_SHARED.get(), 2);
        assert_eq!(boxed.lines().count() % 2, 0, "{boxed}");
        assert!(three.starts_with(&one), "{three}");
        // by id, with the same default set
        let (by_id, n) = run("node(area:3600000011);out ids;way(area:3600000011);out ids;");
        assert_eq!(
            (by_id.lines().count(), n),
            (
                one.lines().filter(|l| !l.starts_with("relation")).count(),
                0
            )
        );
        let (by_id2, n) = run(
            "area[name=\"Town 2\"];node(area:3600000011)->.x;way(area:3600000011)->.y;(.x;.y;);out ids;",
        );
        assert_eq!((by_id2, n), (by_id, 1));
        // another set, and the same name stored again
        let (two, n) = run(
            "area[name=\"Town 1\"]->.a;area[name=\"Town 2\"]->.b;node(area.a);out ids;node(area.b);out ids;node(area.a);out ids;",
        );
        assert_eq!(n, 0);
        let (again, n) = run(
            "area[name=\"Town 1\"]->.a;node(area.a);out ids;area[name=\"Town 2\"]->.a;node(area.a);out ids;area[name=\"Town 1\"]->.a;node(area.a);out ids;",
        );
        assert_eq!((again, n), (two, 0));
        // over the cap the polygons go with their statement, with the same answers
        AREA_KEEP_MAX.set(Some(0));
        AREA_RANGES_SHARED.set(0);
        let (capped, n) = run(
            "area[name=\"Town 1\"]->.a;(node(area.a);way(area.a);rel(area.a););out ids;way(area.a);out ids;",
        );
        AREA_KEEP_MAX.set(None);
        assert_eq!((capped, n, AREA_RANGES_SHARED.get()), (three, 0, 0));
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A query into a set that only a tag query on that set reads runs as
    /// one statement, with the answers of the two; other pairs stay.
    #[test]
    fn filter_pairs_fuse_to_the_same_answers() {
        let (db, dir) = tagged_grid("fuse");
        let c = "[out:csv(::type,::id,name;false)];";
        let bbox = "(48.84,2.34,48.86,2.36)";
        let run = |q: &str| {
            // settings of the case go behind the output format
            let q = match q.strip_prefix("[bbox") {
                Some(rest) => format!("{}[bbox{rest}", c.trim_end_matches(';')),
                None => format!("{c}{q}"),
            };
            FUSE_OFF.set(true);
            let plain = output(&db, &q);
            FUSE_OFF.set(false);
            FUSED.set(0);
            let fused = output(&db, &q);
            assert_eq!(fused, plain, "{q}");
            assert!(!fused.contains("error"), "{q}: {fused}");
            (fused.lines().count(), FUSED.get())
        };
        // fused: the set is read by the tag query only
        for (q, n, pairs) in [
            (
                format!("nwr[name]{bbox}->.a;nwr.a[name~\"^alpha\",i];out;"),
                200,
                1,
            ),
            (
                format!("nwr[name]{bbox}->.a;node.a[name~\"7$\"][place];out;"),
                10,
                1,
            ),
            (
                format!("node[name]{bbox}->.a;nwr.a[name~\"Way|Beta\"];out;"),
                100,
                1,
            ),
            (
                format!("way[highway]{bbox}->.a;way.a[name][highway!=\"primary\"]->.b;.b out;"),
                13,
                1,
            ),
            // twice in a script, the set written again in between
            (
                format!(
                    "nwr[name]{bbox}->.a;nwr.a[name~\"^Way\"];out;nwr[place]{bbox}->.a;nwr.a[name~\"^Beta\"];out;"
                ),
                20,
                2,
            ),
            // a chain
            (
                format!("nwr[name]{bbox}->.a;nwr.a[name~\"a\"]->.b;nwr.b[place=\"town\"];out;"),
                10,
                2,
            ),
            // inside a loop body
            (
                "way[name=\"Way 2\"];foreach(node(w)[name]->.n;node.n[place];out;);".to_string(),
                3,
                1,
            ),
            // no element type in common
            (format!("node[name]{bbox}->.a;way.a[name~\"a\"];out;"), 0, 1),
        ] {
            assert_eq!(run(&q), (n, pairs), "{q}");
        }
        // not fused
        for q in [
            // the set is read again
            format!("nwr[name]{bbox}->.a;nwr.a[name~\"^alpha\",i];out;.a out ids;"),
            format!("nwr[name]{bbox}->.a;nwr.a[name~\"^Way\"];out;node(w.a);out ids;"),
            format!("nwr[name]{bbox}->.a;nwr.a[name~\"^Way\"];out;make n c=a.count(ways);out;"),
            // the default set
            format!("nwr[name]{bbox};nwr._[name~\"^Way\"];out;"),
            // a union reads its members
            format!("(nwr[name]{bbox}->.a;nwr.a[name~\"^Way\"];);out;"),
            // more than tag filters on the set
            format!("nwr[name]{bbox}->.a;nwr.a[name~\"^Way\"](48.84,2.34,48.85,2.35);out;"),
            format!("nwr[name]{bbox}->.a;nwr.a;out;"),
            // a standalone criterion, which ignores the global bbox
            "[bbox:48.84,2.34,48.85,2.35];node(48.84,2.34,48.86,2.36)->.a;node.a[name~\"^alpha\",i];out;".to_string(),
            // only a negative tag filter: \"filters too weak\"
            "way[!highway]->.a;way.a[name];out;".to_string(),
        ] {
            assert_eq!(run(&q).1, 0, "{q}");
        }
        // with a global bbox
        assert_eq!(
            run("[bbox:48.848,2.348,48.849,2.349];node[name]->.a;node.a[name~\"^alpha\",i];out;").1,
            1
        );
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Nested ternaries over `lat()` or `lon()` with literals in order are
    /// searched by bisection (`Evaluator::chain`): the values of the
    /// evaluation level by level, for ascending and descending levels, ties,
    /// levels out of order, branches that are expressions, other elements
    /// than nodes, and as the key of `for`.
    #[test]
    fn ternary_chains_by_bisection_equal_the_levels() {
        use crate::exec::eval::{CHAIN_HITS, CHAINS_OFF};
        let (db, dir) = grid_db("chains", "");
        // levels 0.0005 apart from 48.8395, 2.3395: on node positions and between
        let chain =
            |f: &str, op: &str, from: f64, step: f64, n: usize, leaf: &dyn Fn(usize) -> String| {
                let mut e = leaf(n);
                for k in (0..n).rev() {
                    e = format!("({f}{op}{:.4}?{}:{e})", from + step * k as f64, leaf(k));
                }
                e
            };
        let num = |k: usize| k.to_string();
        let lat_up = chain("lat()", "<", 48.8395, 0.0005, 40, &num);
        let lon_up = chain("lon()", "<=", 2.3395, 0.0005, 40, &num);
        let lat_down = chain("lat()", ">", 48.8595, -0.0005, 40, &num);
        let lon_down = chain("lon()", ">=", 2.3595, -0.0005, 40, &num);
        let ties =
            "(lat()<48.84?0:(lat()<48.84?1:(lat()<48.845?2:(lat()<48.845?3:(lat()<48.85?4:5)))))";
        let unordered = "(lat()<48.84?0:(lat()<48.85?1:(lat()<48.845?2:(lat()<48.86?3:(lat()<48.855?4:(lat()<48.87?5:(lat()<48.88?6:(lat()<48.89?7:8))))))))";
        let mixed = "(lat()<48.84?0:(lat()<48.845?1:(lat()<48.85?2:(lat()<48.855?3:(lon()<2.34?4:(lon()<2.345?5:(lon()<2.35?6:(lon()<2.355?7:(lat()>48.86?8:9)))))))))";
        let exprs = chain("lat()", "<", 48.8395, 0.001, 12, &|k| format!("id()+{k}"));
        let texts = chain("lon()", "<", 2.3395, 0.001, 12, &|k| format!("\"c{k}\""));
        let nested = chain("lat()", "<", 48.8395, 0.002, 8, &|k| {
            format!("({k}*100+{})", chain("lon()", "<", 2.3395, 0.002, 8, &num))
        });
        let odd = "(lat()<\"48.85 \"?0:(lat()<\"0x31\"?1:(lat()<\"4.886e1\"?2:(lat()<\"inf\"?3:(lat()<\"nan\"?4:5)))))";
        let short = "(lat()<48.84?0:(lat()<48.85?1:2))";
        let cols = [
            &lat_up[..],
            &lon_up,
            &lat_down,
            &lon_down,
            ties,
            unordered,
            mixed,
            &exprs,
            &texts,
            &nested,
            odd,
            short,
        ];
        let entries: Vec<String> = cols
            .iter()
            .enumerate()
            .map(|(k, e)| format!("c{k}={e}"))
            .collect();
        let names: Vec<String> = (0..cols.len()).map(|k| format!("c{k}")).collect();
        let key = format!("{lat_up}*1000+{lon_up}");
        let queries = [
            format!(
                "[out:csv(::id,{};false)];node(48.838,2.338,48.862,2.362);convert r ::id=id(),{};out;",
                names.join(","),
                entries.join(",")
            ),
            // ways and relations take the general path
            format!(
                "[out:csv(::id,{};false)];way(48.838,2.338,48.862,2.362);convert r ::id=id(),{};out;",
                names.join(","),
                entries.join(",")
            ),
            format!(
                "[out:csv(v,n;false)];node(48.838,2.338,48.862,2.362);for({key}){{make c v=_.val,n=count(nodes);out;}}"
            ),
            format!(
                "[out:csv(::id;false)];node(48.838,2.338,48.862,2.362)(if:{lat_up}==7&&{lon_down}>3);out;"
            ),
        ];
        for (k, q) in queries.iter().enumerate() {
            CHAINS_OFF.set(true);
            let plain = output(&db, q);
            CHAINS_OFF.set(false);
            CHAIN_HITS.set(0);
            let got = output(&db, q);
            assert_eq!(got, plain, "{q}");
            assert!(
                !got.contains("error") && got.lines().count() > 20,
                "{q}: {got}"
            );
            assert_eq!(CHAIN_HITS.get() > 1000, k != 1, "{k}: {}", CHAIN_HITS.get());
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `node(bbox)` drops the nodes outside its boxes in the scan and tests
    /// the others on their position: the answers of the geometry test
    /// after the scan, also on the edges of a box, with two boxes, a global
    /// bbox, a box across the antimeridian and with other clauses.
    #[test]
    fn nodes_meet_their_boxes_in_the_scan() {
        let far = "<node id=\"300001\" lat=\"10.0\" lon=\"179.9995\" {m}/><node id=\"300002\" lat=\"10.0\" lon=\"-179.9995\" {m}/><node id=\"300003\" lat=\"10.0\" lon=\"180.0\" {m}/><node id=\"300004\" lat=\"10.0\" lon=\"-180.0\" {m}/><node id=\"300005\" lat=\"10.0005\" lon=\"179.0\" {m}><tag k=\"name\" v=\"x\"/></node>\n";
        let (db, dir) = osm_db("node-box", &grid_osm_with(far, "", ""));
        let c = "[out:csv(::type,::id;false)];";
        let mut queries: Vec<String> = Vec::new();
        for b in [
            "(48.83,2.33,48.85,2.35)",
            // edges on grid lines and on single nodes
            "(48.84,2.34,48.84,2.34)",
            "(48.8400001,2.34,48.8419999,2.3419999)",
            "(48.84005,2.34005,48.84105,2.34105)",
            "(48.840049,2.340051,48.841051,2.341049)",
            "(48.82,2.32,48.878,2.378)",
            "(48.9,2.3,48.95,2.4)",
            // across the antimeridian, and at it
            "(9.9,179.9,10.1,-179.9)",
            "(9.9,179.9995,10.1,180.0)",
            "(9.9,-180.0,10.1,-179.9995)",
            "(10.0,180.0,10.0,-180.0)",
        ] {
            queries.push(format!("{c}node{b};out;"));
            queries.push(format!("{c}node{b}(48.8405,2.3405,48.8415,2.3415);out;"));
            queries.push(format!("{c}node{b}(around:150,48.841,2.341);out;"));
            queries.push(format!(
                "{c}node{b}->.a;node.a(48.8405,2.3405,48.8415,2.3415);out;"
            ));
            queries.push(format!("{c}(node{b};way{b};);out;"));
            queries.push(format!(
                "[bbox:48.8402,2.3402,48.8412,2.3412]{c}node{b};out;"
            ));
            queries.push(format!("{c}node{b}[name];out;"));
            queries.push(format!("{c}node{b}[!name];out count;"));
        }
        let mut seen = 0;
        for q in &queries {
            NODE_BOX_PLAIN.set(true);
            let plain = output(&db, q);
            NODE_BOX_PLAIN.set(false);
            assert_eq!(output(&db, q), plain, "{q}");
            seen += plain.lines().count();
        }
        assert!(seen > 5000, "{seen}");
        let one = |q: &str| output(&db, &format!("{c}{q}"));
        assert_eq!(
            one("node(48.84005,2.34005,48.84005,2.34005);out;"),
            "node\t100000\n"
        );
        assert_eq!(
            one("node(9.9,179.9995,10.1,-179.9995);out;")
                .lines()
                .count(),
            4
        );
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stored_sets_count_as_memory() {
        use crate::exec::MEMORY_LIMIT;
        let (db, dir) = grid_db("memory", "");
        let all = "node(48.8,2.3,48.9,2.4)";
        let set = 40_900 * std::mem::size_of::<crate::model::Node>() as u64;
        let run = |sets: f64, q: &str| {
            MEMORY_LIMIT.set(Some((sets * set as f64) as u64));
            let r = crate::exec::run(
                &db,
                &format!("[out:csv(::count;false)][timeout:30];{q}out count;"),
                Vec::new(),
                &crate::exec::RunOptions::default(),
            );
            MEMORY_LIMIT.set(None);
            match r {
                Ok(p) => String::from_utf8(p.w).unwrap(),
                Err((_, crate::exec::RunError::Runtime(e))) => e,
                Err((_, e)) => panic!("{q}: {e}"),
            }
        };
        let (full, over) = (
            "40900\n".to_string(),
            format!(
                "runtime error: Query run out of memory using about {} MB of RAM.",
                (2.9 * set as f64) as u64 >> 20
            ),
        );
        assert_eq!(run(1.1, &format!("{all};")), full);
        assert!(run(0.9, &format!("{all};")).contains("Query run out of memory using about"));
        assert_eq!(run(2.9, &format!("{all}->.a;{all}->.b;{all}->.c;")), over);
        assert_eq!(
            run(3.1, &format!("{all}->.a;{all}->.b;{all}->.c;.a;")),
            full
        );
        assert_eq!(
            run(2.1, &format!("{all}->.a;.a->.b;.a->.c;.a->.d;{all};")),
            full
        );
        assert_eq!(run(2.1, &format!("{};", [all; 9].join(";"))), full);
        assert_eq!(
            run(
                2.1,
                &format!("{all}->.a;node(id:1,2,3)->.c;foreach.c{{.a->.b;}}.a;")
            ),
            full
        );
        assert_eq!(run(1.5, &format!("(node(1);{all};);")), full);
        assert_eq!(run(1.5, &format!("({all};node(1););")), full);
        assert_eq!(run(1.5, &format!("{all};(._;node(1););")), full);
        for q in [
            format!("({all};{all};);"),
            format!("({});", format!("{all};").repeat(9)),
            format!("{all}->.a;(.a;node(1);.a;);"),
            format!("{all}->.a;(.a;node(1);.a;)->.a;.a;"),
        ] {
            assert_eq!(run(3.2, &q), full, "{q}");
        }
        // sets that a statement keeps while others run
        assert_eq!(
            run(
                2.9,
                &format!(
                    "{all};{}{}",
                    format!("foreach{{{all};").repeat(3),
                    "}".repeat(3)
                )
            ),
            over
        );
        assert_eq!(
            run(
                2.9,
                &format!(
                    "{all};{}{}",
                    format!("for(lat()<48.85){{{all};").repeat(5),
                    "}".repeat(5)
                )
            ),
            over
        );
        assert_eq!(
            run(
                2.9,
                &format!(
                    "{}{all};{}",
                    format!("({all};-(node(1);").repeat(3),
                    "););".repeat(3)
                )
            ),
            over
        );
        assert_eq!(run(1.5, &format!("{all};foreach{{.x->.y;}}{all};")), full);
        assert_eq!(
            run(5.0, &format!("{all}->.a;for.a(id()){{.x->.y;}}.a;")),
            full
        );
        assert_eq!(run(2.1, &format!("({all};-node(id:1,2,3););{all};")), full);
        // [maxsize:] and 10%
        let ends = |maxsize: u64| {
            crate::exec::run(
                &db,
                &format!("[maxsize:{maxsize}];{all};out count;"),
                Vec::new(),
                &crate::exec::RunOptions::default(),
            )
            .map(|_| ())
            .map_err(|(_, e)| e.to_string())
        };
        assert_eq!(ends(set), Ok(()));
        assert_eq!(
            ends(set * 9 / 10),
            Err(format!(
                "runtime error: Query run out of memory using about {} MB of RAM.",
                (set * 99 / 100) >> 20
            ))
        );
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Many small members after a large one: count each member as it
    /// arrives and merge the union once, even when the small ones overlap.
    #[test]
    fn wide_union_counts_only_new_parts() {
        use crate::exec::{MERGED, SIZED};
        let (db, dir) = grid_db("wide_union", "");
        let all = "node(48.84,2.34,48.847,2.347)";
        let want = output(&db, &format!("{all};out;"));
        let n = want.lines().filter(|l| l.contains("<node")).count();
        let pairs = 500;
        let members = ".a;.b;".repeat(pairs);
        MERGED.set(0);
        SIZED.set(0);
        let q = format!("node(100001)->.a;node(100002)->.b;({all};{members});out;");
        assert_eq!(output(&db, &q), want);
        assert!(SIZED.get() <= 3 * (1 + 2 * pairs), "{}", SIZED.get());
        assert_eq!(MERGED.get(), n + 2 * pairs);
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A loop that adds its element to a set does not copy the whole set in
    /// each round, and gives the set that one query finds.
    #[test]
    fn sets_collected_in_a_loop_are_not_copied_each_round() {
        use crate::exec::{MEMORY_LIMIT, MERGED};
        let (db, dir) = grid_db("collect", "");
        let all = "node(48.84,2.34,48.847,2.347)";
        let want = output(&db, &format!("{all};out;"));
        let n = want.lines().filter(|l| l.contains("<node")).count();
        assert!(n > 3000, "{n}");
        let loops = [
            "foreach{(._;.r;)->.r;}",
            "foreach->.e{(.r;.e;)->.r;}",
            "foreach->.e{(.e;.r;)->.r;}",
            "foreach->.e{(.e;node.e;.r;.e;)->.r;}",
            "foreach{(._;(._;.r;);)->.r;}",
            "for->.e(id()){(.r;.e;)->.r;}",
        ];
        for l in loops {
            MERGED.set(0);
            assert_eq!(output(&db, &format!("{all};{l}.r out;")), want, "{l}");
            assert!(MERGED.get() < 60 * n, "{l}: {} for {n}", MERGED.get());
        }
        // read in the loop, and changed under another name
        for (l, get) in [
            ("foreach{(._;.r;)->.r;.r->.s;(.s;node(1);)->.s;}", ".r out;"),
            ("foreach{(._;.r;)->.r;node.r(1);}", ".r out;"),
            (
                "foreach{(._;.r;)->.r;}(.r;node(1);)->.s;(.s;-node(1);)->.t;",
                ".r out;",
            ),
        ] {
            assert_eq!(output(&db, &format!("{all};{l}{get}")), want, "{l}");
        }
        // with little memory the sets are merged at once
        MEMORY_LIMIT.set(Some(
            6 * n as u64 * std::mem::size_of::<crate::model::Node>() as u64,
        ));
        let got = output(&db, &format!("{all};foreach{{(._;.r;)->.r;}}.r out;"));
        MEMORY_LIMIT.set(None);
        assert_eq!(got, want);
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sets_kept_for_a_diff_count_as_memory() {
        use crate::exec::{MEMORY_LIMIT, RunError, RunOptions, run};
        let dir = std::env::temp_dir().join(format!("overpass-diff-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let osm = dir.join("grid.osm");
        std::fs::write(&osm, grid_osm("")).unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        let mut report = crate::import::ImportReport::default();
        crate::import::import_file_with(
            &db,
            &osm,
            &crate::import::ImportOptions {
                attic: true,
                ..Default::default()
            },
            &mut report,
        )
        .unwrap();
        crate::import::set_base_timestamp(&db, Some("2021-06-01T00:00:00Z"), &report).unwrap();
        let all = "node(48.8,2.3,48.9,2.4)";
        let set = 40_900 * std::mem::size_of::<crate::model::Node>() as u64;
        let from = |date: &str, sets: u64, q: &str| {
            MEMORY_LIMIT.set(Some(sets * set));
            let r = run(
                &db,
                &format!("[diff:\"{date}T00:00:00Z\",\"2021-01-01T00:00:00Z\"];{q}"),
                Vec::new(),
                &RunOptions::default(),
            );
            MEMORY_LIMIT.set(None);
            match r {
                Ok(_) => true,
                Err((_, RunError::Runtime(e))) if e.contains("Query run out of memory") => false,
                Err((_, e)) => panic!("{q}: {e}"),
            }
        };
        let passes = |sets, q: &str| from("2020-06-01", sets, q);
        assert!(passes(6, &format!("{all};out;")));
        assert!(!passes(6, &format!("{all};out;").repeat(8)));
        assert!(!passes(6, &format!("{all};compare();").repeat(8)));
        assert!(passes(30, &format!("{all};out;").repeat(8)));
        assert!(passes(17, &format!("{all};{}", "out;".repeat(8))));
        // the count of the difference does not pass to the result of a union
        assert!(from(
            "2019-06-01",
            30,
            &format!("{all};(compare();node(1););out;")
        ));
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A member of a union that recurses down, and whose result only the
    /// union reads, does not read the elements the union holds already:
    /// the answers of reading them all. A member whose result is read
    /// again reads them all.
    #[test]
    fn union_members_leave_out_what_the_union_holds() {
        use crate::exec::{KNOWN_HELD, KNOWN_OFF};
        let rels = relation(
            5000,
            &[("way", 1011), ("node", 342), ("node", 100_005)],
            &[("type", "route")],
        ) + &relation(
            5001,
            &[("way", 2011), ("way", 1011), ("relation", 5000)],
            &[("type", "route")],
        ) + &relation(5002, &[("node", 100_000), ("relation", 5001)], &[]);
        let (db, dir) = grid_db("union-known", &rels);
        // node 342 of the coarse grid (48.842, 2.342), where the ways 1011
        // and 2011 cross, and the fine nodes around it
        let b = "(48.8405,2.3405,48.8425,2.3425)";
        let run = |q: &str| {
            KNOWN_OFF.set(true);
            let plain = output(&db, q);
            KNOWN_OFF.set(false);
            KNOWN_HELD.set(0);
            let got = output(&db, q);
            assert_eq!(got, plain, "{q}");
            assert!(!got.contains("error"), "{q}: {got}");
            (got.lines().count(), KNOWN_HELD.get())
        };
        // left out: the nodes of the box are held when the ways bring them again
        for q in [
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w););out meta;"),
            format!(
                "node{b}->.n;way(bn.n)->.w;(rel(bn.n);rel(bw.w);)->.r;rel(br.r)->.p;(.n;.w;.r;.p;node(w.w););out meta;"
            ),
            format!("(node{b};way{b};rel{b};);(._;>;);out;"),
            format!("(node{b};way{b};rel{b};);(._;>>;);out meta;"),
            "(node(48.82,2.32,48.88,2.38);rel(5002););(._;>>;);out;".to_string(),
            "(way(1011);rel(5001););(._;>;);out;".to_string(),
            format!("rel(5001)->.r;way(1011)->.w;node{b}->.n;(.n;.w;way(r.r);node(w);.r;);out;"),
            "rel(5000)->.r;node(342)->.n;(.n;node(r.r);node(100005););out;".to_string(),
            "rel(5002)->.r;rel(5001)->.s;(.s;rel(r.r););out;".to_string(),
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w)[!highway];);out;"),
            format!("node{b}->.n;way(id:1011,2011)->.w;(.n;node(w.w:12,13););out;"),
            // into a named set that is read afterwards
            format!(
                "node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w)->.x;.n->.x;)->.all;.all out;.x out ids;"
            ),
        ] {
            let (lines, held) = run(&q);
            assert!(lines > 5 && held > 0, "{q}: {lines} {held}");
        }
        // read them all: the result of the member is read again
        for q in [
            // the last member of a union into another set: `_` after it
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w);)->.all;out ids;.all out;"),
            // the next member reads it
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w);way(bn);)->.all;.all out;"),
            format!(
                "node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w);node._(48.84,2.34,48.841,2.341);)->.all;.all out;"
            ),
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w);._;);out;"),
            // a named result that stays
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;node(w.w)->.x;);out;.x out ids;"),
            // not a recursion down
            format!("node{b}->.n;way(bn.n)->.w;(.n;.w;way(bn.n);rel(bw.w););out;"),
            // the first member
            format!("way{b}->.w;(node(w.w);.w;);out;"),
        ] {
            let (lines, held) = run(&q);
            assert!(lines > 5 && held == 0, "{q}: {lines} {held}");
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An anchored regex in a region with few of the chunks reads the index
    /// entries of its prefixes in the region: the answers of decoding the
    /// region.
    #[test]
    fn anchored_regex_in_small_region_reads_the_index() {
        let (db, dir) = tagged_grid("anchored");
        let c = "[out:csv(::type,::id;false)];";
        // a hundredth of the nodes
        let bbox = "(48.849,2.349,48.851,2.351)";
        let cases = [
            format!("node[\"place\"~\"^(town)$\"]{bbox};out ids;"),
            format!("node[\"place\"~\"^town\"]{bbox};out ids;"),
            format!("node[\"name\"~\"^alpha1\",i]{bbox};out ids;"),
            format!("node[\"name\"~\"^(Beta|Gamma)\"][\"place\"]{bbox};out ids;"),
            format!("way[\"highway\"~\"^(primary|service)$\"]{bbox};out ids;"),
            format!("way[\"name\"~\"^Way 1\"]{bbox};out ids;"),
            "node[\"place\"~\"^(town|village)$\"](around:100,48.85,2.35);out ids;".to_string(),
        ];
        {
            let snap = db.snapshot().unwrap();
            let rects = BBox {
                south: 48.849,
                west: 2.349,
                north: 48.851,
                east: 2.351,
            }
            .rects();
            let (region, total) = Fetch::new(&snap)
                .chunk_share(Kind::Node, &ranges_for(Kind::Node, &rects))
                .unwrap();
            assert!(region * 10 < total as usize, "{region} of {total} chunks");
        }
        for q in &cases {
            let q = format!("{c}{q}");
            INDEX_STEPS.set(Some(usize::MAX));
            INDEXED.set(false);
            let indexed = output(&db, &q);
            assert!(INDEXED.get(), "{q}");
            INDEX_STEPS.set(Some(0));
            let decoded = output(&db, &q);
            assert!(!INDEXED.get(), "{q}");
            INDEX_STEPS.set(None);
            assert_eq!(indexed, decoded, "{q}");
        }
        let towns = output(&db, &format!("{c}{}", cases[0]));
        // rows 6 to 14 of the 20 rows
        assert_eq!(towns.lines().count(), 5, "{towns}");
        // No value with the prefix: the index answers without a step.
        INDEX_STEPS.set(Some(0));
        INDEXED.set(false);
        let none = output(
            &db,
            &format!("{c}node[\"place\"~\"^(city)$\"]{bbox};out ids;"),
        );
        INDEX_STEPS.set(None);
        assert!(INDEXED.get() && none.is_empty(), "{none}");
        // Not anchored, or key only: the index as well, with the answers of
        // decoding the region.
        let others = [
            format!("node[\"place\"~\"town\"]{bbox};out ids;"),
            format!("node[\"place\"]{bbox};out ids;"),
            format!("node[\"name\"][\"place\"]{bbox};out ids;"),
            format!("node[\"place\"][\"name\"~\"lpha\"]{bbox};out ids;"),
            format!("node[\"place\"][!\"note\"]{bbox};out ids;"),
            format!("node[\"name\"~\"lpha\",i]{bbox};out ids;"),
            format!("way[\"highway\"]{bbox};out ids;"),
            format!("way[\"highway\"~\"ary\"]{bbox};out ids;"),
            format!("way[\"name\"]{bbox};out ids;"),
            "node[\"note\"](10.0,10.0,10.05,10.05);out ids;".to_string(),
        ];
        for q in &others {
            let q = format!("{c}{q}");
            INDEX_STEPS.set(Some(usize::MAX));
            INDEXED.set(false);
            let indexed = output(&db, &q);
            assert!(INDEXED.get(), "{q}");
            INDEX_STEPS.set(Some(0));
            let decoded = output(&db, &q);
            assert!(!INDEXED.get(), "{q}");
            INDEX_STEPS.set(None);
            assert_eq!(indexed, decoded, "{q}");
            assert!(!decoded.is_empty(), "{q}");
        }
        // Over all three kinds (no relation has a name: the index answers
        // the relations without a step)
        let q = format!("{c}nwr[\"name\"]{bbox};out ids;");
        INDEX_STEPS.set(Some(usize::MAX));
        let indexed = output(&db, &q);
        INDEX_STEPS.set(Some(0));
        let decoded = output(&db, &q);
        INDEX_STEPS.set(None);
        assert_eq!(indexed, decoded);
        assert!(
            decoded.contains("way\t") && decoded.contains("node\t"),
            "{decoded}"
        );
        // A key with more values than the region has chunks (a name for
        // each of 400 nodes): the region is decoded.
        INDEXED.set(true);
        let named = output(&db, &format!("{c}node[\"name\"]{bbox};out ids;"));
        assert!(!INDEXED.get());
        assert_eq!(named.lines().count(), 100, "{named}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A statement with an area and a box, two boxes, or an area and a
    /// polygon reads the cells in the ranges of each (`narrow_ranges`),
    /// with the answers of reading those of one: also the ways and
    /// relations that meet the two regions apart from each other.
    #[test]
    fn area_and_box_read_the_cells_in_both() {
        let id = |i: usize, j: usize| i * 30 + j + 1;
        // the west third of the grid: columns 0 to 9
        let nds: String = [id(0, 0), id(0, 9), id(29, 9), id(29, 0), id(0, 0)]
            .iter()
            .map(|n| format!("<nd ref=\"{n}\"/>"))
            .collect();
        let mut ways = format!("<way id=\"5000\" {{m}}>{nds}</way>\n");
        // a diagonal from the south-west corner to the north-east
        ways += &format!(
            "<way id=\"5001\" {{m}}><nd ref=\"{}\"/><nd ref=\"{}\"/><tag k=\"highway\" v=\"path\"/></way>\n",
            id(1, 1),
            id(25, 27)
        );
        let mut rels = relation(
            10,
            &[("way", 5000)],
            &[
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "8"),
                ("name", "West"),
            ],
        );
        // a route with a node in the area and one east of it, and one east only
        rels += &relation(
            20,
            &[("node", id(3, 2)), ("node", id(3, 25))],
            &[("type", "route"), ("name", "Both")],
        );
        rels += &relation(
            21,
            &[("node", id(3, 25))],
            &[("type", "route"), ("name", "East")],
        );
        let (db, dir) = osm_db("area-box", &grid_osm_with("", &ways, &rels));
        crate::update::areas::make_areas(&db).unwrap();
        let c = "[out:csv(::type,::id;false)];";
        let east = "(48.82,2.35,48.878,2.378)";
        let cases = [
            format!("area[name=\"West\"]->.a;way(area.a){east};out ids;"),
            format!("area[name=\"West\"]->.a;nwr(area.a){east};out ids;"),
            format!("area[name=\"West\"]->.a;rel(area.a){east};out ids;"),
            "[out:csv(::type,::id;false)][bbox:48.82,2.35,48.878,2.378];area[name=\"West\"]->.a;way(area.a);out ids;".to_string(),
            "area[name=\"West\"]->.a;way(area.a)[highway](48.83,2.33,48.85,2.36);out ids;".to_string(),
            "area[name=\"West\"]->.a;node(area.a)(48.83,2.33,48.85,2.36);out ids;".to_string(),
            "area[name=\"West\"]->.a;way(area.a)(poly:\"48.82 2.35 48.878 2.35 48.878 2.378 48.82 2.378\");out ids;".to_string(),
            "way(48.82,2.32,48.83,2.33)(48.86,2.37,48.878,2.378);out ids;".to_string(),
            format!("nwr{east}(48.83,2.30,48.85,2.36);out ids;"),
            format!("way[highway=residential](area:3600000010)->.a;node(area.a){east};out ids;way(area.a){east};out ids;"),
            "node(around:400,48.85,2.36)(48.846,2.354,48.854,2.366);out ids;".to_string(),
            // a box of one tile inside the area: the area costs more than
            // NARROW_COST_MAX times the box and stays out
            "area[name=\"West\"]->.a;nwr(area.a)(48.850,2.330,48.851,2.331);out ids;".to_string(),
        ];
        let (mut narrowed, mut clauses) = (Vec::new(), Vec::new());
        let full = |q: &str| {
            if q.starts_with('[') {
                q.to_string()
            } else {
                format!("{c}{q}")
            }
        };
        for q in &cases {
            let q = full(q);
            NARROW_OFF.set(true);
            let wide = output(&db, &q);
            NARROW_OFF.set(false);
            NARROWED.set(false);
            NARROW_CLAUSES.set(0);
            let narrow = output(&db, &q);
            narrowed.push(NARROWED.get());
            clauses.push(NARROW_CLAUSES.get());
            assert_eq!(narrow, wide, "{q}");
        }
        assert_eq!(&narrowed[..4], &[true, true, true, true]);
        assert_eq!(
            (clauses[0], clauses[10], clauses[11]),
            (1, 1, 0),
            "{clauses:?}"
        );
        // the rows cross the area and the box, the columns lie in one of them
        let rows = output(&db, &full(&cases[0]));
        let ids: Vec<&str> = rows.lines().collect();
        assert!(
            ids.len() >= 28
                && ids
                    .iter()
                    .all(|l| l.starts_with("way\t10") || *l == "way\t5001"),
            "{rows}"
        );
        assert!(ids.contains(&"way\t5001"), "{rows}");
        let rels_out = output(&db, &full(&cases[2]));
        assert_eq!(rels_out.trim(), "relation\t20", "{rels_out}");
        // the diagonal passes through two boxes apart from each other
        let apart = output(&db, &full(&cases[7]));
        assert_eq!(apart.trim(), "way\t5001", "{apart}");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The bounded scan gives the candidates of the full scan, or None past
    /// its step limit.
    #[test]
    fn bounded_tag_scan_stops_at_its_limits() {
        let (db, dir) = tagged_grid("bounded");
        let snap = db.snapshot().unwrap();
        let f = Fetch::new(&snap);
        let rects = BBox {
            south: 48.849,
            west: 2.349,
            north: 48.851,
            east: 2.351,
        }
        .rects();
        let ranges = ranges_for(Kind::Node, &rects);
        let re = |s: &str| {
            TagFilter::from_ast(&Filter::Regex {
                key: "name".into(),
                re: s.into(),
                flags: Flags::default(),
                neg: false,
            })
            .unwrap()
            .unwrap()
        };
        for (t, r) in [
            (re("^Alpha"), Some(&ranges[..])),
            (re("^Alpha"), None),
            (re("^(Beta|Gamma)"), Some(&ranges[..])),
            (TagFilter::HasKey("place".into()), None),
        ] {
            let all = f.tag_candidates(Kind::Node, &t, r).unwrap();
            assert!(!all.is_empty());
            assert_eq!(
                f.tag_candidates_bounded(Kind::Node, &t, r, usize::MAX)
                    .unwrap(),
                Some(all.clone()),
                "{t:?}"
            );
            // every value of the key is a step
            assert_eq!(
                f.tag_candidates_bounded(Kind::Node, &t, r, 2).unwrap(),
                None,
                "{t:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without a `key=value` filter, on the planet or over a large region,
    /// a first `[key]` filter with many candidates (in the region) gives
    /// way to a regex, and the answers are those of reading the key.
    #[test]
    fn many_keyed_elements_yield_to_a_regex() {
        let (db, dir) = tagged_grid("index-candidates");
        let c = "[out:csv(::type,::id;false)];";
        // 400 named nodes in Paris, 30 with a place; 20,000 with a note at
        // 10 to 11 N, half of them south of 10.495 N
        let cases = [
            ("node[\"name\"][\"place\"~\"town\"];", 100, "Regex", 20),
            (
                "node[\"name\"][\"place\"~\"town\"];",
                400,
                "HasKey(\"name\")",
                20,
            ),
            ("node[\"place\"~\"town\"][\"name\"];", 100, "Regex", 20),
            (
                "node[\"name\"][\"place\"][\"name\"~\"lpha\"];",
                100,
                "HasKey(\"place\")",
                20,
            ),
            // more than `many` in each list, but not eight times as many
            ("node[\"name\"][\"place\"];", 10, "HasKey(\"place\")", 30),
            (
                "node[\"name\"][\"place\"];",
                3,
                "HasKey(\"name\"), HasKey(\"place\")",
                30,
            ),
            (
                "node[\"name\"][\"name\"~\"a\",i];",
                100,
                "HasKey(\"name\")",
                400,
            ),
            (
                "node[\"name\"][~\"^pla\"~\"village\"];",
                100,
                "KeyRegex",
                10,
            ),
            (
                "node[\"name\"][\"place\"!~\".\"];",
                100,
                "HasKey(\"name\")",
                370,
            ),
            (
                "node[\"name\"][\"place\"~\"town\"](-80,-170,80,170);",
                100,
                "Regex",
                20,
            ),
            (
                "node[\"name\"][\"place\"~\"town\"](-80,-170,80,170);",
                400,
                "HasKey(\"name\")",
                20,
            ),
            (
                "node[\"name\"][\"place\"](-80,-170,80,170);",
                3,
                "HasKey(\"name\"), HasKey(\"place\")",
                30,
            ),
            (
                "node[\"note\"][\"note\"~\"number 12\"](9,9,10.495,13);",
                5_000,
                "Regex",
                111,
            ),
            (
                "node[\"note\"][\"note\"~\"number 12\"](9,9,10.495,13);",
                15_000,
                "HasKey(\"note\")",
                111,
            ),
        ];
        for (q, many, chosen, n) in cases {
            let q = format!("{c}{q}out ids;");
            MANY.set(Some(1_000_000));
            let keyed = output(&db, &q);
            MANY.set(Some(many));
            INDEX_FILTER.set(None);
            INDEXED.set(false);
            let out = output(&db, &q);
            MANY.set(None);
            let t = INDEX_FILTER.take().unwrap_or_default();
            assert!(t.starts_with(&format!("[{chosen}")), "{q} {many}: {t}");
            assert_eq!(out, keyed, "{q}");
            assert_eq!(out.lines().count(), n, "{q}");
            assert_eq!(
                INDEXED.get(),
                q.contains("(9,9") || q.contains("(-80"),
                "{q}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_value_lists_yield_to_an_unanchored_regex() {
        let (db, dir) = tagged_grid("unanchored");
        let c = "[out:csv(::type,::id;false)];";
        let far = "[\"far\"=\"yes\"]";
        // 20,000 nodes have far=yes, 1,111 of them "number 12" in the note
        // and 11,111 "number 1"
        let cases = [
            (far, "[\"note\"~\"number 12\"]", "", 5_000, "Regex"),
            (far, "[\"note\"~\"number 12\"]", "", 30_000, "Eq"),
            (far, "[\"note\"~\"number 1\"]", "", 2_000, "Regex"),
            (far, "[\"note\"~\"number 1\"]", "", 1_000, "Eq"),
            (far, "[\"note\"~\"number 12\"][\"note\"]", "", 100, "Eq"),
            (
                far,
                "[\"note\"~\"number 12\"][~\"^no\"~\"3\"]",
                "",
                100,
                "Eq",
            ),
            (
                far,
                "[\"note\"~\"number 12\"]",
                "(9,9,10.495,13)",
                5_000,
                "",
            ),
            ("[\"place\"=\"town\"]", "[\"name\"~\"lpha\"]", "", 5, ""),
        ];
        COUNT_CAP.set(Some(20));
        for (eq, re, region, many, chosen) in cases {
            let reference = output(&db, &format!("{c}node{eq}{region}->.a;node.a{re};out ids;"));
            for tags in [format!("{eq}{re}"), format!("{re}{eq}")] {
                let q = format!("{c}node{tags}{region};out ids;");
                MANY.set(Some(many));
                INDEX_FILTER.set(None);
                let out = output(&db, &q);
                MANY.set(None);
                let read = INDEX_FILTER.take().unwrap_or_default();
                assert_eq!(out, reference, "{q} {many}");
                assert_eq!(chosen.is_empty(), read.is_empty(), "{q} {many}: {read}");
                assert!(
                    read.trim_start_matches('[').starts_with(chosen),
                    "{q} {many}: {read}"
                );
                assert!(!read.contains("KeyRegex"), "{q} {many}: {read}");
                assert!(!read.contains("HasKey"), "{q} {many}: {read}");
            }
        }
        COUNT_CAP.set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[key]` beside a value filter on the same key does not add a list.
    #[test]
    fn implied_keys_are_not_read() {
        let (db, dir) = tagged_grid("implied-keys");
        for (q, lists, n) in [
            ("node[note][note~\"^far away\"]", 1, 20_000),
            ("node[note][note~\"^far away\"][far]", 2, 20_000),
            ("node[far][far=yes]", 1, 20_000),
            ("node[far][note]", 2, 20_000),
        ] {
            MANY.set(Some(0));
            COUNT_CAP.set(Some(0));
            let out = output(&db, &format!("[out:csv(::id;false)];{q};out ids;"));
            MANY.set(None);
            COUNT_CAP.set(None);
            let read = INDEX_FILTER.take().unwrap_or_default();
            assert_eq!(
                ["HasKey(", "Eq(", "Regex {"]
                    .iter()
                    .map(|t| read.matches(t).count())
                    .sum::<usize>(),
                lists,
                "{q}: {read}"
            );
            assert_eq!(out.lines().count(), n, "{q}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `newer`, `user` and `uid` over a region read the meta data first: the
    /// elements that fail do not count against the memory, and the answers
    /// are those of the same tests on every element of the region.
    #[test]
    fn meta_filters_do_not_load_the_region() {
        let dir = std::env::temp_dir().join(format!("query-meta-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let meta = |i: u64| {
            format!(
                "version=\"1\" changeset=\"{i}\" timestamp=\"20{:02}-01-01T00:00:00Z\" uid=\"{}\" user=\"u{}\"",
                if i % 1000 == 0 { 25 } else { 10 },
                1 + i % 500,
                1 + i % 500
            )
        };
        let mut osm = String::from("<osm version=\"0.6\">\n");
        for i in 1..=20_000u64 {
            osm += &format!(
                "<node id=\"{i}\" lat=\"{:.4}\" lon=\"{:.4}\" {}/>\n",
                10.0 + (i % 140) as f64 * 0.01,
                20.0 + (i / 140) as f64 * 0.01,
                meta(i)
            );
        }
        for i in 1..=2000u64 {
            osm += &format!(
                "<way id=\"{i}\" {}><nd ref=\"{i}\"/><nd ref=\"{}\"/></way>\n",
                meta(i),
                i + 1
            );
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        for (new, old) in [
            (
                "(newer:\"2020-01-01T00:00:00Z\")",
                "(if:timestamp()>=\"2020-01-01T00:00:00Z\")",
            ),
            ("(uid:7,8)", "(if:uid()==7||uid()==8)"),
            ("(user:\"u3\")", "(if:user()==\"u3\")"),
            (
                "(newer:\"2020-01-01T00:00:00Z\")(user:\"u1\")",
                "(if:timestamp()>=\"2020-01-01T00:00:00Z\"&&user()==\"u1\")",
            ),
        ] {
            for area in [
                "(10.2,20.1,10.9,21.3)",
                "(0,0,60,60)",
                "(poly:\"10 20 11 20 11 21\")",
            ] {
                let ask = |f: &str| {
                    output(
                        &db,
                        &format!(
                            "[out:csv(::type,::id,::timestamp,::uid;false)];nwr{f}{area};out meta;"
                        ),
                    )
                };
                let got = ask(new);
                assert_eq!(got, ask(old), "{new}{area}");
                assert!(!got.is_empty(), "{new}{area}");
            }
        }
        let opts = crate::exec::RunOptions {
            cli: true,
            ..Default::default()
        };
        let end = crate::exec::run(
            &db,
            "[maxsize:200000];node(uid:7)(0,0,60,60);out ids;",
            Vec::new(),
            &opts,
        );
        assert!(end.is_ok(), "{}", end.err().unwrap().1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_filters_drop_the_nodes_outside_a_box() {
        let nodes: String = (0..10_000u64)
            .map(|i| format!("<node id=\"{}\" lat=\"{:.5}\" lon=\"{:.5}\" version=\"1\" changeset=\"1\" timestamp=\"2010-01-01T00:00:00Z\" uid=\"1\" user=\"u\"/>\n", i + 1, 10.0 + (i % 100) as f64 * 1e-5, 20.0 + (i / 100) as f64 * 1e-5))
            .collect();
        let (db, dir) = osm_db(
            "meta-box",
            &format!("<osm version=\"0.6\">\n{nodes}</osm>\n"),
        );
        let got = output(
            &db,
            "[out:csv(::count;false)][maxsize:400000];node(newer:\"2005-01-01T00:00:00Z\")(10.0004,20.0004,10.0005,20.0005);out count;",
        );
        assert_eq!(got.trim(), "121");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The list of `far` is within the limit for a list used alone, but not
    /// within the memory. The query then compares the lists.
    #[test]
    fn long_list_does_not_use_up_the_memory() {
        let (db, dir) = tagged_grid("list-memory");
        MANY.set(Some(300));
        let opts = crate::exec::RunOptions {
            cli: true,
            ..Default::default()
        };
        let end = crate::exec::run(
            &db,
            "[maxsize:20000];node[far][name];out ids;",
            Vec::new(),
            &opts,
        );
        MANY.set(None);
        assert!(end.is_ok(), "{}", end.err().unwrap().1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_lists_give_the_elements_in_all() {
        let (db, dir) = tagged_grid("lists-in-all");
        let keys = ["name", "place"].map(|k| TagFilter::HasKey(k.into()));
        let snap = db.snapshot().unwrap();
        assert_eq!(
            Fetch::new(&snap)
                .tag_candidates_all(Kind::Node, &[&keys[0], &keys[1]], None)
                .unwrap()
                .len(),
            30
        );
        drop(snap);
        for region in ["", "(-80,-170,80,170)", "(9,9,10.495,13)"] {
            for (q, n) in [
                ("node[name][place]", 30),
                ("node[place][name]", 30),
                ("node[name][!place][name~\"a\",i]", 370),
                ("node[name~\"lpha\"][place~\"town\"]", 10),
                ("node[place~\"^town$\"][name~\"Beta\"]", 0),
                ("node[name][note]", 0),
                ("node[note][far]", 20_000),
                ("node[far][note~\"number 12\"][note]", 1111),
                ("node[~\"^pla\"~\"village\"][name]", 10),
                ("way[name][highway]", 20),
                ("node[place=town][name]", 10),
                ("node[name][place=town|village]", 20),
                ("node[place=town|townland][place=town][name~\"^Al\"]", 0),
                ("node[note~\"^far\"][far=yes]", 20_000),
                ("nw[name][~\"^(place|highway)$\"~\".\"]", 50),
            ] {
                let q = format!("[out:csv(::type,::id;false)];{q}{region};out ids;");
                let short = output(&db, &q);
                MANY.set(Some(0));
                COUNT_CAP.set(Some(0));
                let long = output(&db, &q);
                MANY.set(None);
                COUNT_CAP.set(None);
                let several = INDEX_FILTER
                    .take()
                    .is_some_and(|t| t.contains("}, ") || t.contains("), "));
                assert_eq!(long, short, "{q}");
                if region.is_empty() {
                    assert!(several, "{q}");
                    assert_eq!(long.lines().count(), n, "{q}");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tag index scan on several threads gives the candidates of the
    /// scan on one thread: regexes (with and without prefixes, any case),
    /// keys, with ranges, and filtered by ranges afterwards.
    #[test]
    fn parallel_tag_scan_gives_the_same_candidates() {
        use super::super::fetch::PAR_SCAN_VALUES;
        let (db, dir) = tagged_grid("parscan");
        let snap = db.snapshot().unwrap();
        let f = Fetch::new(&snap);
        let rects = BBox {
            south: 10.3,
            west: 10.2,
            north: 11.05,
            east: 11.4,
        }
        .rects();
        let ranges = ranges_for(Kind::Node, &rects);
        let re = |s: &str, ci: bool| {
            TagFilter::from_ast(&Filter::Regex {
                key: "note".into(),
                re: s.into(),
                flags: Flags { ci, accents: false },
                neg: false,
            })
            .unwrap()
            .unwrap()
        };
        let filters = [
            re("number 1", false),
            re("NUMBER 1[0-9]*7$", true),
            re("^far away from the grid, number 1(2|5)", false),
            re("^(far|near)", false),
            re("x", false),
            TagFilter::HasKey("note".into()),
            TagFilter::HasKey("far".into()),
        ];
        for t in &filters {
            for r in [None, Some(&ranges[..])] {
                PAR_SCAN_VALUES.set(Some(usize::MAX));
                let one = f.tag_candidates(Kind::Node, t, r).unwrap();
                let one_in = f
                    .tag_candidates_in(Kind::Node, t, Some(&ranges), usize::MAX)
                    .unwrap()
                    .unwrap();
                for limit in [0, 1, 100, usize::MAX] {
                    PAR_SCAN_VALUES.set(Some(limit));
                    assert_eq!(
                        f.tag_candidates(Kind::Node, t, r).unwrap(),
                        one,
                        "{t:?} {}",
                        r.is_some()
                    );
                    assert_eq!(
                        f.tag_candidates_in(Kind::Node, t, Some(&ranges), usize::MAX)
                            .unwrap()
                            .unwrap(),
                        one_in,
                        "{t:?}"
                    );
                    // a limit of as many pairs keeps them, one fewer gives none
                    assert_eq!(
                        f.tag_candidates_in(Kind::Node, t, Some(&ranges), one_in.len())
                            .unwrap(),
                        Some(one_in.clone()),
                        "{t:?}"
                    );
                    if !one_in.is_empty() {
                        assert_eq!(
                            f.tag_candidates_in(Kind::Node, t, Some(&ranges), one_in.len() - 1)
                                .unwrap(),
                            None,
                            "{t:?}"
                        );
                    }
                }
            }
        }
        PAR_SCAN_VALUES.set(None);
        // the scans above ran on threads
        assert!(
            super::super::fetch::PAR_SCANS.get() >= filters.len() * 2 * 3 * 2,
            "{}",
            super::super::fetch::PAR_SCANS.get()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Narrowing candidates with a key of 20,000 values on several threads
    /// gives the same as on one thread, and stops at its limit of steps.
    #[test]
    fn candidates_are_narrowed_on_several_threads() {
        use super::super::fetch::{PAR_SCAN_VALUES, PAR_SCANS};
        let (db, dir) = tagged_grid("par-narrow");
        let snap = db.snapshot().unwrap();
        let f = Fetch::new(&snap);
        let re = TagFilter::from_ast(&Filter::Regex {
            key: "note".into(),
            re: "number [0-9]*7$".into(),
            flags: Flags::default(),
            neg: false,
        });
        let all = f
            .tag_candidates(Kind::Node, &TagFilter::HasKey("note".into()), None)
            .unwrap();
        let some: Vec<_> = all.iter().step_by(3).copied().collect();
        for t in [TagFilter::HasKey("note".into()), re.unwrap().unwrap()] {
            let narrowed = |limit, steps| {
                PAR_SCAN_VALUES.set(Some(limit));
                PAR_SCANS.set(0);
                let pairs = f.tag_intersect(Kind::Node, &t, None, &some, steps);
                (pairs.unwrap(), PAR_SCANS.get())
            };
            let (one, scans) = narrowed(usize::MAX, 1_000_000);
            assert!(one.as_ref().is_some_and(|p| !p.is_empty()) && scans == 0);
            assert_eq!(narrowed(100, 1_000_000), (one, 1), "{t:?}");
            // 40,000 steps, which the threads count in blocks of 4,096
            if matches!(t, TagFilter::HasKey(_)) {
                assert_eq!(narrowed(100, 5_000), (None, 1));
            }
        }
        PAR_SCAN_VALUES.set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_tag_scan_leaves_values_unread() {
        let (db, dir) = tagged_grid("cancel_tag_scan");
        drop(db);
        let db = crate::store::Db::open_read(&dir.join("db"), 1, 1).unwrap();
        let snap = db.snapshot().unwrap();
        // Each of the 20,000 notes has a distinct value. Both workers
        // should see cancellation before they read all of them.
        let pairs = snap
            .scan_tags_par(
                Kind::Node,
                b"note",
                None,
                None,
                usize::MAX,
                |_| true,
                |_| true,
                |cell, ids, out| out.extend(ids.iter().map(|&id| (cell, id))),
            )
            .unwrap()
            .unwrap();
        assert!(pairs.len() < 20_000);
        drop(snap);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A snapshot opens a second transaction on its data only while no
    /// commit came in between.
    #[test]
    fn sibling_snapshot_sees_the_same_data() {
        let (db, dir) = tagged_grid("sibling");
        let snap = db.snapshot().unwrap();
        assert!(snap.sibling().unwrap().is_some());
        db.write().unwrap().commit().unwrap();
        assert!(snap.sibling().unwrap().is_none());
        let now = db.snapshot().unwrap();
        assert!(now.sibling().unwrap().is_some());
        db.write().unwrap().commit().unwrap();
        assert!(now.sibling().unwrap().is_none());
        drop((snap, now));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `area` query with several key=value filters reads the index
    /// entries of the one with the fewest, in any order of the filters.
    #[test]
    fn area_query_reads_the_most_selective_eq() {
        use super::super::area::AREA_SOURCE;
        let id = |i: usize, j: usize| i * 30 + j + 1;
        let (mut ways, mut rels) = (String::new(), String::new());
        // 40 boundaries over squares of the grid, one with an English name
        for k in 0..40 {
            let (i, j) = (k / 10 * 2, k % 10 * 2);
            let nds: String = [
                id(i, j),
                id(i, j + 1),
                id(i + 1, j + 1),
                id(i + 1, j),
                id(i, j),
            ]
            .iter()
            .map(|n| format!("<nd ref=\"{n}\"/>"))
            .collect();
            ways += &format!("<way id=\"{}\" {{m}}>{nds}</way>\n", 5000 + k);
            let name = format!("Town {k}");
            let mut tags = vec![
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "8"),
                ("name", name.as_str()),
            ];
            if k == 7 {
                tags.push(("name:en", "Seventh"));
            }
            rels += &relation(10 + k, &[("way", 5000 + k)], &tags);
        }
        let (db, dir) = osm_db("area-eq", &grid_osm_with("", &ways, &rels));
        crate::update::areas::make_areas(&db).unwrap();
        let c = "[out:csv(::type,::id;false)];";
        let source = |q: &str| {
            AREA_SOURCE.set(None);
            let out = output(&db, &format!("{c}{q}"));
            (out, AREA_SOURCE.take().map(|t| format!("{t:?}")))
        };
        let (a, sa) =
            source("area[\"boundary\"=\"administrative\"][\"name:en\"=\"Seventh\"];out ids;");
        let (b, sb) =
            source("area[\"name:en\"=\"Seventh\"][\"boundary\"=\"administrative\"];out ids;");
        assert_eq!(a, "area\t3600000017\n");
        assert_eq!(a, b);
        assert_eq!(sa, Some("Eq(\"name:en\", [\"Seventh\"])".to_string()));
        assert_eq!(sa, sb);
        // One key=value filter, or none: as before.
        let (all, s) = source("area[\"boundary\"=\"administrative\"][\"name\"~\"^Town\"];out ids;");
        assert_eq!(
            (all.lines().count(), s),
            (
                40,
                Some("Eq(\"boundary\", [\"administrative\"])".to_string())
            )
        );
        let (one, s) = source("area[\"name\"~\"^Town 3\"][\"admin_level\"];out ids;");
        assert_eq!(one.lines().count(), 11, "{one}");
        assert!(s.is_some_and(|s| s.starts_with("Regex")), "{one}");
        // An anchored regex with fewer entries than the key=value filter,
        // in either order, or with a key filter: the regex.
        for q in [
            "area[\"name\"~\"^Town 7$\"][\"boundary\"=\"administrative\"];out ids;",
            "area[\"boundary\"=\"administrative\"][\"name\"~\"^Town 7$\"];out ids;",
            "area[\"admin_level\"][\"name\"~\"^Town 7$\"];out ids;",
        ] {
            let (one, s) = source(q);
            assert_eq!(one, "area\t3600000017\n", "{q}");
            assert!(s.is_some_and(|s| s.starts_with("Regex")), "{q}");
        }
        // An unanchored regex is tested on the tags of the boundaries
        // first, the chunks without its value skipped.
        for (q, n) in [
            (
                "area[\"boundary\"=\"administrative\"][\"name\"~\"own 7\"];out ids;",
                1,
            ),
            (
                "area[\"name\"~\"Town\"][\"boundary\"=\"administrative\"];out ids;",
                40,
            ),
            (
                "area[\"name\"~\"Zürich\"][\"boundary\"=\"administrative\"];out ids;",
                0,
            ),
        ] {
            TESTED_FIRST.set(0);
            let (out, s) = source(q);
            assert_eq!(
                (out.lines().count(), s.as_deref()),
                (n, Some("Eq(\"boundary\", [\"administrative\"])")),
                "{q}"
            );
            assert_eq!(TESTED_FIRST.get(), 1, "{q}");
        }
        // NARROW 0: the areas of both filters
        NARROW.set(Some(0));
        READ.set(0);
        let (both, _) =
            source("area[\"boundary\"=\"administrative\"][\"name\"=\"Town 7\"];out ids;");
        NARROW.set(None);
        assert_eq!((both.as_str(), READ.get()), ("area\t3600000017\n", 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `rel(area)` reads the members stored where they may reach an area,
    /// with the answers of testing every member. A DB area with a hole: a
    /// member node inside, a way across, a way inside, a long way across
    /// pass; members on both sides only and a way in the hole do not; a
    /// node on the border. An implicit area: a way whose great-circle edge
    /// runs through it south of its nodes passes, from a cell apart from it.
    #[test]
    fn rel_area_reads_the_members_near_the_area() {
        use super::super::area::{MEMBER_WAYS_READ, MEMBERS_ALL};
        let m = r#"version="1" timestamp="2020-01-01T00:00:00Z" uid="1" user="a" changeset="1""#;
        let mut nodes: Vec<(usize, f64, f64)> = Vec::new();
        let mut ways: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut rels = String::new();
        let ring = |nodes: &mut Vec<(usize, f64, f64)>,
                    ways: &mut Vec<(usize, Vec<usize>)>,
                    id: usize,
                    s: f64,
                    w: f64,
                    n: f64,
                    e: f64| {
            let ids: Vec<usize> = (0..4).map(|k| id * 10 + k).collect();
            for (k, (la, lo)) in [(s, w), (s, e), (n, e), (n, w)].into_iter().enumerate() {
                nodes.push((ids[k], la, lo));
            }
            ways.push((id, vec![ids[0], ids[1], ids[2], ids[3], ids[0]]));
        };
        // the area: 48.8-48.9 N, 2.3-2.4 E with a hole 48.84-48.86 N, 2.34-2.36 E
        ring(&mut nodes, &mut ways, 901, 48.80, 2.30, 48.90, 2.40);
        ring(&mut nodes, &mut ways, 902, 48.84, 2.34, 48.86, 2.36);
        rels += &relation(
            900,
            &[("way", 901), ("way", 902)],
            &[("type", "multipolygon"), ("name", "Square")],
        );
        // the implicit area: closed way 7100, 37.75-37.6 S, 144-146 E
        ring(&mut nodes, &mut ways, 7100, -37.75, 144.0, -37.60, 146.0);
        // 300 short ways far away
        for i in 0..300 {
            nodes.push((20_000 + 2 * i, 40.0 + i as f64 * 0.01, 20.0));
            nodes.push((20_001 + 2 * i, 40.0 + i as f64 * 0.01, 20.005));
            ways.push((5000 + i, vec![20_000 + 2 * i, 20_001 + 2 * i]));
        }
        let pt = [
            (101, 48.82, 2.32),
            (102, 48.82, 2.0),
            (103, 48.82, 2.7),
            (104, 48.0, 2.0),
            (105, 49.5, 3.0),
            (106, 48.849, 2.349),
            (107, 48.851, 2.351),
            (108, 49.5, 2.35),
            (109, 48.80, 2.35),
            (110, 40.0, 20.0),
            (111, 48.85, -10.0),
            (112, 48.85, 15.0),
            (113, -37.30, 135.0),
            (114, -37.30, 155.0),
            (115, -38.5, 145.0),
            (116, 48.81, 2.31),
            (117, 48.815, 2.315),
        ];
        nodes.extend(pt);
        for (id, nds) in [
            (7001, vec![102, 103]),
            (7002, vec![106, 107]),
            (7003, vec![116, 117]),
            (7005, vec![111, 112]),
            (7006, vec![113, 114]),
        ] {
            ways.push((id, nds));
        }
        let far = |from: usize, to: usize| (from..to).map(|i| ("way", i)).collect::<Vec<_>>();
        let with = |mut v: Vec<(&'static str, usize)>, more: &[(&'static str, usize)]| {
            v.extend_from_slice(more);
            v
        };
        let route = [("type", "route")];
        rels += &relation(1, &with(far(5000, 5100), &[("node", 101)]), &route);
        rels += &relation(2, &with(far(5100, 5200), &[("way", 7001)]), &route);
        rels += &relation(
            3,
            &with(far(5200, 5210), &[("node", 104), ("node", 105)]),
            &route,
        );
        rels += &relation(4, &[("way", 7002), ("node", 108)], &route);
        rels += &relation(5, &[("node", 109), ("node", 110)], &route);
        rels += &relation(6, &[("way", 7005)], &route);
        rels += &relation(7, &[("way", 7006), ("node", 115)], &route);
        rels += &relation(8, &with(far(5210, 5300), &[("way", 7003)]), &route);
        let mut x =
            String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<osm version=\"0.6\">\n");
        nodes.sort_by_key(|n| n.0);
        for (id, la, lo) in &nodes {
            x += &format!("<node id=\"{id}\" lat=\"{la:.7}\" lon=\"{lo:.7}\" {m}/>\n");
        }
        ways.sort_by_key(|w| w.0);
        for (id, nds) in &ways {
            let nds: String = nds.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
            x += &format!("<way id=\"{id}\" {m}>{nds}</way>\n");
        }
        x += &rels.replace("{m}", m);
        x += "</osm>\n";
        let (db, dir) = osm_db("rel-area", &x);
        crate::update::areas::make_areas(&db).unwrap();
        let ids = |q: &str, all: bool| {
            MEMBERS_ALL.set(all);
            MEMBER_WAYS_READ.set(0);
            let out = output(&db, q);
            MEMBERS_ALL.set(false);
            let ids: Vec<usize> = out
                .lines()
                .filter_map(|l| l.strip_prefix("relation\t"))
                .map(|i| i.parse().unwrap())
                .collect();
            (ids, MEMBER_WAYS_READ.get())
        };
        let q = "[out:csv(::type,::id;false)];area[name=Square]->.a;rel(area.a);out ids;";
        let (near, read) = ids(q, false);
        let (all, read_all) = ids(q, true);
        assert_eq!(near, all);
        for id in [1, 2, 6, 8] {
            assert!(near.contains(&id), "{id}: {near:?}");
        }
        for id in [3, 4, 7] {
            assert!(!near.contains(&id), "{id}: {near:?}");
        }
        // the ways near the area, not the 200 far ones of the relations a
        // node does not decide
        assert!(read < 10 && read_all > 200, "{read} {read_all}");
        // with a tag filter, and with nwr
        for q in [
            "[out:csv(::type,::id;false)];area[name=Square]->.a;rel(area.a)[type=route];out ids;",
            "[out:csv(::type,::id;false)];area[name=Square]->.a;nwr(area.a);out ids;",
        ] {
            assert_eq!(ids(q, false).0, ids(q, true).0, "{q}");
        }
        let q = "[out:csv(::type,::id;false)];way(7100);rel(area);out ids;";
        let (near, read) = ids(q, false);
        assert_eq!(near, vec![7]);
        assert_eq!((near, read), (ids(q, true).0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A member node in a tile inside the area as a whole decides a relation
    /// without its position, with the answers of reading every member: a
    /// triangle, and relations with one node in or around it, one far away
    /// and at times a third.
    #[test]
    fn rel_area_passes_nodes_by_their_tile() {
        use super::super::area::{MEMBER_NODES_READ, MEMBERS_ALL};
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % n
        };
        let mut nodes = String::new();
        let mut node = |id: usize, la: f64, lo: f64| {
            nodes += &format!("<node id=\"{id}\" lat=\"{la:.7}\" lon=\"{lo:.7}\" {{m}}/>\n");
        };
        for (id, la, lo) in [
            (1, 47.0, 9.0),
            (2, 47.0, 9.3),
            (3, 47.2, 9.1),
            (4, 40.0, 20.0),
        ] {
            node(300_000 + id, la, lo);
        }
        let ways = "<way id=\"9001\" {m}><nd ref=\"300001\"/><nd ref=\"300002\"/><nd ref=\"300003\"/><nd ref=\"300001\"/></way>\n";
        let mut rels = relation(
            900,
            &[("way", 9001)],
            &[("type", "multipolygon"), ("name", "Triangle")],
        );
        for i in 0..600 {
            let mut at = || {
                (
                    46.98 + rnd(2400) as f64 * 1e-4,
                    8.98 + rnd(3400) as f64 * 1e-4,
                )
            };
            for id in [301_000 + i, 302_000 + i] {
                let (la, lo) = at();
                node(id, la, lo);
            }
            let mut members = vec![("node", 300_004), ("node", 301_000 + i)];
            if i % 3 == 0 {
                members.push(("node", 302_000 + i));
            }
            rels += &relation(1000 + i, &members, &[("type", "route")]);
        }
        let (db, dir) = osm_db("rel-tiles", &grid_osm_with(&nodes, ways, &rels));
        crate::update::areas::make_areas(&db).unwrap();
        let run = |all: bool| {
            MEMBERS_ALL.set(all);
            let q =
                "[out:csv(::id;false)];area[name=Triangle]->.a;rel[type=route](area.a);out ids;";
            let out = output(&db, q);
            MEMBERS_ALL.set(false);
            (out, MEMBER_NODES_READ.get())
        };
        let ((near, read), (all, read_all)) = (run(false), run(true));
        assert_eq!(near, all);
        let found = near.lines().count();
        assert!((200..500).contains(&found), "{found}");
        assert!(read < read_all / 2 && read > 20, "{read} {read_all}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The implicit area of a closed way across the antimeridian lies at
    /// both ends of the key space, outside the box of its vertices: the
    /// nodes, ways and relations in it are found, at both ends. A ring
    /// around a pole (one edge across the antimeridian) holds the tile rows
    /// north of it. `node(area)` of each way agrees with `is_in` at every
    /// node, and with a DB area in the set (more than 32 rectangles) the
    /// answer is the union of the answers of each.
    #[test]
    fn implicit_areas_across_the_antimeridian() {
        let m = r#"version="1" timestamp="2020-01-01T00:00:00Z" uid="1" user="a" changeset="1""#;
        let mut nodes: Vec<(usize, f64, f64)> = Vec::new();
        let mut ways: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut ring = |id: usize, pts: &[(f64, f64)], nodes: &mut Vec<(usize, f64, f64)>| {
            let ids: Vec<usize> = (0..pts.len()).map(|k| id * 10 + k).collect();
            for (k, (la, lo)) in pts.iter().enumerate() {
                nodes.push((ids[k], *la, *lo));
            }
            ways.push((id, ids.iter().chain(&ids[..1]).copied().collect()));
        };
        // 10.0-10.1 N, from 179.5 E across the antimeridian to 179.5 W
        ring(
            101,
            &[(10.0, 179.5), (10.0, -179.5), (10.1, -179.5), (10.1, 179.5)],
            &mut nodes,
        );
        // around the south pole and the north pole: the edge 45 E - 160 W is 155 degrees wide across the antimeridian
        ring(
            102,
            &[(-89.5, -5.0), (-89.5, 45.0), (-89.5, -160.0)],
            &mut nodes,
        );
        ring(
            103,
            &[(89.5, -5.0), (89.5, 45.0), (89.5, -160.0)],
            &mut nodes,
        );
        // the DB area: 30-32 N, 30-32 E (400 block tiles)
        ring(
            900,
            &[(30.0, 30.0), (30.0, 32.0), (32.0, 32.0), (32.0, 30.0)],
            &mut nodes,
        );
        let pt = [
            (1, 10.05, 179.75),
            (2, 10.05, -179.75),
            (3, 10.05, 179.999),
            (4, 10.05, -179.999),
            (5, 10.05, 0.0),
            (6, 10.05, 179.0),
            (7, 10.05, -179.0),
            (8, 0.0, 0.0),
            (9, 50.0, 100.0),
            (10, -89.7, 10.0),
            (11, 89.7, 10.0),
            (12, 31.0, 31.0),
            (13, 10.04, 179.7),
            (14, 10.06, 179.8),
            (15, 10.05, 170.0),
            (16, 10.05, 171.0),
        ];
        nodes.extend(pt);
        ways.push((7001, vec![13, 14]));
        ways.push((7002, vec![15, 16]));
        let mut x =
            String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<osm version=\"0.6\">\n");
        nodes.sort_by_key(|n| n.0);
        for (id, la, lo) in &nodes {
            x += &format!("<node id=\"{id}\" lat=\"{la:.7}\" lon=\"{lo:.7}\" {m}/>\n");
        }
        ways.sort_by_key(|w| w.0);
        for (id, nds) in &ways {
            let nds: String = nds.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
            x += &format!("<way id=\"{id}\" {m}>{nds}</way>\n");
        }
        x += &relation(1, &[("node", 2)], &[("type", "route")]).replace("{m}", m);
        x += &relation(2, &[("node", 5)], &[("type", "route")]).replace("{m}", m);
        x += &relation(
            900,
            &[("way", 900)],
            &[("type", "multipolygon"), ("name", "Square")],
        )
        .replace("{m}", m);
        x += "</osm>\n";
        let (db, dir) = osm_db("implicit-anti", &x);
        crate::update::areas::make_areas(&db).unwrap();
        let ids = |q: &str| -> Vec<String> {
            let mut v: Vec<String> = output(&db, &format!("[out:csv(::type,::id;false)];{q}"))
                .lines()
                .map(String::from)
                .collect();
            v.sort();
            v
        };
        let n = |ids: &[usize]| -> Vec<String> {
            let mut v: Vec<String> = ids.iter().map(|i| format!("node\t{i}")).collect();
            v.sort();
            v
        };
        // the nodes of a ring and more
        let with = |w: usize, more: &[usize]| {
            let nds = &ways.iter().find(|x| x.0 == w).unwrap().1;
            n(&nds[1..].iter().chain(more).copied().collect::<Vec<_>>())
        };
        assert_eq!(
            ids("way(101);node(area);out ids;"),
            with(101, &[1, 2, 3, 4, 13, 14])
        );
        let got = ids("way(101);way(area);out ids;");
        assert!(
            got.contains(&"way\t7001".to_string()) && !got.contains(&"way\t7002".to_string()),
            "{got:?}"
        );
        assert_eq!(ids("way(101);rel(area);out ids;"), vec!["relation\t1"]);
        // the poles: is_in says so
        for (w, inside, outside) in [(102, [8, 9, 11], 10), (103, [11, 11, 11], 8)] {
            let got = ids(&format!("way({w});node(area);out ids;"));
            for i in inside {
                assert!(got.contains(&format!("node\t{i}")), "{w} {i} {got:?}");
            }
            assert!(
                !got.contains(&format!("node\t{outside}")),
                "{w} {outside} {got:?}"
            );
        }
        // node(area) of each way and is_in at each node agree
        for w in [101, 102, 103] {
            let got = ids(&format!("way({w});node(area);out ids;"));
            for (i, la, lo) in &nodes {
                let covers =
                    ids(&format!("is_in({la},{lo});out ids;")).contains(&format!("way\t{w}"));
                assert_eq!(
                    got.contains(&format!("node\t{i}")),
                    covers,
                    "way {w} node {i} ({la} {lo})"
                );
            }
        }
        // with the DB area in the set
        let area = ids("area(3600000900);node(area);out ids;");
        assert_eq!(area, with(900, &[12]));
        for w in [101, 102, 103] {
            let mut union = ids(&format!("way({w});node(area);out ids;"));
            union.extend(area.iter().cloned());
            union.sort();
            union.dedup();
            assert_eq!(
                ids(&format!("(way({w});area(3600000900););node(area);out ids;")),
                union,
                "{w}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `is_in` looks up the vertices of the closed ways whose box holds a
    /// point, with the answers of looking them all up: small rings in a
    /// town, wide ones whose edges bulge out of the box of their vertices,
    /// rings across the antimeridian and around a pole; points inside, on
    /// vertices and edges and beside them.
    #[test]
    fn is_in_reads_the_ways_whose_box_holds_a_point() {
        use crate::exec::area::{IS_IN_ALL, IS_IN_WAYS};
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut rings: Vec<Vec<(f64, f64)>> = Vec::new();
        let square = |la: f64, lo: f64, h: f64, w: f64| {
            vec![(la, lo), (la, lo + w), (la + h, lo + w), (la + h, lo)]
        };
        // a town of 40 x 40 houses, and a park and a district around some
        for i in 0..1600 {
            rings.push(square(
                50.0 + (i / 40) as f64 * 0.0005,
                6.0 + (i % 40) as f64 * 0.0005,
                0.0002,
                0.0003,
            ));
        }
        rings.push(square(50.002, 6.002, 0.005, 0.005));
        rings.push(square(49.99, 5.99, 0.02, 0.02));
        // wide ones, also on the southern half
        for (la, w) in [(60.0, 30.0), (45.0, 10.0), (-50.0, 20.0)] {
            rings.push(square(la, -90.0, 0.1, w));
        }
        // across the antimeridian, at it, and around the north pole (the ring
        // around the south pole, which holds nearly everything, is tested above)
        rings.push(vec![
            (10.0, 179.5),
            (10.0, -179.5),
            (10.1, -179.5),
            (10.1, 179.5),
        ]);
        rings.push(vec![
            (20.0, 179.9),
            (20.0, 180.0),
            (20.1, 180.0),
            (20.1, 179.9),
        ]);
        rings.push(vec![
            (20.0, -180.0),
            (20.0, -179.9),
            (20.1, -179.9),
            (20.1, -180.0),
        ]);
        rings.push(vec![(89.5, -5.0), (89.5, 45.0), (89.5, -160.0)]);
        for _ in 0..8 {
            let (la, lo, d) = (
                rnd(1700) as f64 / 10.0 - 85.0,
                rnd(3400) as f64 / 10.0 - 170.0,
                [0.001, 0.1, 2.0][rnd(3) as usize],
            );
            rings.push(
                (0..3 + rnd(4))
                    .map(|_| {
                        (
                            (la + d * rnd(1000) as f64 / 1000.0).min(90.0),
                            (lo + d * rnd(1000) as f64 / 1000.0).min(180.0),
                        )
                    })
                    .collect(),
            );
        }
        let m = r#"version="1" timestamp="2020-01-01T00:00:00Z" uid="1" user="a" changeset="1""#;
        let (mut nodes, mut ways) = (String::new(), String::new());
        for (i, ring) in rings.iter().enumerate() {
            let id = |k: usize| (i + 1) * 10 + k;
            for (k, (la, lo)) in ring.iter().enumerate() {
                nodes += &format!(
                    "<node id=\"{}\" lat=\"{la:.7}\" lon=\"{lo:.7}\" {m}/>\n",
                    id(k)
                );
            }
            let nds: String = (0..=ring.len())
                .map(|k| format!("<nd ref=\"{}\"/>", id(k % ring.len())))
                .collect();
            ways += &format!("<way id=\"{}\" {m}>{nds}</way>\n", i + 1);
        }
        let (db, dir) = osm_db(
            "is-in-box",
            &format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<osm version=\"0.6\">\n{nodes}{ways}</osm>\n"
            ),
        );
        let mut points = vec![
            (50.0051, 6.0051),
            (50.0151, 6.0151),
            (10.05, 179.99),
            (10.05, -179.99),
            (20.05, 180.0),
            (20.05, -180.0),
            (90.0, 0.0),
            (-90.0, 0.0),
        ];
        for ring in rings.iter().skip(1598) {
            let (a, b) = (ring[0], ring[1]);
            points.push(a);
            for d in [0.0, 1e-7, -1e-4, 0.05, 0.9] {
                points.push((
                    ((a.0 + b.0) / 2.0 + d).clamp(-90.0, 90.0),
                    (a.1 + b.1) / 2.0,
                ));
            }
        }
        let run = |q: &str| {
            IS_IN_ALL.set(true);
            let want = output(&db, &format!("[out:csv(::type,::id;false)];{q}"));
            let near = IS_IN_WAYS.get();
            IS_IN_ALL.set(false);
            assert_eq!(
                output(&db, &format!("[out:csv(::type,::id;false)];{q}")),
                want,
                "{q}"
            );
            (want.lines().count(), near, IS_IN_WAYS.get())
        };
        let mut found = 0;
        for (la, lo) in &points {
            found += run(&format!("is_in({la:.7},{lo:.7});out ids;")).0;
        }
        assert!(found > 25, "{found}");
        // in a house, the park and the district
        let (n, near, read) = run("is_in(50.0051,6.0051);out ids;");
        assert!(n == 3 && near > 100 && read < 10, "{n} {near} {read}");
        // many points at once
        run("node(20.0,-180.0,90.0,180.0);is_in;out ids;");
        let (n, near, read) = run("node(50.0,6.0,50.0021,6.0021);is_in;out ids;");
        assert!(n >= 25 && near > 2 * read, "{n} {near} {read}");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Node statements with a key=value filter and an anchored regex read
    /// the index of the one with fewer entries, globally and in a region,
    /// with the answers of testing the regex on the nodes of the key=value
    /// filter.
    #[test]
    fn most_selective_takes_an_anchored_regex() {
        let (db, dir) = tagged_grid("selective");
        let c = "[out:csv(::type,::id;false)];";
        // place=townland: 10 nodes named Alpha8, Alpha48, ..., Alpha368;
        // names starting with Alpha12: 4, with Alpha: 100
        let cases = [
            (
                "[\"place\"=\"townland\"]",
                "[\"name\"~\"^Alpha12\"]",
                Some(true),
            ),
            (
                "[\"place\"=\"townland\"]",
                "[\"name\"~\"^(Alpha128|Beta)$\"]",
                None,
            ),
            (
                "[\"place\"=\"townland\"]",
                "[\"name\"~\"^Alpha\"]",
                Some(false),
            ),
            (
                "[\"place\"=\"townland\"]",
                "[\"name\"~\"^ALPHA12\",i]",
                None,
            ),
            (
                "[\"place\"=\"townland\"]",
                "[\"name\"~\"Alpha12\"]",
                Some(false),
            ),
        ];
        for (eq, re, regex) in cases {
            for region in ["", "(48.849,2.349,48.851,2.351)"] {
                let reference =
                    output(&db, &format!("{c}node{eq}{region}->.a;node.a{re};out ids;"));
                for q in [
                    format!("{c}node{eq}{re}{region};out ids;"),
                    format!("{c}node{re}{eq}{region};out ids;"),
                ] {
                    PROBE.set(None);
                    assert_eq!(output(&db, &q), reference, "{q}");
                    if let Some(regex) = regex {
                        assert_eq!(
                            PROBE.take().is_some_and(|p| p.starts_with("Regex")),
                            regex,
                            "{q}"
                        );
                    }
                }
            }
        }
        assert_eq!(
            output(
                &db,
                &format!("{c}node[\"place\"=\"townland\"][\"name\"~\"^Alpha12\"];out ids;")
            ),
            "node\t200129\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rare_key_can_seed_an_equality_query() {
        let nodes = concat!(
            "<node id=\"300001\" lat=\"10\" lon=\"10\" {m}><tag k=\"kind\" v=\"common\"/><tag k=\"special\" v=\"a\"/></node>",
            "<node id=\"300002\" lat=\"10\" lon=\"10\" {m}><tag k=\"kind\" v=\"common\"/></node>",
            "<node id=\"300003\" lat=\"10\" lon=\"10\" {m}><tag k=\"kind\" v=\"common\"/></node>",
            "<node id=\"300004\" lat=\"10\" lon=\"10\" {m}><tag k=\"special\" v=\"b\"/></node>",
            "<node id=\"300005\" lat=\"10\" lon=\"10\" {m}><tag k=\"kind\" v=\"common\"/></node>",
            "<node id=\"300006\" lat=\"10\" lon=\"10\" {m}><tag k=\"kind\" v=\"common\"/></node>",
        );
        let (db, dir) = osm_db("rare-key", &grid_osm_with(nodes, "", ""));
        let csv = "[out:csv(::type,::id;false)];";
        for filters in [
            "[\"kind\"=\"common\"][\"special\"]",
            "[\"special\"][\"kind\"=\"common\"]",
        ] {
            for region in ["", "(9,9,11,11)"] {
                FIRST.set(None);
                assert_eq!(
                    output(&db, &format!("{csv}node{filters}{region};out ids;")),
                    "node\t300001\n"
                );
                assert!(FIRST.take().is_some_and(|f| f.starts_with("HasKey")));
            }
        }
        for (filters, expected, source) in [
            (r#"["kind"]["special"="a"]"#, "node\t300001\n", "Eq"),
            (r#"["kind"="common"]["absent"]"#, "", "HasKey"),
            (
                r#"["kind"="common"][!"special"]"#,
                "node\t300002\nnode\t300003\nnode\t300005\nnode\t300006\n",
                "Eq",
            ),
        ] {
            FIRST.set(None);
            assert_eq!(
                output(&db, &format!("{csv}node{filters};out ids;")),
                expected,
                "{filters}"
            );
            assert!(
                FIRST.take().is_some_and(|f| f.starts_with(source)),
                "{filters}"
            );
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The other `key=value` filters and anchored regexes keep the
    /// candidates they list too, when their index reads take few enough
    /// steps: the answers of testing the filters on the elements.
    #[test]
    fn index_candidates_intersect() {
        let (db, dir) = tagged_grid("intersect");
        let c = "[out:csv(::type,::id;false)];";
        let cases = [
            ("node", "[\"place\"=\"townland\"]", "[\"name\"~\"^Alpha\"]"),
            (
                "node",
                "[\"place\"=\"town\"]",
                "[\"name\"~\"^(alpha|Beta)\"]",
            ),
            ("node", "[\"place\"=\"village\"]", "[\"name\"=\"Alpha9\"]"),
            (
                "node",
                "[\"place\"=\"village\"]",
                "[\"name\"~\"^Alpha\"][\"place\"=\"village\"]",
            ),
            ("way", "[\"highway\"=\"primary\"]", "[\"name\"=\"Way 3\"]"),
            ("way", "[\"highway\"=\"primary\"]", "[\"name\"~\"^Way 1\"]"),
            ("way", "[\"highway\"=\"service\"]", "[\"name\"=\"Way 3\"]"),
        ];
        let mut both = 0;
        for (t, a, b) in cases {
            for region in ["", "(48.849,2.349,48.851,2.351)"] {
                let reference = output(&db, &format!("{c}{t}{a}{region}->.a;{t}.a{b};out ids;"));
                for q in [
                    format!("{c}{t}{a}{b}{region};out ids;"),
                    format!("{c}{t}{b}{a}{region};out ids;"),
                ] {
                    for narrow in [None, Some(0)] {
                        NARROW.set(narrow);
                        READ.set(0);
                        assert_eq!(output(&db, &q), reference, "{q} {narrow:?}");
                        if narrow.is_none() {
                            assert!(READ.get() < 2, "{q}");
                        }
                        both += (READ.get() >= 2) as usize;
                    }
                    NARROW.set(None);
                }
            }
        }
        assert!(both >= 10, "{both}");
        NARROW.set(Some(0));
        READ.set(0);
        assert_eq!(
            output(
                &db,
                &format!("{c}way[\"highway\"=\"primary\"][\"name\"=\"Way 3\"];out ids;")
            ),
            "way\t4003\n"
        );
        assert_eq!(READ.get(), 2);
        // 10 townland nodes allow 40 steps: the names of the 100 Alpha
        // nodes take more, and only the townland nodes are read
        READ.set(0);
        assert_eq!(
            output(
                &db,
                &format!("{c}node[\"place\"=\"townland\"][\"name\"~\"^Alpha\"];out ids;")
            )
            .lines()
            .count(),
            10
        );
        assert_eq!(READ.get(), 1);
        NARROW.set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Keys and regexes without `^` keep the candidates they list too, on the
    /// planet, in a large and in a small region.
    #[test]
    fn keys_and_regexes_narrow_the_candidates() {
        let m = "{m}";
        // each node in a cell of its own
        let nodes: String = (0..400)
            .map(|k| {
                let tag = |every: usize, key: &str, v: String| match k % every {
                    0 => format!("<tag k=\"{key}\" v=\"{v}\"/>"),
                    _ => String::new(),
                };
                format!(
                    "<node id=\"{}\" lat=\"{:.2}\" lon=\"{:.2}\" {m}><tag k=\"kind\" v=\"{}\"/>{}{}</node>\n",
                    300_000 + k,
                    10.0 + (k / 20) as f64 * 0.01,
                    10.0 + (k % 20) as f64 * 0.01,
                    ["common", "usual"][k % 2],
                    tag(4, "email", format!("mail{k}")),
                    tag(10, "brand", ["Aral", "Shell"][k / 10 % 2].to_string()),
                )
            })
            .collect();
        let (db, dir) = osm_db("narrow-lists", &grid_osm_with(&nodes, "", ""));
        let c = "[out:csv(::type,::id;false)];";
        NARROW.set(Some(0));
        // a small region reads the index, too
        INDEX_STEPS.set(Some(usize::MAX));
        for (first, rest, n) in [
            ("[kind=common]", "[email]", 100),
            ("[kind=common]", "[brand~\"hell\"]", 20),
            ("[kind=usual]", "[brand~\"hell\"]", 0),
            ("[kind=common]", "[brand~\"ral\"]", 20),
            ("[kind=common]", "[email][brand~\"ral\",i]", 20),
            ("[kind]", "[email]", 100),
            ("[kind~\"mon\"]", "[brand]", 40),
            ("[kind~\"^c\"]", "[brand!=Shell][email]", 100),
            // many index steps for few candidates
            ("[brand=Shell]", "[kind]", 20),
        ] {
            for region in ["", "(9,9,11,11)", "(10.045,9,10.095,11)"] {
                let reference = output(
                    &db,
                    &format!("{c}node{first}{region}->.a;node.a{rest};out ids;"),
                );
                if region.len() < 12 {
                    assert_eq!(reference.lines().count(), n, "{first}{rest}");
                }
                for q in [format!("{first}{rest}"), format!("{rest}{first}")] {
                    READ.set(0);
                    let q = format!("{c}node{q}{region};out ids;");
                    assert_eq!(output(&db, &q), reference, "{q}");
                    assert!(READ.get() > 1 || region.len() > 12, "{q}");
                }
            }
        }
        // the keys of an equality filter and of a regex say nothing new
        READ.set(0);
        output(&db, &format!("{c}node[kind][kind=common];out ids;"));
        assert_eq!(READ.get(), 1);
        NARROW.set(None);
        INDEX_STEPS.set(None);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Filters with more entries than `most_selective` counts: the first
    /// whose index read ends within the budget gives the candidates, here
    /// a regex over 30 nodes of one tile before a `key=value` filter over
    /// 300 tiles.
    #[test]
    fn index_candidates_from_the_first_read_to_end() {
        let m = "{m}";
        let mut nodes = String::new();
        for k in 0..300 {
            let rare = if k < 30 {
                format!("<tag k=\"name\" v=\"Rare {k}\"/>")
            } else {
                String::new()
            };
            nodes += &format!(
                "<node id=\"{}\" lat=\"{:.4}\" lon=\"{:.4}\" {m}><tag k=\"kind\" v=\"common\"/>{rare}</node>\n",
                300_000 + k,
                10.0 + (k / 20) as f64 * 0.01,
                10.0 + (k % 20) as f64 * 0.01
            );
        }
        for k in 0..30 {
            nodes += &format!(
                "<node id=\"{}\" lat=\"20.0001\" lon=\"{:.5}\" {m}><tag k=\"kind\" v=\"common\"/><tag k=\"name\" v=\"Rare tile {k}\"/><tag k=\"tile_key\" v=\"{k}\"/></node>\n",
                310_000 + k,
                20.0 + k as f64 * 0.00001
            );
        }
        let (db, dir) = osm_db("first-read", &grid_osm_with(&nodes, "", ""));
        let c = "[out:csv(::type,::id;false)];";
        // counting stops at 10: both filters have more entries. The
        // budgets are 80 and 640 steps: `^Rare tile` takes 60 (30 values,
        // one cell each), the key=value filter 301 (its cells), `^Rare` 120.
        COUNT_CAP.set(Some(10));
        for (re, n, first) in [("^Rare tile", 30, "Regex"), ("^Rare", 60, "Eq")] {
            let reference = output(
                &db,
                &format!("{c}node[\"kind\"=\"common\"]->.a;node.a[\"name\"~\"{re}\"];out ids;"),
            );
            assert_eq!(reference.lines().count(), n);
            for q in [
                format!("node[\"kind\"=\"common\"][\"name\"~\"{re}\"]"),
                format!("node[\"name\"~\"{re}\"][\"kind\"=\"common\"]"),
            ] {
                FIRST.set(None);
                assert_eq!(output(&db, &format!("{c}{q};out ids;")), reference, "{q}");
                assert!(FIRST.take().is_some_and(|f| f.starts_with(first)), "{q}");
            }
        }
        // The key-presence scan also takes 60 steps and wins the same retry.
        FIRST.set(None);
        let reference = output(
            &db,
            &format!(r#"{c}node["kind"="common"]->.a;node.a["tile_key"];out ids;"#),
        );
        assert_eq!(reference.lines().count(), 30);
        assert_eq!(
            output(
                &db,
                &format!(r#"{c}node["kind"="common"]["tile_key"];out ids;"#)
            ),
            reference
        );
        assert!(FIRST.take().is_some_and(|f| f.starts_with("HasKey")));
        COUNT_CAP.set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The list, the regex and the single values; `{}` in `q` stands for the filter.
    fn list_forms(q: &str, key: &str, op: &str, values: &[&str]) -> [String; 3] {
        let quoted: Vec<String> = values.iter().map(|v| format!("\"{v}\"")).collect();
        let list = q.replace("{}", &format!("[\"{key}\"{op}{}]", quoted.join("|")));
        let regex = q.replace(
            "{}",
            &format!(
                "[\"{key}\"{}\"^({})$\"]",
                if op == "=" { "~" } else { "!~" },
                values.join("|")
            ),
        );
        let single: Vec<String> = quoted
            .iter()
            .map(|v| format!("[\"{key}\"{op}{v}]"))
            .collect();
        let single = if op == "=" {
            format!(
                "({});",
                single
                    .iter()
                    .map(|f| q.replace("{}", f))
                    .collect::<String>()
            )
        } else {
            q.replace("{}", &single.concat())
        };
        [list, regex, single]
    }

    #[test]
    fn value_lists_answer_as_the_regex_and_the_union() {
        let ring: String = [464, 466, 526, 524, 464]
            .iter()
            .map(|n| format!("<nd ref=\"{n}\"/>"))
            .collect();
        let rels = relation(
            50,
            &[("way", 5000)],
            &[("type", "boundary"), ("name", "Quarter")],
        ) + &relation(51, &[("way", 1015), ("node", 200_008)], &[("route", "bus")])
            + &relation(52, &[("node", 200_009)], &[("route", "tram")])
            + &relation(53, &[("node", 1)], &[("route", "bus")]);
        let (db, dir) = tagged_grid_with(
            "value-lists",
            &format!("<way id=\"5000\" {{m}}>{ring}</way>\n"),
            &rels,
        );
        crate::update::areas::make_areas(&db).unwrap();
        let notes: Vec<String> = (0..60)
            .map(|k| format!("far away from the grid, number {}", k * 333))
            .collect();
        let notes: Vec<&str> = notes.iter().map(|s| s.as_str()).collect();
        let places = &["town", "village", "absent"][..];
        let small = "(48.849,2.349,48.851,2.351)";
        // statement, key, operator, values, elements (0: only that the forms agree)
        let cases: Vec<(String, &str, &str, &[&str], usize)> = vec![
            ("node{};".into(), "place", "=", places, 20),
            (format!("node{{}}{small};"), "place", "=", places, 0),
            ("node{}(-80,-170,80,170);".into(), "place", "=", places, 20),
            (
                "nwr{}(48,2,49,3);".into(),
                "highway",
                "=",
                &["primary", "secondary"],
                14,
            ),
            ("node(area:3600000050){};".into(), "place", "=", places, 10),
            (
                "node{}(around:150,48.85,2.35);".into(),
                "place",
                "=",
                places,
                0,
            ),
            (
                "node{}(poly:\"48.848 2.348 48.852 2.348 48.852 2.352\");".into(),
                "place",
                "=",
                places,
                0,
            ),
            (
                "rel{}(around:500,48.85,2.35);".into(),
                "route",
                "=",
                &["bus", "tram"],
                2,
            ),
            ("area{};".into(), "name", "=", &["Quarter", "Half"], 1),
            ("node{};".into(), "note", "=", &notes, 60),
            (
                "node{}(10.0,10.0,10.3,10.3);".into(),
                "note",
                "=",
                &notes,
                0,
            ),
            (
                "node{}[\"name\"=\"Gamma7\"];".into(),
                "place",
                "=",
                places,
                1,
            ),
            (
                "node[\"name\"=\"alpha9\"]{};".into(),
                "place",
                "=",
                places,
                1,
            ),
            (
                "node{}[\"name\"~\"^Gamma\"];".into(),
                "place",
                "=",
                places,
                10,
            ),
            (
                "node{}[\"name\"~\"amma\"];".into(),
                "place",
                "=",
                places,
                10,
            ),
            (
                format!("node{{}}[\"name\"~\"^GAMMA\",i]{small};"),
                "place",
                "=",
                places,
                0,
            ),
            ("node{}[\"name\"];".into(), "place", "=", places, 20),
            ("node{}[!\"name\"];".into(), "place", "=", places, 0),
            (
                "node[\"place\"]{};".into(),
                "name",
                "=",
                &["Gamma7", "Alpha8", "Beta2"],
                2,
            ),
            (
                "node{}[\"name\"=\"Gamma7\"|\"alpha9\"|\"Beta2\"];".into(),
                "place",
                "=",
                places,
                2,
            ),
            (
                "way{}[\"name\"=\"Way 3\"|\"Way 4\"|\"Way 5\"];".into(),
                "highway",
                "=",
                &["primary", "service"],
                2,
            ),
            ("node.named{};".into(), "place", "=", places, 20),
            (format!("node{{}}{small};"), "place", "!=", places, 0),
            (
                "way[\"highway\"]{};".into(),
                "highway",
                "!=",
                &["residential", "primary", "service"],
                7,
            ),
            ("node[\"name\"]{};".into(), "place", "!=", places, 380),
            ("node[\"place\"]{};".into(), "place", "!=", places, 10),
        ];
        for (q, key, op, values, n) in &cases {
            let run = |q: &str| {
                output(
                    &db,
                    &format!("[out:csv(::type,::id;false)];node[\"name\"]->.named;{q}out ids;"),
                )
            };
            let [list, regex, single] = list_forms(q, key, op, values);
            let reference = run(&regex);
            assert!(!reference.is_empty() || list.contains("[!"), "{q}");
            assert!(
                *n == 0 || reference.lines().count() == *n,
                "{q} {key}: {reference}"
            );
            assert_eq!(run(&single), reference, "{single}");
            for (narrow, cap) in [
                (None, None),
                (Some(0), None),
                (None, Some(2)),
                (Some(0), Some(2)),
            ] {
                NARROW.set(narrow);
                COUNT_CAP.set(cap);
                assert_eq!(run(&list), reference, "{list} {narrow:?} {cap:?}");
                NARROW.set(None);
                COUNT_CAP.set(None);
            }
        }
        FIRST.set(None);
        output(&db, "node[place=village|town];out ids;");
        assert_eq!(
            FIRST.take().as_deref(),
            Some("Eq(\"place\", [\"town\", \"village\"])")
        );
        let weak = |f: &str| {
            let r = crate::exec::run(
                &db,
                &format!("way[highway!={f}];out ids;"),
                Vec::new(),
                &crate::exec::RunOptions::default(),
            );
            String::from_utf8(r.map(|p| p.w).unwrap_or_default())
                .unwrap()
                .contains("Filters too weak")
        };
        assert!(weak("x") && weak("x|y") && !weak("primary") && !weak("x|primary"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[!~"^(a|b)$"]` gives the elements of `[!a][!b]`, wherever the
    /// candidates come from.
    #[test]
    fn no_key_matches_answers_as_absent_keys() {
        let (db, dir) = tagged_grid_with(
            "no-key",
            "",
            &(relation(
                50,
                &[("node", 1)],
                &[("route", "bus"), ("name:en", "Line 1")],
            ) + &relation(51, &[("node", 2)], &[("name", "Line 2")])),
        );
        let small = "(48.849,2.349,48.851,2.351)";
        // the statement, regex, keys, elements (0: only that the forms agree)
        for (q, re, keys, n) in [
            ("node[\"name\"]{};", "^place$", &["place"][..], 370),
            ("node[\"name\"]{};", "lac", &["place"], 370),
            (
                "node[\"place\"]{};",
                "^(note|highway)$",
                &["note", "highway"],
                30,
            ),
            ("node[\"place\"]{};", "^na", &["name"], 0),
            ("node[\"name\"=\"Gamma7\"]{};", "^place$", &["place"], 0),
            ("node.named{};", "^pl", &["place"], 370),
            ("way[\"highway\"]{};", "^name", &["name"], 0),
            ("rel{};", "^name$", &["name"], 1),
            ("rel{};", ":en$", &["name:en"], 1),
            (
                "node{}(48.849,2.349,48.851,2.351);",
                "^(name|place)$",
                &["name", "place"],
                0,
            ),
            ("nwr{}(around:150,48.85,2.35);", "^name", &["name"], 0),
        ] {
            let run = |f: &str| {
                output(
                    &db,
                    &format!(
                        "[out:csv(::type,::id;false)];node[\"name\"]->.named;{}out ids;",
                        q.replace("{}", f)
                    ),
                )
            };
            let absent = run(&keys
                .iter()
                .map(|k| format!("[!\"{k}\"]"))
                .collect::<String>());
            assert!(n == 0 || absent.lines().count() == n, "{q} {re}: {absent}");
            assert_eq!(run(&format!("[!~\"{re}\"]")), absent, "{q} {re}");
        }
        // the elements with a matching key are the others
        let count = |f: &str| {
            output(
                &db,
                &format!("[out:csv(::id;false)];node{f}{small};out ids;"),
            )
            .lines()
            .count()
        };
        assert!(count("[!~\"^na\"]") > 0 && count("[~\"^na\"~\".\"]") > 0);
        assert_eq!(count("[!~\"^na\"]") + count("[~\"^na\"~\".\"]"), count(""));
        // alone: refused as [!k] is while no element has such a key
        let weak = |f: &str| {
            let r = crate::exec::run(
                &db,
                &format!("way{f};out ids;"),
                Vec::new(),
                &crate::exec::RunOptions::default(),
            );
            String::from_utf8(r.map(|p| p.w).unwrap_or_default())
                .unwrap()
                .contains("Filters too weak")
        };
        assert!(
            weak("[!absent]")
                && weak("[!~\"^absent\"]")
                && !weak("[!highway]")
                && !weak("[!~\"^high\"]")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_values() {
        let node = |id: usize, tags: &str| {
            format!(
                "<node id=\"{id}\" lat=\"10\" lon=\"10\" {{m}}>{tags}<tag k=\"kind\" v=\"test\"/></node>\n"
            )
        };
        let nodes = node(300_001, "<tag k=\"k\" v=\"\"/>")
            + &node(300_002, "<tag k=\"k\" v=\"x\"/>")
            + &node(300_003, "<tag k=\"k\" v=\"y\"/>")
            + &node(300_004, "");
        let (db, dir) = osm_db("empty-values", &grid_osm_with(&nodes, "", ""));
        for (f, ids) in [
            ("[k=\"\"]", "1"),
            ("[k=\"\"|x]", "1 2"),
            ("[k!=\"\"]", "2 3 4"),
            ("[k!=\"\"|x]", "3 4"),
            ("[k]", "1 2 3"),
            ("[k~\"\"]", "1 2 3"),
            ("[k][k!=\"\"]", "2 3"),
            ("[k~\"^$\"]", "1"),
        ] {
            for q in [
                "node{}[kind=test];",
                "node{}(9,9,11,11);",
                "node(id:300001,300002,300003,300004){};",
                "node(around:10,10,10){};",
                "node[kind]->.a;node.a{};",
            ] {
                let out = output(
                    &db,
                    &format!("[out:csv(::id;false)];{}out ids;", q.replace("{}", f)),
                );
                assert_eq!(
                    out.lines().map(|l| &l[5..]).collect::<Vec<_>>().join(" "),
                    ids,
                    "{q} {f}"
                );
            }
        }
        assert_eq!(
            output(&db, "[out:csv(::id;false)];node[k=\"\"];out ids;"),
            "300001\n"
        );
        assert_eq!(
            output(
                &db,
                "[out:csv(::id;false)];node[k=x];node._[k=\"\"];out ids;"
            ),
            ""
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn value_lists_of_long_values() {
        // two values with the same index entry
        let part = |s: &str| {
            let mut p = Vec::new();
            crate::store::index_part(s, &mut p);
            p
        };
        let head = "long value ".repeat(20);
        let mut seen = std::collections::HashMap::new();
        let (a, b) = (0..2_000_000u32)
            .find_map(|i| {
                let v = format!("{head}{i}");
                seen.insert(part(&v), i).map(|j| (format!("{head}{j}"), v))
            })
            .unwrap();
        assert!(a != b && part(&a) == part(&b));
        let node = |id: usize, v: &str| {
            format!(
                "<node id=\"{id}\" lat=\"10\" lon=\"10\" {{m}}><tag k=\"k\" v=\"{v}\"/></node>\n"
            )
        };
        let (db, dir) = osm_db(
            "long-values",
            &grid_osm_with(
                &(node(300_001, &a)
                    + &node(300_002, &b)
                    + &node(300_003, "short")
                    + &node(300_004, &format!("{head}x"))),
                "",
                "",
            ),
        );
        let ids = |f: &str| {
            output(
                &db,
                &format!("[out:csv(::id;false)];node[k{f}](9,9,11,11);out ids;"),
            )
            .lines()
            .map(|l| l[4..].to_string())
            .collect::<Vec<_>>()
            .join(" ")
        };
        assert_eq!(ids(&format!("=\"{a}\"|\"{b}\"")), "01 02");
        assert_eq!(ids(&format!("=\"{b}\"|short")), "02 03");
        assert_eq!(ids(&format!("=\"{a}\"|\"{head}\"")), "01");
        assert_eq!(ids(&format!("!=\"{a}\"|short")), "02 04");
        let snap = db.snapshot().unwrap();
        let f = Fetch::new(&snap);
        let t = TagFilter::Eq("k".into(), vec![a, b]);
        assert_eq!(f.tag_candidates(Kind::Node, &t, None).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_value_lists_stop_at_the_limits() {
        let (db, dir) = tagged_grid("long-lists");
        let snap = db.snapshot().unwrap();
        let mut f = Fetch::new(&snap);
        let rects = BBox {
            south: 48.849,
            west: 2.349,
            north: 48.851,
            east: 2.351,
        }
        .rects();
        let ranges = ranges_for(Kind::Node, &rects);
        let list = |n: usize| {
            let mut v: Vec<String> = (0..n)
                .map(|k| format!("absent {k}"))
                .chain(["town".to_string()])
                .collect();
            v.sort_unstable();
            TagFilter::Eq("place".into(), v)
        };
        for r in [None, Some(&ranges[..])] {
            let t = list(100);
            let all = f.tag_candidates(Kind::Node, &t, r).unwrap();
            assert_eq!(
                all,
                f.tag_candidates(
                    Kind::Node,
                    &TagFilter::Eq("place".into(), vec!["town".into()]),
                    r
                )
                .unwrap()
            );
            assert!(!all.is_empty());
            assert_eq!(
                f.tag_candidates_bounded(Kind::Node, &t, r, 50).unwrap(),
                None
            );
            assert_eq!(
                f.tag_candidates_bounded(Kind::Node, &t, r, 1000).unwrap(),
                Some(all.clone())
            );
            assert_eq!(f.tag_intersect(Kind::Node, &t, r, &all, 50).unwrap(), None);
            assert_eq!(
                f.tag_intersect(Kind::Node, &t, r, &all, 1000).unwrap(),
                Some(all.clone())
            );
            assert_eq!(f.tag_count_capped(Kind::Node, &t, r, 50).unwrap(), 51);
            assert_eq!(
                f.tag_count_capped(Kind::Node, &t, r, 1000).unwrap(),
                all.len()
            );
            let t = list(100_000);
            f.limits.deadline = Some(std::time::Instant::now());
            let expired = |r: Result<()>| {
                assert!(
                    r.unwrap_err()
                        .downcast_ref::<super::super::fetch::Interrupted>()
                        .is_some()
                )
            };
            expired(f.tag_candidates(Kind::Node, &t, r).map(|_| ()));
            expired(
                f.tag_candidates_in(Kind::Node, &t, r, usize::MAX)
                    .map(|_| ()),
            );
            expired(
                f.tag_candidates_bounded(Kind::Node, &t, r, usize::MAX)
                    .map(|_| ()),
            );
            expired(
                f.tag_intersect(Kind::Node, &t, r, &all, usize::MAX)
                    .map(|_| ()),
            );
            expired(
                f.tag_count_capped(Kind::Node, &t, r, usize::MAX)
                    .map(|_| ()),
            );
            expired(f.tag_exists(Kind::Node, &t).map(|_| ()));
            f.limits.deadline = None;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn value_lists_in_history() {
        let dir = std::env::temp_dir().join(format!(
            "overpass-value-list-history-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let node = |id: usize, version: usize, date: &str, place: &str| {
            format!(
                "<node id=\"{id}\" lat=\"10.00{id}\" lon=\"10\" version=\"{version}\" timestamp=\"{date}T00:00:00Z\" uid=\"1\" user=\"a\" changeset=\"1\"><tag k=\"place\" v=\"{place}\"/><tag k=\"name\" v=\"N{id}\"/></node>\n"
            )
        };
        let old: String = [
            (1, "town"),
            (2, "village"),
            (3, "hamlet"),
            (4, "town"),
            (5, "city"),
            (6, "village"),
        ]
        .iter()
        .map(|(id, p)| node(*id, 1, "2020-01-01", p))
        .collect();
        let new: String = [(1, "city"), (2, "town"), (3, "town")]
            .iter()
            .map(|(id, p)| node(*id, 2, "2021-01-01", p))
            .collect();
        let (osm, osc) = (dir.join("in.osm"), dir.join("in.osc"));
        std::fs::write(&osm, format!("<osm version=\"0.6\">{old}</osm>")).unwrap();
        std::fs::write(
            &osc,
            format!(
                "<osmChange version=\"0.6\"><modify>{new}</modify><delete>{}</delete></osmChange>",
                node(4, 2, "2021-01-01", "town")
            ),
        )
        .unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        let mut report = crate::import::ImportReport::default();
        crate::import::import_file_with(
            &db,
            &osm,
            &crate::import::ImportOptions {
                attic: true,
                ..Default::default()
            },
            &mut report,
        )
        .unwrap();
        crate::import::import_file(&db, &osc, &mut report).unwrap();
        crate::import::set_base_timestamp(&db, Some("2021-06-01T00:00:00Z"), &report).unwrap();
        let (then, now) = ("2020-06-01T00:00:00Z", "2021-02-01T00:00:00Z");
        let csv = "out:csv(::id;false)";
        let box_ = "(9,9,11,11)";
        for region in ["", box_] {
            let q = format!("node{{}}{region};");
            let forms = list_forms(&q, "place", "=", &["town", "village"]);
            let settings = [
                format!("[{csv}]"),
                format!("[{csv}][date:\"{now}\"]"),
                format!("[{csv}][date:\"{then}\"]"),
                format!("[out:xml][adiff:\"{then}\",\"{now}\"]"),
                format!("[out:xml][diff:\"{then}\",\"{now}\"]"),
            ];
            for (s, ids) in settings.iter().zip([
                Some("2\n3\n6\n"),
                Some("2\n3\n6\n"),
                Some("1\n2\n4\n6\n"),
                None,
                None,
            ]) {
                let out: Vec<String> = forms
                    .iter()
                    .map(|f| output(&db, &format!("{s};{f}out meta;")))
                    .collect();
                assert_eq!((&out[0], &out[0]), (&out[1], &out[2]), "{s} {region}");
                match ids {
                    Some(ids) => assert_eq!(out[0], ids, "{s} {region}"),
                    None => assert!(out[0].contains("<action"), "{}", out[0]),
                }
            }
            let retro = format!("[{csv}];retro(\"{then}\"){{{}out;}}", forms[0]);
            assert_eq!(output(&db, &retro), "1\n2\n4\n6\n", "{retro}");
            let none =
                format!("[{csv}][date:\"{then}\"];node[name][place!=town|village]{region};out;");
            assert_eq!(output(&db, &none), "3\n5\n");
            MANY.set(Some(0));
            assert_eq!(
                output(
                    &db,
                    &format!("[{csv}][date:\"{then}\"];node[name][place~\"town\"]{region};out;")
                ),
                "1\n4\n"
            );
            MANY.set(None);
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Candidates from the tag index with further tag filters: the
    /// elements that pass all of them, whether or not the chunks hold the
    /// values these need (`at_tagged`).
    #[test]
    fn index_candidates_tested_on_their_tags_first() {
        let (db, dir) = tagged_grid("tags-first");
        let c = "[out:csv(::type,::id;false)];";
        let cases = [
            ("node", "[\"place\"=\"town\"]", "[\"name\"~\"lpha\"]"),
            ("node", "[\"place\"=\"town\"]", "[\"name\"~\"Zürich\"]"),
            (
                "node",
                "[\"place\"=\"village\"]",
                "[\"name\"~\"(alpha|Beta)\"]",
            ),
            ("node", "[\"place\"]", "[\"name\"~\"AMMA1\",i]"),
            ("node", "[\"place\"]", "[\"name\"!~\"^Alpha\"]"),
            ("node", "[\"name\"~\"^Alpha\"]", "[!\"place\"]"),
            ("node", "[\"name\"~\"^Alpha\"]", "[\"place\"!=\"town\"]"),
            (
                "node",
                "[\"note\"~\"^far away\"]",
                "[\"note\"~\"number 1999\"]",
            ),
            ("node", "[\"note\"~\"^far away\"]", "[\"note\"~\".*1999$\"]"),
            ("way", "[\"highway\"=\"secondary\"]", "[\"name\"~\"y 1\"]"),
            (
                "way",
                "[\"highway\"]",
                "[\"name\"~\"Way\"][\"highway\"!=\"service\"]",
            ),
            ("way", "[\"highway\"=\"primary\"]", "[~\"^na\"~\"^Way\"]"),
            ("way", "[\"highway\"=\"primary\"]", "[\"name\"]"),
        ];
        // no other list narrows the candidates before
        NARROW.set(Some(usize::MAX));
        for (t, a, b) in cases {
            for region in ["", "(48.849,2.349,48.851,2.351)", "(48.0,2.0,49.0,3.0)"] {
                let reference = output(&db, &format!("{c}{t}{a}{region}->.a;{t}.a{b};out ids;"));
                let q = format!("{c}{t}{a}{b}{region};out ids;");
                TESTED_FIRST.set(0);
                assert_eq!(output(&db, &q), reference, "{q}");
                // in the small region a key filter alone has the region decoded
                assert!(TESTED_FIRST.get() > 0 || !region.is_empty(), "{q}");
            }
        }
        NARROW.set(None);
        // place=town: the 10 nodes named Gamma7, Gamma47, ..., Gamma367;
        // village: alpha9, alpha49, ...; townland: Alpha8, Alpha48, ...
        let count = |q: &str| output(&db, &format!("{c}{q};out ids;")).lines().count();
        assert_eq!(count("node[\"place\"=\"town\"][\"name\"~\"lpha\"]"), 0);
        assert_eq!(
            count("node[\"place\"=\"village\"][\"name\"~\"(alpha|Beta)\"]"),
            10
        );
        assert_eq!(count("node[\"place\"][\"name\"~\"AMMA1\",i]"), 2);
        assert_eq!(
            count("node[\"note\"~\"^far away\"][\"note\"~\".*1999$\"]"),
            2
        );
        assert_eq!(count("way[\"highway\"=\"secondary\"][\"name\"~\"y 1\"]"), 5);
        assert_eq!(
            output(
                &db,
                &format!("{c}node[\"note\"~\"^far away\"][\"note\"~\"number 1999$\"];out ids;")
            ),
            "node\t301999\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Where the candidate path of relation `around` starts: the index for
    /// a key=value filter or an anchored regex, the cells of the region for
    /// other tag filters (an unanchored regex would walk every value of its
    /// key), and when the index scan takes more steps than there may be
    /// candidates.
    #[test]
    fn rel_around_candidates_from_cells() {
        let names: Vec<String> = (0..300).map(|k| format!("L{k}")).collect();
        let mut rels = [
            relation(
                1,
                &[("way", 1015)],
                &[("route", "bus"), ("name", "Line one")],
            ),
            relation(
                2,
                &[("node", 466)],
                &[("route", "tram"), ("name", "Tram one")],
            ),
            relation(
                3,
                &[("way", 1000)],
                &[("route", "bus"), ("name", "Far line")],
            ),
        ]
        .concat();
        // names starting with L far from the centre
        for (k, n) in names.iter().enumerate() {
            rels += &relation(100 + k, &[("node", 1 + k % 30)], &[("name", n.as_str())]);
        }
        let (db, dir) = grid_db("cells", &rels);
        let c = "[out:csv(::id;false)];";
        let near = "(around:500,48.85,2.35)";
        // query, where the candidates come from, ids
        let cases: &[(&str, &str, &[&str])] = &[
            ("relation[\"name\"~\"one\"]", "cells", &["1", "2"]),
            ("relation[\"name\"~\"ONE\",i]", "cells", &["1", "2"]),
            ("relation[\"name\"]", "cells", &["1", "2"]),
            ("relation[\"name\"~\"^Line\"]", "tags", &["1"]),
            ("relation[\"name\"~\"^L\"]", "cells", &["1"]),
            ("relation[\"route\"=\"bus\"]", "tags", &["1"]),
        ];
        for (q, from, ids) in cases {
            let q = format!("{c}{q}{near};out ids;");
            let (out, did) = both_ways(&db, &q);
            assert_eq!(
                (did, CANDIDATES_FROM.get()),
                (Some("answered"), Some(*from)),
                "{q}"
            );
            assert_eq!(
                out,
                ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{q}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// The candidate path of relation `poly` gives the answers of the
    /// member path: nodes on edges and corners of the polygon, ways that
    /// cross it between their nodes or touch it in one point, missing
    /// nodes, with `around` and a bbox.
    #[test]
    fn rel_poly_candidates_match_member_path() {
        let rels = [
            relation(1, &[("way", 1015)], &[("route", "bus")]),
            relation(2, &[("node", 466)], &[("route", "tram")]),
            relation(3, &[("way", 1000)], &[("route", "bus")]),
            relation(4, &[("way", 3001), ("node", 1)], &[("route", "bus")]),
            relation(5, &[("relation", 1)], &[("route", "bus")]),
            // a node of the dense centre at 48.84105 2.34105
            relation(
                6,
                &[("node", 102_010)],
                &[("type", "multipolygon"), ("building", "yes")],
            ),
            relation(7, &[("way", 2015), ("way", 1000)], &[("landuse", "grass")]),
            // grid nodes at 48.84 2.344 and 48.84 2.34
            relation(8, &[("node", 313)], &[("building", "yes")]),
            relation(9, &[("node", 311)], &[("building", "roof")]),
            relation(10, &[("way", 3000)], &[("building", "yes")]),
            relation(11, &[("node", 102_010), ("way", 1015)], &[("site", "yes")]),
        ]
        .concat();
        let (db, dir) = grid_db("poly", &rels);
        let polys = [
            // triangle over the centre
            "48.84 2.34 48.86 2.34 48.86 2.36",
            // square with grid nodes on its edges and corners
            "48.840 2.340 48.840 2.360 48.860 2.360 48.860 2.340",
            // inside one grid cell: dense nodes only
            "48.8405 2.3405 48.8405 2.3415 48.8415 2.3415 48.8415 2.3405",
            // way 1015 crosses it between two of its nodes
            "48.849 2.3505 48.851 2.3505 48.851 2.3515 48.849 2.3515",
            // a corner on node 466: way 1015 touches it in one point
            "48.85 2.35 48.851 2.3505 48.851 2.3495",
        ];
        let c = "[out:csv(::id;false)];";
        for poly in polys {
            let p = format!("(poly:\"{poly}\")");
            // filters, whether the candidate path answers
            let cases = [
                ("relation", false),
                ("relation[\"route\"]", true),
                ("relation[\"route\"=\"bus\"]", true),
                ("relation[\"route\"~\"^(bus|tram)$\"]", true),
                ("relation[\"building\"]", true),
                ("relation[~\"^(building|landuse)$\"~\".\"]", true),
            ];
            for (filters, answered) in cases {
                for q in [
                    format!("{c}{filters}{p};out ids;"),
                    format!("{c}{filters}{p}(around:300,48.85,2.35);out ids;"),
                    format!(
                        "[out:csv(::id;false)][bbox:48.845,2.33,48.86,2.37];{filters}{p};out ids;"
                    ),
                ] {
                    let (_, did) = both_ways(&db, &q);
                    if answered {
                        assert_eq!(did, Some("answered"), "{q}");
                    }
                }
            }
            both_ways(&db, &format!("relation[\"route\"]{p};out geom;"));
        }
        // Only the node lies in the first polygon, only the way crosses the second.
        let q = format!(
            "{c}relation[site](poly:\"{}\")(poly:\"{}\");out ids;",
            polys[2], polys[3]
        );
        for scan in [false, true] {
            MEMBER_SCAN.set(scan);
            let (ids, path) = both_ways(&db, &q);
            MEMBER_SCAN.set(false);
            assert_eq!(path, Some("answered"));
            assert_eq!(
                MEMBERS_FROM.get(),
                Some(if scan { "region" } else { "ids" })
            );
            assert_eq!(ids, ["11"]);
        }
        // The way box tests change nothing: every way by its vertices.
        for poly in polys {
            for filters in ["relation", "relation[\"route\"]", "relation[\"building\"]"] {
                let q = format!("{c}{filters}(poly:\"{poly}\");out ids;");
                let with = (run_q(&db, &q, true).0, run_q(&db, &q, false).0);
                WAY_BOXES_OFF.set(true);
                let without = (run_q(&db, &q, true).0, run_q(&db, &q, false).0);
                WAY_BOXES_OFF.set(false);
                assert_eq!(with, without, "{q}");
            }
        }
        // Nor do the relation box tests, or members picked out of the
        // region in place of lookups by id.
        for poly in polys {
            for filters in [
                "relation",
                "relation[\"route\"]",
                "relation[\"building\"]",
                "relation[\"route\"](around:300,48.85,2.35)",
            ] {
                let q = format!("{c}{filters}(poly:\"{poly}\");out ids;");
                let plain = both_ways(&db, &q).0;
                for (boxes_off, scan) in [(true, false), (false, true), (true, true)] {
                    REL_BOXES_OFF.set(boxes_off);
                    MEMBER_SCAN.set(scan);
                    let (out, _) = both_ways(&db, &q);
                    REL_BOXES_OFF.set(false);
                    MEMBER_SCAN.set(false);
                    assert_eq!(out, plain, "{q} {boxes_off} {scan}");
                }
            }
        }
        let ids = |q: &str| both_ways(&db, &format!("{c}{q}")).0;
        assert_eq!(
            ids(&format!(
                "relation[building](poly:\"{}\");out ids;",
                polys[1]
            )),
            ["6", "8", "10"]
        );
        assert_eq!(
            ids(&format!(
                "relation[building](poly:\"{}\");out ids;",
                polys[2]
            )),
            ["6"]
        );
        assert_eq!(
            ids(&format!("relation[route](poly:\"{}\");out ids;", polys[3])),
            ["1"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A way 200 degrees wide is taken across the antimeridian by the
    /// polygon and bbox tests: every path finds it at 175 degrees east, where
    /// its nodes are not, and none finds a way of two edges of 95 degrees
    /// there. The polygons: a small one (candidate and member paths) and one
    /// larger than they take.
    #[test]
    fn ways_across_the_antimeridian_on_every_path() {
        let m = "{m}";
        let node = |id: usize, lat: f64, lon: f64| {
            format!("<node id=\"{id}\" lat=\"{lat}\" lon=\"{lon}\" {m}/>\n")
        };
        let nodes = [
            node(300_001, 10.0, -100.0),
            node(300_002, 10.0, 100.0),
            node(300_003, 10.002, -95.0),
            node(300_004, 10.002, 0.0),
            node(300_005, 10.002, 95.0),
        ]
        .concat();
        let way = |id: usize, nds: &[usize]| {
            format!(
                "<way id=\"{id}\" {m}>{}</way>\n",
                nds.iter()
                    .map(|n| format!("<nd ref=\"{n}\"/>"))
                    .collect::<String>()
            )
        };
        let ways = [
            way(4100, &[300_001, 300_002]),
            way(4101, &[300_003, 300_004, 300_005]),
        ]
        .concat();
        let rels = [
            relation(41, &[("way", 4100)], &[("route", "ferry")]),
            relation(42, &[("way", 4101)], &[("route", "ferry")]),
        ]
        .concat();
        let (db, dir) = osm_db("across", &grid_osm_with(&nodes, &ways, &rels));
        let c = "[out:csv(::type,::id;false)];";
        let small = "(poly:\"9.975 174.975 9.975 175.025 10.025 175.025 10.025 174.975\")";
        let large = "(poly:\"9.5 174.5 9.5 175.5 10.5 175.5 10.5 174.5\")";
        for (f, t, want) in [
            (small, "way", "way\t4100"),
            (small, "rel", "relation\t41"),
            (small, "rel[route=ferry]", "relation\t41"),
            (large, "way", "way\t4100"),
            (large, "rel", "relation\t41"),
            (large, "rel[route=ferry]", "relation\t41"),
            ("(9.5,175,10.5,-175)", "way", "way\t4100"),
            ("(9.5,175,10.5,-175)", "rel", "relation\t41"),
            ("(9.5,175,10.5,-175)", "rel[route=ferry]", "relation\t41"),
            (
                "(9.5,175,10.5,-175)(9.9,170,10.1,-170)",
                "rel",
                "relation\t41",
            ),
        ] {
            let q = format!("{c}{t}{f};out ids;");
            let plain = both_ways(&db, &q).0;
            assert_eq!(plain, [want], "{q}");
            for (boxes_off, scan, near_off) in [
                (true, false, false),
                (false, true, false),
                (true, true, true),
            ] {
                REL_BOXES_OFF.set(boxes_off);
                WAY_BOXES_OFF.set(boxes_off);
                MEMBER_SCAN.set(scan);
                NEAR_GEOMS_OFF.set(near_off);
                let out = both_ways(&db, &q).0;
                REL_BOXES_OFF.set(false);
                WAY_BOXES_OFF.set(false);
                MEMBER_SCAN.set(false);
                NEAR_GEOMS_OFF.set(false);
                assert_eq!(out, plain, "{q} {boxes_off} {scan} {near_off}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ways and relations that a polygon decides by their stored box in
    /// `query_type` (apart: fail, strictly inside: pass) get the answers of
    /// their geometry tests: polygons larger than the relation paths take,
    /// with grid nodes on their edges and corners, edges along grid ways, a
    /// notch, and short ways and relations of a few nodes on both sides.
    #[test]
    fn poly_box_decisions_match_geometry_tests() {
        let m = "{m}";
        let id = |i: usize, j: usize| i * 30 + j + 1;
        let mut ways = String::new();
        let mut rels = String::new();
        let mut k = 0;
        for i in (0..29).step_by(2) {
            for j in (0..29).step_by(3) {
                let nds = [id(i, j), id(i, j + 1), id(i + 1, j + 1)];
                let w = 4000 + k;
                ways += &format!(
                    "<way id=\"{w}\" {m}>{}<tag k=\"building\" v=\"yes\"/></way>\n",
                    nds.iter()
                        .map(|n| format!("<nd ref=\"{n}\"/>"))
                        .collect::<String>()
                );
                rels += &relation(
                    6000 + k,
                    &[("way", w)],
                    &[("type", "multipolygon"), ("building", "yes")],
                );
                rels += &relation(7000 + k, &[("node", id(i + 1, j))], &[("type", "site")]);
                k += 1;
            }
        }
        // one with a missing node: never passes
        ways += &format!("<way id=\"4999\" {m}><nd ref=\"466\"/><nd ref=\"999999\"/></way>\n");
        rels += &relation(6999, &[("way", 4999)], &[("building", "yes")]);
        rels += &relation(7999, &[("way", 1003), ("node", 466)], &[("type", "route")]);
        let (db, dir) = osm_db("polyboxes", &grid_osm_with("", &ways, &rels));
        let polys = [
            // a large square with a notch from the east along grid ways 1015 and 1020
            "48.7 2.2 48.7 2.5 48.85 2.5 48.85 2.35 48.86 2.35 48.86 2.5 49.0 2.5 49.0 2.2",
            // a large triangle, one edge across the grid through grid nodes
            "48.6 2.1 48.84 2.33 48.88 2.37 49.1 2.1",
            // edges along grid way 2010 and through grid nodes
            "48.6 2.34 49.1 2.34 49.1 2.6 48.6 2.6",
            // a spike into the grid, and a ring that runs back along itself
            "48.6 2.0 48.85 2.35 48.6 2.01 48.6 2.6 49.0 2.6 49.0 2.0",
            "48.6 2.0 48.6 2.6 48.85 2.6 48.85 2.35 48.85 2.6 49.0 2.6 49.0 2.0",
            // smaller ones (the relation paths answer for relations)
            "48.840 2.340 48.840 2.360 48.860 2.360 48.860 2.340",
            "48.83 2.33 48.87 2.33 48.85 2.37",
        ];
        let c = "[out:csv(::type,::id;false)];";
        let (mut pass, mut fail) = (0, 0);
        for poly in polys {
            let p = format!("(poly:\"{poly}\")");
            for q in [
                format!("{c}way{p};out ids;"),
                format!("{c}way[building]{p};out ids;"),
                format!("{c}rel{p};out ids;"),
                format!("{c}rel[type]{p};out ids;"),
                format!("{c}nwr{p};out ids;"),
                format!("{c}way(48.84,2.33,48.87,2.37){p};out ids;"),
                format!(
                    "[out:csv(::type,::id;false)][bbox:48.845,2.33,48.86,2.37];nwr[building]{p};out ids;"
                ),
                format!("{c}way[building]{p}(around:300,48.85,2.35);out ids;"),
                format!("{c}way[building]{p}{p};out ids;"),
                format!(
                    "{c}way[building]{p}(poly:\"48.6 2.34 49.1 2.34 49.1 2.6 48.6 2.6\")(48.83,2.32,48.87,2.38);out ids;"
                ),
            ] {
                POLY_BOXES.set((0, 0));
                let plain = both_ways(&db, &q).0;
                let (a, b) = POLY_BOXES.get();
                (pass, fail) = (pass + a, fail + b);
                REL_BOXES_OFF.set(true);
                WAY_BOXES_OFF.set(true);
                let out = both_ways(&db, &q).0;
                REL_BOXES_OFF.set(false);
                WAY_BOXES_OFF.set(false);
                assert_eq!(out, plain, "{q}");
            }
        }
        assert!(
            pass > 100 && fail > 100,
            "{pass} passed, {fail} failed by box"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review (rv-poly): relations of mixed members decided by their box:
    /// incomplete member ways inside with complete ones outside, missing
    /// member nodes, only relation members, member nodes on polygon
    /// vertices and edges, member ways along an edge, ways with repeated
    /// nodes, and the same with an `(area)`-free `(if:)` and `out` modes.
    #[test]
    fn rv_poly_box_decisions_mixed_relations() {
        let m = "{m}";
        let id = |i: usize, j: usize| i * 30 + j + 1;
        let mut ways = String::new();
        // incomplete ways (one missing node) at several places, complete short ways, a way with repeated nodes
        for (k, (i, j)) in [(2, 2), (10, 10), (15, 15), (20, 25), (27, 27), (14, 16)]
            .iter()
            .enumerate()
        {
            ways += &format!(
                "<way id=\"{}\" {m}><nd ref=\"{}\"/><nd ref=\"{}\"/><nd ref=\"9999{k}\"/></way>\n",
                4100 + k,
                id(*i, *j),
                id(*i, *j + 1)
            );
            ways += &format!(
                "<way id=\"{}\" {m}><nd ref=\"{}\"/><nd ref=\"{}\"/><nd ref=\"{}\"/></way>\n",
                4200 + k,
                id(*i, *j),
                id(*i + 1, *j),
                id(*i, *j)
            );
            ways += &format!(
                "<way id=\"{}\" {m}><nd ref=\"{}\"/></way>\n",
                4300 + k,
                id(*i, *j)
            );
        }
        let mut rels = String::new();
        let mut rid = 8000;
        let mut add = |members: &[(&str, usize)]| {
            rels += &relation(
                rid,
                members,
                &[("type", "multipolygon"), ("building", "yes")],
            );
            rid += 1;
        };
        for a in 0..6 {
            for b in 0..6 {
                // an incomplete way at one place and a complete one at another
                add(&[("way", 4100 + a), ("way", 4200 + b)]);
                // a one-node way and a missing node
                add(&[("way", 4300 + a), ("node", 999_990 + b)]);
                // a node at one place and an incomplete way at another
                add(&[
                    (
                        "node",
                        id([2, 10, 15, 20, 27, 14][a], [2, 10, 15, 25, 27, 16][a]),
                    ),
                    ("way", 4100 + b),
                ]);
            }
            // only a relation member, and a relation of a relation and a node
            add(&[("relation", 8000 + a)]);
            add(&[("relation", 8001 + a), ("node", id(15, 15 + a))]);
            // a grid row (along polygon edges at 48.85 and 48.86) and a node
            add(&[("way", 1015), ("node", id(a * 5, a * 5))]);
            add(&[("way", 1020)]);
            add(&[("way", 2000 + a * 5), ("way", 1000 + a * 5)]);
            // nodes only, on grid points along the polygon edges
            add(&[("node", id(15, a * 5)), ("node", id(20, a * 5 + 2))]);
            // nothing that exists
            add(&[("node", 999_980 + a), ("way", 999_970 + a)]);
        }
        let (db, dir) = osm_db("rvpolymixed", &grid_osm_with("", &ways, &rels));
        let polys = [
            "48.7 2.2 48.7 2.5 48.85 2.5 48.85 2.35 48.86 2.35 48.86 2.5 49.0 2.5 49.0 2.2",
            "48.6 2.1 48.84 2.33 48.88 2.37 49.1 2.1",
            "48.6 2.34 49.1 2.34 49.1 2.6 48.6 2.6",
            "48.6 2.0 48.85 2.35 48.6 2.01 48.6 2.6 49.0 2.6 49.0 2.0",
            "48.6 2.0 48.6 2.6 48.85 2.6 48.85 2.35 48.85 2.6 49.0 2.6 49.0 2.0",
            // vertices on grid nodes, edges through them
            "48.7 2.2 48.7 2.36 48.85 2.36 48.85 2.35 48.83 2.33 48.87 2.33 48.87 2.36 49.0 2.36 49.0 2.2",
            // a bow tie over the grid
            "48.7 2.2 49.0 2.5 49.0 2.2 48.7 2.5",
        ];
        let c = "[out:csv(::type,::id;false)];";
        let (mut pass, mut fail) = (0, 0);
        for poly in polys {
            let p = format!("(poly:\"{poly}\")");
            for q in [
                format!("{c}rel{p};out ids;"),
                format!("{c}rel[building]{p};out ids;"),
                format!("{c}way{p};out ids;"),
                format!("{c}nwr{p};out ids;"),
                format!("{c}rel{p}(if:count_members()>1);out ids;"),
                format!("[out:json];rel{p};out bb;"),
                format!("[out:json];rel{p};out center;"),
                format!("[out:json];way{p};out geom;"),
                format!("{c}rel(48.84,2.33,48.87,2.37){p};out ids;"),
                format!("{c}rel{p}(poly:\"48.5 2.0 48.5 2.7 49.2 2.7 49.2 2.0\");out ids;"),
            ] {
                POLY_BOXES.set((0, 0));
                let plain = both_ways(&db, &q).0;
                let (a, b) = POLY_BOXES.get();
                (pass, fail) = (pass + a, fail + b);
                REL_BOXES_OFF.set(true);
                WAY_BOXES_OFF.set(true);
                let out = both_ways(&db, &q).0;
                REL_BOXES_OFF.set(false);
                WAY_BOXES_OFF.set(false);
                assert_eq!(out, plain, "{q}");
            }
        }
        assert!(
            pass > 100 && fail > 100,
            "{pass} passed, {fail} failed by box"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `around` and implicit areas follow great-circle edges, which pass
    /// north (or south) of the box of their nodes. A way of one edge 20
    /// degrees long at 48.41 N (and one at 48.41 S) reaches 48.85 at 2.35 E,
    /// over the Paris grid, 49 km off its box: `around` there finds the way
    /// and its relation, as does a closed way there used as an area. A
    /// triangle with that edge holds a node in the bulge, and the long way
    /// as an `around` source finds a node on its edge (C++ answers the same).
    /// Every path gives the answer: tag index and cell candidates, the
    /// relation candidate and member paths, reduced and full relation
    /// geometries, and the relation area test with every member read.
    #[test]
    fn great_circle_edges_on_every_path() {
        use super::super::area::MEMBERS_ALL;
        let m = "{m}";
        let half = 10.0f64;
        // ends at 48.41: the edge reaches 48.85 at 2.35
        let low = (48.85f64.to_radians().tan() * half.to_radians().cos())
            .atan()
            .to_degrees();
        let low: f64 = format!("{low:.7}").parse().unwrap();
        let apex = (low.to_radians().tan() / half.to_radians().cos())
            .atan()
            .to_degrees();
        let node = |id: usize, lat: f64, lon: f64, tags: &str| {
            format!("<node id=\"{id}\" lat=\"{lat:.7}\" lon=\"{lon:.7}\" {m}>{tags}</node>\n")
        };
        let probe = "<tag k=\"probe\" v=\"n\"/>";
        let way = |id: usize, nds: &[usize], tags: &str| {
            format!(
                "<way id=\"{id}\" {m}>{}{tags}</way>\n",
                nds.iter()
                    .map(|n| format!("<nd ref=\"{n}\"/>"))
                    .collect::<String>()
            )
        };
        let (mut nodes, mut ways, mut rels) = (String::new(), String::new(), String::new());
        // per hemisphere: the long way, a square around the apex, a
        // triangle with the long edge, a node in the bulge, one beyond
        // the apex and one on it
        for (k, s) in [(0usize, 1.0f64), (1, -1.0)] {
            let n0 = 300_100 + 20 * k;
            let (lo, ap) = (s * low, s * apex);
            nodes += &node(n0, lo, 2.35 - half, "");
            nodes += &node(n0 + 1, lo, 2.35 + half, "");
            for (i, (dy, dx)) in [(-0.01, -0.01), (-0.01, 0.01), (0.01, 0.01), (0.01, -0.01)]
                .into_iter()
                .enumerate()
            {
                nodes += &node(n0 + 2 + i, ap + dy, 2.35 + dx, "");
            }
            nodes += &node(n0 + 6, lo, 2.35 - half, "");
            nodes += &node(n0 + 7, lo, 2.35 + half, "");
            nodes += &node(n0 + 8, lo - s * 5.0, 2.35, "");
            nodes += &node(n0 + 9, (lo + ap) / 2.0, 2.35, probe);
            nodes += &node(n0 + 10, ap + s * 0.05, 2.35, probe);
            nodes += &node(n0 + 11, ap, 2.35, probe);
            ways += &way(4500 + k, &[n0, n0 + 1], "<tag k=\"probe\" v=\"w\"/>");
            ways += &way(
                4502 + k,
                &[n0 + 2, n0 + 3, n0 + 4, n0 + 5, n0 + 2],
                "<tag k=\"area\" v=\"yes\"/>",
            );
            ways += &way(
                4504 + k,
                &[n0 + 6, n0 + 7, n0 + 8, n0 + 6],
                "<tag k=\"area\" v=\"yes\"/>",
            );
            rels += &relation(71 + k, &[("way", 4500 + k)], &[("route", "ferry")]);
        }
        let (db, dir) = osm_db("arcs", &grid_osm_with(&nodes, &ways, &rels));
        let c = "[out:csv(::type,::id;false)];";
        let mut answered = 0;
        for (k, s) in [(0usize, 1.0f64), (1, -1.0)] {
            let a = format!("{:.7},2.35", s * apex);
            let (w, r, sq, tri, n0) = (4500 + k, 71 + k, 4502 + k, 4504 + k, 300_100 + 20 * k);
            let (w, r, inside, on) = (
                format!("way\t{w}"),
                format!("relation\t{r}"),
                format!("node\t{}", n0 + 9),
                format!("node\t{}", n0 + 11),
            );
            for (q, want, exact) in [
                (format!("way(around:100,{a})"), &w, false),
                (format!("way[probe](around:100,{a})"), &w, true),
                (format!("way[probe](around:10000,{a})"), &w, true),
                (format!("rel(around:100,{a})"), &r, false),
                (format!("rel[route=ferry](around:100,{a})"), &r, true),
                (format!("rel[route=ferry](around:10000,{a})"), &r, true),
                (format!("way({sq});way(area)[probe]"), &w, true),
                (format!("way({sq});way(area)"), &w, false),
                (format!("way({sq});rel(area)[route=ferry]"), &r, true),
                (format!("way({sq});rel(area)"), &r, false),
                (
                    format!("way({w});node[probe](around:100)", w = 4500 + k),
                    &on,
                    true,
                ),
                (format!("way({tri});node[probe](area)"), &inside, true),
            ] {
                let q = format!("{c}{q};out ids;");
                let (plain, what) = both_ways(&db, &q);
                answered += (what == Some("answered")) as usize;
                if exact {
                    assert_eq!(plain, [want.as_str()], "{q}");
                } else {
                    assert!(plain.contains(want), "{q}: {plain:?}");
                }
                for (near_off, all) in [(true, false), (false, true)] {
                    NEAR_GEOMS_OFF.set(near_off);
                    MEMBERS_ALL.set(all);
                    let out = both_ways(&db, &q).0;
                    NEAR_GEOMS_OFF.set(false);
                    MEMBERS_ALL.set(false);
                    assert_eq!(out, plain, "{q} {near_off} {all}");
                }
            }
        }
        // the relation candidate path answered over the Paris grid
        assert!(answered > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `bb` and `center` from stored boxes give the output of the member
    /// positions: ways with all nodes and with a missing one, an empty way,
    /// relations with a missing node, a missing way, a way with a missing
    /// node, one 200 degrees wide, one of a relation only; in each format,
    /// and with a box after `out`.
    #[test]
    fn bb_and_center_from_stored_boxes() {
        use super::super::print::BOXES_OFF;
        let m = "{m}";
        let nodes = format!(
            "<node id=\"300001\" lat=\"10.0\" lon=\"-100.0\" {m}/>\n<node id=\"300002\" lat=\"10.0\" lon=\"100.0\" {m}/>\n"
        );
        let ways = format!("<way id=\"4200\" {m}></way>\n");
        let rels = [
            relation(51, &[("way", 1000), ("node", 466), ("way", 2005)], &[]),
            relation(52, &[("way", 3001), ("node", 466)], &[]),
            relation(53, &[("node", 999_998), ("way", 1001)], &[]),
            relation(54, &[("way", 999_000), ("node", 1)], &[]),
            relation(55, &[("node", 300_001), ("node", 300_002)], &[]),
            relation(56, &[("relation", 51)], &[]),
            relation(57, &[("way", 4200), ("node", 2)], &[]),
            relation(58, &[("way", 3000), ("way", 1000), ("way", 1029)], &[]),
        ]
        .concat();
        let (db, dir) = osm_db("boxes", &grid_osm_with(&nodes, &ways, &rels));
        let sets = [
            "way(id:1000,1015,2005,3000,3001,4200)",
            "rel(id:51,52,53,54,55,56,57,58)",
            "(way(id:1000,3001);rel(id:51,55);)",
        ];
        let outs = [
            "out center;",
            "out bb;",
            "out center qt;",
            "out ids bb;",
            "out tags center;",
            "out skel center;",
            "out center(48.83,2.33,48.85,2.36);",
            "out bb(48.83,2.33,48.85,2.36);",
        ];
        let heads = [
            "",
            "[out:json];",
            "[out:csv(::type,::id,::lat,::lon;true)];",
        ];
        let mut boxed = 0;
        for set in sets {
            for out in outs {
                for head in heads {
                    let q = format!("{head}{set};{out}");
                    let fast = output(&db, &q);
                    BOXES_OFF.set(true);
                    let full = output(&db, &q);
                    BOXES_OFF.set(false);
                    assert_eq!(fast, full, "{q}");
                    boxed += fast.contains("center") as usize;
                }
            }
        }
        assert!(boxed > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The buildings of a city: more relations than the estimate of 50
    /// members each allows, with one small way each, inside a polygon or
    /// across its border. The candidates come from the index (key=value) or
    /// the cells of the region (a key filter, no filter); the answers are
    /// those of the member path.
    #[test]
    fn rel_poly_many_small_relations() {
        let dense = |i: usize, j: usize| 100_000 + i * 200 + j;
        let (mut ways, mut rels) = (String::new(), String::new());
        for k in 0..300 {
            let (i, j) = (20 + k / 20 * 5, 20 + k % 20 * 5);
            let nds: String = [
                dense(i, j),
                dense(i, j + 1),
                dense(i + 1, j + 1),
                dense(i + 1, j),
                dense(i, j),
            ]
            .iter()
            .map(|n| format!("<nd ref=\"{n}\"/>"))
            .collect();
            ways += &format!(
                "<way id=\"{}\" {{m}}>{nds}<tag k=\"building\" v=\"yes\"/></way>\n",
                6000 + k
            );
            rels += &relation(
                1000 + k,
                &[("way", 6000 + k)],
                &[("type", "multipolygon"), ("building", "yes")],
            );
        }
        let (db, dir) = osm_db("poly-many", &grid_osm_with("", &ways, &rels));
        let c = "[out:csv(::id;false)];";
        // the whole dense centre; a border through the 8th of 15 rows of
        // buildings (48.84555 to 48.84565)
        // the boxes decide all relations of the first polygon, those of
        // the 8th row need their members
        for (poly, n, members) in [
            (
                "48.840 2.340 48.840 2.360 48.860 2.360 48.860 2.340",
                300,
                None,
            ),
            (
                "48.840 2.340 48.8456 2.340 48.8456 2.360 48.840 2.360",
                160,
                Some("ids"),
            ),
        ] {
            for (f, what, from) in [
                ("relation[\"building\"]", "answered", "cells"),
                ("relation[\"type\"=\"multipolygon\"]", "answered", "tags"),
                ("relation", "answered", "cells"),
            ] {
                let q = format!("{c}{f}(poly:\"{poly}\");out ids;");
                MEMBERS_FROM.set(None);
                let (out, did) = both_ways(&db, &q);
                assert_eq!(
                    (did, CANDIDATES_FROM.get(), MEMBERS_FROM.get()),
                    (Some(what), Some(from), members),
                    "{q}"
                );
                assert_eq!(out.len(), n, "{q}");
                WAY_BOXES_OFF.set(true);
                let (without, _) = both_ways(&db, &q);
                WAY_BOXES_OFF.set(false);
                assert_eq!(out, without, "{q}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A way whose only point in a box is a node on an edge passes, as the
    // node does, on each of the four edges and in both directions.
    #[test]
    fn way_meets_a_box_at_a_node_on_its_edge() {
        let b = BBox {
            south: 40.4168,
            west: 8.5417,
            north: 47.3769,
            east: 8.5517,
        };
        let edges = [
            ((47.3769, 8.545), (47.38, 8.545)),
            ((40.4168, 8.545), (40.41, 8.545)),
            ((45.0, 8.5417), (45.0, 8.54)),
            ((45.0, 8.5517), (45.0, 8.56)),
        ];
        for (on, out) in edges {
            let (p, q) = (Pt::from_ll(on.0, on.1), Pt::from_ll(out.0, out.1));
            assert!(node_in_bbox(p, &b), "{on:?}");
            assert!(line_in_bbox(&[Some(q), Some(p)], &b), "{on:?}");
            assert!(line_in_bbox(&[Some(p), Some(q)], &b), "{on:?}");
            assert!(
                geom_in_bbox(
                    &EGeom::Multi {
                        points: vec![p],
                        lines: vec![]
                    },
                    &b
                ),
                "{on:?}"
            );
        }
        // a way along the north edge, and one just outside it
        let (a, c) = (Pt::from_ll(47.3769, 8.545), Pt::from_ll(47.3769, 8.55));
        assert!(line_in_bbox(&[Some(a), Some(c)], &b));
        let (a, c) = (
            Pt::from_ll(47.3769001, 8.545),
            Pt::from_ll(47.3769001, 8.55),
        );
        assert!(!line_in_bbox(&[Some(a), Some(c)], &b));
        // an edge between two 7-digit values: the node test rounds it, the way follows
        let b = BBox {
            north: 47.37689996,
            ..b
        };
        let (p, q) = (Pt::from_ll(47.3769, 8.545), Pt::from_ll(47.38, 8.545));
        assert!(node_in_bbox(p, &b) && line_in_bbox(&[Some(q), Some(p)], &b));
        // a segment across the box without a node in it
        let (p, q) = (Pt::from_ll(45.0, 8.53), Pt::from_ll(45.0, 8.56));
        assert!(
            !node_in_bbox(p, &b) && !node_in_bbox(q, &b) && line_in_bbox(&[Some(p), Some(q)], &b)
        );
        assert!(!line_in_bbox(&[Some(p)], &b));
    }

    // ---- reviewer rv-eval: randomised differentials (bounded, #[ignore]) ----

    /// `output`, with a rejected query as its message (generated queries).
    fn output_or_rejected(db: &crate::store::Db, q: &str) -> String {
        let opts = crate::exec::RunOptions {
            cli: true,
            ..Default::default()
        };
        match crate::exec::run(db, q, Vec::new(), &opts) {
            Ok(p) => String::from_utf8(p.w).unwrap(),
            Err((Some(p), _)) => String::from_utf8(p.w).unwrap(),
            Err((None, e)) => format!("REJECTED {e}"),
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a, T: ?Sized>(&mut self, v: &[&'a T]) -> &'a T {
            v[(self.next() % v.len() as u64) as usize]
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Patch 06: random unions with recursion members in many contexts
    /// give the answers of reading every element.
    #[test]
    #[ignore]
    fn rv_union_known_random() {
        use crate::exec::{KNOWN_HELD, KNOWN_OFF};
        let rels = relation(
            5000,
            &[("way", 1011), ("node", 342), ("node", 100_005)],
            &[("type", "route")],
        ) + &relation(
            5001,
            &[("way", 2011), ("way", 1011), ("relation", 5000)],
            &[("type", "route")],
        ) + &relation(5002, &[("node", 100_000), ("relation", 5001)], &[])
            + &relation(
                5003,
                &[("way", 1015), ("way", 2015), ("node", 466), ("way", 3001)],
                &[("type", "multipolygon")],
            )
            + &relation(5004, &[("relation", 5005), ("node", 100_201)], &[])
            + &relation(5005, &[("relation", 5004), ("way", 1012)], &[])
            + &relation(5006, &[], &[("type", "empty")]);
        let (db, dir) = grid_db("rv-union-known", &rels);
        let b = "(48.8405,2.3405,48.8425,2.3425)";
        let prelude = format!(
            "node{b}->.n;way(bn.n)->.w;rel(bn.n)->.r1;rel(bw.w)->.r2;(.r1;.r2;)->.r;rel(id:5001,5002,5003,5004,5006)->.R;way(1011)->.w1;node(100000)->.x;"
        );
        let names = ["_", "x", "n", "w", "all", "R"];
        let downs = [
            ">",
            ">>",
            ".w >",
            ".R >",
            ".R >>",
            ".r >>",
            ".w1 >",
            "node(w.w)",
            "node(w)",
            "node(w.w)[!highway]",
            "node(w.w)[highway]",
            "node(w.w:1,-1)",
            "way(r.R)",
            "node(r.R)",
            "rel(r.R)",
            "nwr(r.R)",
            "way(r)",
            "node(r)",
            "node(w.w1)",
            "node(w.w)(w.w1)",
            "way(r.R)[highway=residential]",
            "node(r.R:\"\")",
            "nw(r.R)",
            "rel(r)",
        ];
        let others = [
            ".n",
            ".w",
            ".r",
            ".R",
            ".w1",
            "._",
            ".x",
            "way(bn)",
            "way(bn.n)",
            "rel(bw)",
            "<",
            "node._(48.841,2.341,48.842,2.342)",
            "(.n; - node(w.w);)",
            "(.w; >;)",
            "(.R; >>;)",
            "make m n=count(nodes)",
            "make m n=x.count(nodes)",
            "convert t ::id=id()",
            "foreach.w((._;>;)->.y;)",
            "if (count(nodes) > 0) {(.n;node(w.w););}",
            "foreach.w->.it((.it;node(w.it););)",
            "for (t[\"type\"]) {(.r;way(r););}",
            "complete {(._;node(w););}",
            "node(id:100000,100001,342)",
            ".n->.x",
            "._->.x",
            ".x->._",
            "way(1012)",
            "(._;)",
            "(.x;node(w.w1);)",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let member = |rng: &mut Rng, depth: usize| -> String {
            let k = rng.below(10);
            let base = if k < 6 {
                rng.pick(&downs).to_string()
            } else {
                rng.pick(&others).to_string()
            };
            let into = if rng.below(3) == 0 {
                format!("->.{}", rng.pick(&names))
            } else {
                String::new()
            };
            let _ = depth;
            if base.starts_with("out")
                || base.starts_with("foreach")
                || base.starts_with("if")
                || base.contains(" out")
            {
                format!("{base};")
            } else {
                format!("{base}{into};")
            }
        };
        let (mut runs, mut held_runs, mut errors) = (0, 0, 0);
        for round in 0..2500 {
            let n = 2 + rng.below(5) as usize;
            let mut body = String::new();
            for _ in 0..n {
                if rng.below(8) == 0 {
                    // a nested union
                    let m = 2 + rng.below(3) as usize;
                    let inner: String = (0..m).map(|_| member(&mut rng, 1)).collect();
                    let into = if rng.below(2) == 0 {
                        format!("->.{}", rng.pick(&names))
                    } else {
                        String::new()
                    };
                    body += &format!("({inner}){into};");
                } else {
                    body += &member(&mut rng, 0);
                }
            }
            let into = if rng.below(2) == 0 {
                format!("->.{}", rng.pick(&names))
            } else {
                String::new()
            };
            let mut un = format!("({body}){into};");
            un += match rng.below(4) {
                0 => "out ids;",
                1 => ".x out ids;",
                2 => "out count;.x out count;",
                _ => "",
            };
            let wrapped = match rng.below(7) {
                0 => format!("foreach.R->.it({un});"),
                1 => format!("if (1) {{{un}}}"),
                2 => format!("for (t[\"type\"]) {{{un}}}"),
                3 => format!("foreach.w1({un});"),
                4 => format!("complete(3) {{{un}}}"),
                _ => un,
            };
            let q = format!(
                "[out:csv(::type,::id;false)];{prelude}{wrapped}out;.x out;.n out count;.w out count;.all out;.R out;"
            );
            KNOWN_OFF.set(true);
            let plain = output_or_rejected(&db, &q);
            KNOWN_OFF.set(false);
            KNOWN_HELD.set(0);
            let got = output_or_rejected(&db, &q);
            assert_eq!(got, plain, "round {round}: {q}");
            runs += 1;
            held_runs += (KNOWN_HELD.get() > 0) as usize;
            errors += (plain.contains("error") || plain.starts_with("REJECTED")) as usize;
        }
        eprintln!(
            "rv_union_known_random: {runs} queries, {held_runs} left elements out, {errors} with errors"
        );
        assert!(held_runs > 300, "{held_runs}");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Patch 07: random ternary chains (orders, ties, odd literals, mixed
    /// operators and coordinates, nested chains in the branches) give the
    /// values of the evaluation level by level, in `convert`, `for` and
    /// `(if:)`.
    #[test]
    #[ignore]
    fn rv_chains_random() {
        use crate::exec::eval::{CHAIN_HITS, CHAINS_OFF};
        let (db, dir) = grid_db("rv-chains", "");
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        // grid nodes at 48.82 + 0.002 i, 2.32 + 0.002 j: the box holds 11 x 11
        let lits = |rng: &mut Rng, lat: bool| -> String {
            let (o, step) = if lat { (48.82, 0.002) } else { (2.32, 0.002) };
            let i = rng.below(13) as f64 - 1.0;
            match rng.below(16) {
                0..=5 => format!("{:.3}", o + step * i),
                6 => format!("{:.4}", o + step * i + 0.001),
                7 => format!("{:.7}", o + step * i),
                8 => format!("\"{:.3}\"", o + step * i),
                9 => format!("{:.5}e1", (o + step * i) / 10.0),
                10 => rng
                    .pick(&["\"nan\"", "\"inf\"", "\"-inf\"", "\"1e400\"", "\"-1e400\""])
                    .to_string(),
                11 => rng
                    .pick(&[
                        "\"48.83 \"",
                        "\" 48.83\"",
                        "\"abc\"",
                        "\"\"",
                        "\"0x30\"",
                        "\"+48.83\"",
                        "\"-0\"",
                        "\"48,83\"",
                    ])
                    .to_string(),
                12 => format!("{:.9}", o + step * i + 1e-8),
                13 => format!("{:.8}", o + step * i - 5e-8),
                _ => format!("{:.3}", o + step * i),
            }
        };
        fn chain(rng: &mut Rng, lits: &dyn Fn(&mut Rng, bool) -> String, depth: usize) -> String {
            let lat = rng.below(2) == 0;
            let op = *["<", "<=", ">", ">="].get(rng.below(4) as usize).unwrap();
            let n = 1 + rng.below(14) as usize;
            let mode = rng.below(4); // 0 ascending, 1 descending, 2 random, 3 sorted for the op
            let mut ts: Vec<String> = (0..n).map(|_| lits(rng, lat)).collect();
            let num =
                |s: &String| crate::exec::eval::num::dbl(s.trim_matches('"')).unwrap_or(f64::NAN);
            match mode {
                0 => ts.sort_by(|a, b| {
                    num(a)
                        .partial_cmp(&num(b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
                1 => ts.sort_by(|a, b| {
                    num(b)
                        .partial_cmp(&num(a))
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
                3 if op.starts_with('<') => ts.sort_by(|a, b| {
                    num(a)
                        .partial_cmp(&num(b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
                3 => ts.sort_by(|a, b| {
                    num(b)
                        .partial_cmp(&num(a))
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
                _ => {}
            }
            let leaf = |rng: &mut Rng, k: usize| -> String {
                match rng.below(9) {
                    0 if depth < 2 => chain(rng, lits, depth + 1),
                    1 => "id()".into(),
                    2 => format!("\"s{k}\""),
                    3 => "lat()".into(),
                    4 => format!("id()*{}", k + 2),
                    _ => k.to_string(),
                }
            };
            let mut e = leaf(rng, n);
            for k in (0..n).rev() {
                // now and then a level of another form
                let c = match rng.below(24) {
                    0 => format!("{}{op}{}", if lat { "lon()" } else { "lat()" }, ts[k]),
                    1 => format!("{}=={}", if lat { "lat()" } else { "lon()" }, ts[k]),
                    2 => format!("{}{op}{}", ts[k], if lat { "lat()" } else { "lon()" }),
                    3 => format!(
                        "{}{}{}",
                        if lat { "lat()" } else { "lon()" },
                        ["<", "<=", ">", ">="][rng.below(4) as usize],
                        ts[k]
                    ),
                    4 => "lat()<lon()".to_string(),
                    5 => format!("{}!={}", if lat { "lat()" } else { "lon()" }, ts[k]),
                    _ => format!("{}{op}{}", if lat { "lat()" } else { "lon()" }, ts[k]),
                };
                let l = leaf(rng, k);
                e = format!("({c}?{l}:{e})");
            }
            e
        }
        let (mut hits, mut errors) = (0usize, 0usize);
        for round in 0..1500 {
            let m = 1 + rng.below(6) as usize;
            let cols: Vec<String> = (0..m).map(|_| chain(&mut rng, &lits, 0)).collect();
            let names: Vec<String> = (0..m).map(|k| format!("c{k}")).collect();
            let entries: Vec<String> = cols
                .iter()
                .enumerate()
                .map(|(k, e)| format!("c{k}={e}"))
                .collect();
            let box_ = "(48.819,2.319,48.841,2.341)";
            let q = match rng.below(5) {
                0 => format!(
                    "[out:csv(v,n;false)];node{box_};for({}){{make c v=_.val,n=count(nodes);out;}}",
                    cols[0]
                ),
                1 => format!(
                    "[out:csv(::id;false)];node{box_}(if:({})==({}));out;",
                    cols[0],
                    cols[m - 1]
                ),
                2 => format!(
                    "[out:csv(::id,{};false)];(node{box_};way{box_};);convert r ::id=id(),{};out;",
                    names.join(","),
                    entries.join(",")
                ),
                _ => format!(
                    "[out:csv(::id,{};false)];node{box_};convert r ::id=id(),{};out;",
                    names.join(","),
                    entries.join(",")
                ),
            };
            CHAINS_OFF.set(true);
            let plain = output_or_rejected(&db, &q);
            CHAINS_OFF.set(false);
            CHAIN_HITS.set(0);
            let got = output_or_rejected(&db, &q);
            assert_eq!(got, plain, "round {round}: {q}");
            hits += (CHAIN_HITS.get() > 0) as usize;
            errors += (plain.contains("error") || plain.starts_with("REJECTED")) as usize;
        }
        eprintln!("rv_chains_random: {hits} queries used chains, {errors} with errors");
        assert!(hits > 300, "{hits}");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Patch 02: random boxes (edges on nodes, a step of 1e-7 beside them,
    /// the antimeridian, the poles, south above north, global bbox) give
    /// the answers of the geometry test after the scan.
    #[test]
    #[ignore]
    fn rv_node_box_random() {
        let far = "<node id=\"300001\" lat=\"10.0\" lon=\"179.9995\" {m}/><node id=\"300002\" lat=\"10.0\" lon=\"-179.9995\" {m}/><node id=\"300003\" lat=\"10.0\" lon=\"180.0\" {m}/><node id=\"300004\" lat=\"10.0\" lon=\"-180.0\" {m}/><node id=\"300005\" lat=\"10.0005\" lon=\"179.0\" {m}><tag k=\"name\" v=\"x\"/></node><node id=\"300006\" lat=\"90.0\" lon=\"0.0\" {m}/><node id=\"300007\" lat=\"-90.0\" lon=\"0.0\" {m}/><node id=\"300008\" lat=\"89.9999999\" lon=\"180.0\" {m}/><node id=\"300009\" lat=\"-89.9999999\" lon=\"-180.0\" {m}/><node id=\"300010\" lat=\"48.8400500\" lon=\"2.3400501\" {m}/>\n";
        let (db, dir) = osm_db("rv-node-box", &grid_osm_with(far, "", ""));
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let lat = |rng: &mut Rng| -> String {
            match rng.below(10) {
                0..=4 => format!("{:.5}", 48.84005 + rng.below(200) as f64 * 0.0001),
                5 => format!(
                    "{:.7}",
                    48.84005
                        + rng.below(200) as f64 * 0.0001
                        + [1e-7, -1e-7][rng.below(2) as usize]
                ),
                6 => format!("{:.3}", 48.82 + rng.below(30) as f64 * 0.002),
                7 => rng
                    .pick(&[
                        "90",
                        "-90",
                        "89.9999999",
                        "-89.9999999",
                        "10.0",
                        "9.9",
                        "10.1",
                    ])
                    .to_string(),
                _ => format!("{:.8}", 48.84 + rng.below(1000) as f64 * 0.00002),
            }
        };
        let lon = |rng: &mut Rng| -> String {
            match rng.below(10) {
                0..=4 => format!("{:.5}", 2.34005 + rng.below(200) as f64 * 0.0001),
                5 => format!(
                    "{:.7}",
                    2.34005 + rng.below(200) as f64 * 0.0001 + [1e-7, -1e-7][rng.below(2) as usize]
                ),
                6 => format!("{:.3}", 2.32 + rng.below(30) as f64 * 0.002),
                7 => rng
                    .pick(&[
                        "180",
                        "-180",
                        "179.9995",
                        "-179.9995",
                        "179.9",
                        "-179.9",
                        "0",
                    ])
                    .to_string(),
                _ => format!("{:.8}", 2.34 + rng.below(1000) as f64 * 0.00002),
            }
        };
        let bbox = |rng: &mut Rng| -> String {
            let (mut s, mut n) = (lat(rng), lat(rng));
            if rng.below(6) != 0 && s.parse::<f64>().unwrap() > n.parse::<f64>().unwrap() {
                std::mem::swap(&mut s, &mut n);
            }
            let (mut w, mut e) = (lon(rng), lon(rng));
            if rng.below(4) != 0 && w.parse::<f64>().unwrap() > e.parse::<f64>().unwrap() {
                std::mem::swap(&mut w, &mut e);
            }
            format!("({s},{w},{n},{e})")
        };
        let c = "[out:csv(::type,::id;false)]";
        let (mut lines, mut errors) = (0usize, 0usize);
        for round in 0..3000 {
            let (b, b2) = (bbox(&mut rng), bbox(&mut rng));
            let q = match rng.below(9) {
                0 => format!("{c};node{b}{b2};out;"),
                1 => format!("[bbox:{}]{c};node{b};out;", &b2[1..b2.len() - 1]),
                2 => format!("{c};node{b}(around:150,48.841,2.341);out;"),
                3 => format!("{c};node{b}[!name];out;"),
                4 => format!("{c};node{b}(if:id()<100100);out;"),
                5 => format!("{c};(node{b};way{b};rel{b};);out;"),
                6 => format!("{c};node{b}->.a;way(bn.a);out;node.a{b2};out;"),
                7 => format!("{c};node{b}(poly:\"48.84 2.34 48.86 2.34 48.85 2.36\");out;"),
                _ => format!("{c};node{b};out;"),
            };
            NODE_BOX_PLAIN.set(true);
            let plain = output_or_rejected(&db, &q);
            NODE_BOX_PLAIN.set(false);
            let got = output_or_rejected(&db, &q);
            assert_eq!(got, plain, "round {round}: {q}");
            lines += plain.lines().count();
            errors += (plain.contains("error") || plain.starts_with("REJECTED")) as usize;
        }
        eprintln!("rv_node_box_random: {lines} lines, {errors} with errors");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Review tests (rv-around): differential fuzz of the around changes.
#[cfg(test)]
mod rv_tests {
    use super::*;
    use crate::geo::{ARC_TO_METER, Pt, great_circle_dist};
    use rustc_hash::FxHashMap;

    struct Rng(u64);
    impl Rng {
        fn f(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    fn wrap(lon: f64) -> f64 {
        let l = (lon + 180.0).rem_euclid(360.0) - 180.0;
        if l == -180.0 && lon > 0.0 { 180.0 } else { l }
    }

    fn dest(lat: f64, lon: f64, bearing: f64, dist: f64) -> (f64, f64) {
        let (p1, l1, th, d) = (
            lat.to_radians(),
            lon.to_radians(),
            bearing,
            dist / ARC_TO_METER,
        );
        let p2 = (p1.sin() * d.cos() + p1.cos() * d.sin() * th.cos())
            .clamp(-1.0, 1.0)
            .asin();
        let l2 = l1 + (th.sin() * d.sin() * p1.cos()).atan2(d.cos() - p1.sin() * p2.sin());
        (p2.to_degrees().clamp(-90.0, 90.0), wrap(l2.to_degrees()))
    }

    fn grow(r: &Rect) -> Rect {
        Rect {
            y0: r.y0.saturating_sub(1),
            x0: r.x0.saturating_sub(1),
            y1: r.y1.saturating_add(1),
            x1: r.x1.saturating_add(1),
        }
    }

    /// The fine source of `Engine::around_fine`, from a position map.
    fn fine_of(
        src: &AroundSource,
        pos: &FxHashMap<Id, Pt>,
        boxes: &[Rect],
        r: f64,
    ) -> Option<AroundSource> {
        let ways = src.lazy_near(boxes);
        if ways.is_empty() {
            return None;
        }
        let mut fine = AroundSource::default();
        let mut pts = Vec::new();
        for w in ways {
            pts.clear();
            if w.iter()
                .all(|id| pos.get(id).map(|p| pts.push((p.lat(), p.lon()))).is_some())
            {
                fine.add_line(&pts);
            }
        }
        fine.prepare_index(r);
        Some(fine)
    }

    /// Patch 06: a source with lazy ways answers as the source with all
    /// vertices, at the poles, near the antimeridian, for radii from 0 to
    /// 2000 km, for points, lines and relations, tested in batches; and every
    /// candidate that passes lies in the cover and in the cells.
    #[test]
    #[ignore = "randomized, about 11 s: cargo test --release --lib rv_lazy_ways_match_all_vertices -- --ignored"]
    fn rv_lazy_ways_match_all_vertices() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let places: [(f64, f64); 10] = [
            (47.0, 8.0),
            (0.0, 0.0),
            (70.0, 20.0),
            (84.9, -40.0),
            (89.95, 10.0),
            (-89.93, 100.0),
            (60.0, 179.997),
            (-17.0, -179.997),
            (65.0, 180.0),
            (-60.0, 0.0),
        ];
        let radii: [f64; 9] = [
            0.0,
            0.1,
            1.0,
            1.04,
            10.0,
            300.0,
            5000.0,
            100_000.0,
            2_000_000.0,
        ];
        let (mut hits, mut total, mut lazy_n) = (0usize, 0usize, 0usize);
        for (pi, &(clat, clon)) in places.iter().enumerate() {
            for &r in &radii {
                let spread: f64 = 0.03;
                let cos = clat.to_radians().cos().max(0.02);
                let mut pos: FxHashMap<Id, Pt> = FxHashMap::default();
                let mut lazy = AroundSource::default();
                let mut plain = AroundSource::default();
                let mut nid: Id = 1;
                // a few nodes as points
                for _ in 0..5 {
                    let p = Pt::from_ll(
                        (clat + (rng.f() - 0.5) * spread).clamp(-90.0, 90.0),
                        wrap(clon + (rng.f() - 0.5) * spread / cos),
                    );
                    lazy.points.push((p.lat(), p.lon()));
                    plain.points.push((p.lat(), p.lon()));
                }
                for k in 0..80 {
                    let n = 1 + (rng.f() * 6.0) as usize;
                    let (slat, slon) = (
                        clat + (rng.f() - 0.5) * spread,
                        clon + (rng.f() - 0.5) * spread / cos,
                    );
                    let mut nodes = Vec::new();
                    let mut first = None;
                    for j in 0..n {
                        // closed ways, repeated nodes, a missing node
                        if j == n - 1 && n > 3 && k % 5 == 0 {
                            nodes.push(first.unwrap());
                            continue;
                        }
                        if j > 0 && k % 7 == 1 && j == 1 {
                            nodes.push(*nodes.last().unwrap());
                            continue;
                        }
                        let p = Pt::from_ll(
                            (slat + (rng.f() - 0.5) * 0.008).clamp(-90.0, 90.0),
                            wrap(slon + (rng.f() - 0.5) * 0.008 / cos),
                        );
                        pos.insert(nid, p);
                        nodes.push(nid);
                        first.get_or_insert(nid);
                        nid += 1;
                    }
                    if k % 13 == 3 {
                        nodes.push(999_999_999);
                    }
                    let mut bbox = Rect::EMPTY;
                    let mut missing = false;
                    for id in &nodes {
                        match pos.get(id) {
                            Some(p) => bbox.extend(*p),
                            None => missing = true,
                        }
                    }
                    let w = Way {
                        expires: crate::model::NOW,
                        id: k as Id,
                        nodes,
                        tags: Default::default(),
                        bbox,
                        missing,
                    };
                    let geom = EGeom::Line(w.nodes.iter().map(|id| pos.get(id).copied()).collect());
                    plain.add(&geom);
                    if bbox.is_empty() {
                        continue;
                    }
                    let is_lazy = !w.bbox.may_cross()
                        && (w.bbox.y1 >> 16) - (w.bbox.y0 >> 16) < LAZY_TILES
                        && (w.bbox.x1 >> 16) - (w.bbox.x0 >> 16) < LAZY_TILES;
                    if is_lazy {
                        lazy.add_lazy(&w);
                        lazy_n += 1;
                    } else {
                        lazy.add(&geom);
                    }
                }
                lazy.prepare(r);
                plain.prepare(r);
                let rects = lazy.bbox_rects(r).into_owned();
                let deg = r * 360.0 / 40_000_000.0;
                // candidates in batches of 16
                let mut batch: Vec<EGeom> = Vec::new();
                for c in 0..1600 {
                    let reach = (deg * 1.3 + spread * 0.7).min(170.0);
                    let rp = |rng: &mut Rng| {
                        Pt::from_ll(
                            (clat + (rng.f() - 0.5) * 2.0 * reach).clamp(-90.0, 90.0),
                            wrap(clon + (rng.f() - 0.5) * 2.0 * reach / cos),
                        )
                    };
                    let p = rp(&mut rng);
                    let g = match c % 6 {
                        0 | 1 => EGeom::Point(p),
                        2 => EGeom::Line(vec![
                            Some(p),
                            Some(Pt::from_ll(
                                (p.lat() + (rng.f() - 0.5) * 0.01).clamp(-90.0, 90.0),
                                wrap(p.lon() + (rng.f() - 0.5) * 0.01),
                            )),
                        ]),
                        3 => EGeom::Line(vec![Some(p), Some(rp(&mut rng)), Some(rp(&mut rng))]),
                        4 => EGeom::Line(vec![
                            Some(p),
                            Some(Pt::from_ll(
                                p.lat(),
                                wrap(
                                    p.lon()
                                        + 0.02 * (rng.f() - 0.5)
                                        + if (6..=8).contains(&pi) { 180.0 } else { 0.0 },
                                ),
                            )),
                        ]),
                        _ => EGeom::Multi {
                            points: vec![rp(&mut rng)],
                            lines: vec![
                                vec![Some(p), Some(rp(&mut rng))],
                                vec![Some(rp(&mut rng)), None],
                            ],
                        },
                    };
                    batch.push(g);
                    if batch.len() < 16 {
                        continue;
                    }
                    let boxes: Vec<Rect> = batch.iter().filter_map(geom_box).collect();
                    let fine = fine_of(&lazy, &pos, &boxes, r);
                    for g in batch.drain(..) {
                        let want = around_match(&plain, &g, r);
                        let got = around_match_with(&lazy, fine.as_ref(), &g, r);
                        assert_eq!(got, want, "place {clat},{clon} radius {r}: {g:?}");
                        total += 1;
                        hits += want as usize;
                        if want {
                            let mut b = Rect::EMPTY;
                            for q in g.points() {
                                b.extend(q);
                            }
                            let a = if matches!(g, EGeom::Point(_)) {
                                b
                            } else {
                                b.arc_box()
                            };
                            if !a.may_cross() {
                                assert!(
                                    rects.iter().any(|x| grow(x).intersects(&a)),
                                    "outside the cover: place {clat},{clon} radius {r}: {g:?}"
                                );
                                assert!(
                                    lazy.near_box(&rects, &a),
                                    "outside the cells: place {clat},{clon} radius {r}: {g:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
        eprintln!("rv_lazy: {hits} hits of {total}, {lazy_n} lazy ways");
        assert!(hits > 5000 && hits < total - 5000, "{hits} {total}");
    }

    /// Patch 08: the bounds before the distance do not change any answer at
    /// the boundary of the circle, for points on the quantized grid next to
    /// the boundary, at small and large radii and near the poles.
    #[test]
    fn rv_point_bounds_at_the_boundary() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let exact = |c: (f64, f64), p: Pt, r: f64| {
            (r > 0.0 && great_circle_dist(c.0, c.1, p.lat(), p.lon()) <= r)
                || ((c.0 - p.lat()).abs() < 1e-7 && (c.1 - p.lon()).abs() < 1e-7)
        };
        let mut checked = 0usize;
        let mut ins = 0usize;
        for r in [
            0.0f64, 0.05, 0.1, 0.5, 0.999, 1.0, 1.0000001, 1.01, 1.05, 1.5, 2.0, 7.3, 100.0,
            12_345.0, 1e6, 5e6, 9.5e6, 9.6e6, 1e7, 1.9e7,
        ] {
            for (lat, lon) in [
                (0.0f64, 0.0f64),
                (47.3, 8.5),
                (-33.9, 151.2),
                (80.0, -170.0),
                (89.99, 45.0),
                (89.99999, 0.0),
                (-89.9999, 179.9999),
                (90.0, 0.0),
                (-90.0, 10.0),
                (12.0, 179.99999),
            ] {
                let c = Pt::from_ll(lat, lon);
                let c = (c.lat(), c.lon());
                let mut src = AroundSource::default();
                src.points.push(c);
                src.prepare(r);
                for _ in 0..150 {
                    let dir = rng.f() * std::f64::consts::TAU;
                    // bisection on the distance along the direction
                    let (mut lo, mut hi) = (0.0f64, (r * 1.5).max(0.5));
                    for _ in 0..80 {
                        let mid = (lo + hi) / 2.0;
                        let (a, b) = dest(c.0, c.1, dir, mid);
                        if great_circle_dist(c.0, c.1, a, b) <= r {
                            lo = mid
                        } else {
                            hi = mid
                        }
                    }
                    let (a, b) = dest(c.0, c.1, dir, lo);
                    let q = Pt::from_ll(a, b);
                    for dy in -2i64..=2 {
                        for dx in -2i64..=2 {
                            let y = (q.y as i64 + dy).clamp(
                                Pt::from_ll(-90.0, 0.0).y as i64,
                                Pt::from_ll(90.0, 0.0).y as i64,
                            ) as u32;
                            let x = (q.x as i64 + dx).clamp(
                                Pt::from_ll(0.0, -180.0).x as i64,
                                Pt::from_ll(0.0, 180.0).x as i64,
                            ) as u32;
                            let p = Pt { y, x };
                            let want = exact(c, p, r);
                            assert_eq!(
                                around_match(&src, &EGeom::Point(p), r),
                                want,
                                "radius {r} at {c:?}: {} {}",
                                p.lat(),
                                p.lon()
                            );
                            checked += 1;
                            ins += want as usize;
                        }
                    }
                }
            }
        }
        eprintln!("rv_bounds: {checked} checked, {ins} inside");
        assert!(ins > 10_000 && checked - ins > 10_000);
    }

    /// Patch 04 (and 03): long segments in pieces. Every point and short line
    /// that passes lies in the cover and in the cells, the index answers as
    /// the scan, and a polyline answers as segments tested at both ends.
    #[test]
    fn rv_long_segments_cover_fuzz() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut hits = 0usize;
        let mut cut = 0usize;
        for case in 0..400 {
            let r: f64 = [0.0, 1.0, 25.0, 700.0, 5000.0, 50_000.0, 500_000.0][case % 7];
            let a = ((rng.f() - 0.5) * 168.0, (rng.f() - 0.5) * 360.0);
            let len = [5e3, 5e4, 3e5, 1e6, 3e6, 9e6][(case / 7) % 6] * (0.5 + rng.f());
            let b = dest(a.0, a.1, rng.f() * std::f64::consts::TAU, len);
            // special cases: exactly 180 degrees apart, ends at the antimeridian
            let (a, b) = match case % 23 {
                0 => ((a.0 * 0.5, 170.0), (a.0 * 0.5 + 10.0, -10.0)),
                1 => ((a.0 * 0.5, 179.5), (a.0 * 0.5 + 3.0, 170.0)),
                2 => ((83.0, a.1), (84.5, wrap(a.1 + 170.0))),
                _ => (a, b),
            };
            let qa = Pt::from_ll(a.0, a.1);
            let qb = Pt::from_ll(b.0, b.1);
            let (a, b) = ((qa.lat(), qa.lon()), (qb.lat(), qb.lon()));
            let mid = dest(a.0, a.1, rng.f() * std::f64::consts::TAU, len * 0.3);
            let qm = Pt::from_ll(mid.0, mid.1);
            let mid = (qm.lat(), qm.lon());
            // a polyline a - b - mid, and the same with both ends tested
            let mut line = AroundSource::default();
            line.add_line(&[a, b, mid]);
            let mut both = AroundSource::default();
            both.segments
                .push(crate::geo::Segment::new(a.0, a.1, b.0, b.1));
            both.segments
                .push(crate::geo::Segment::new(b.0, b.1, mid.0, mid.1));
            // indexed copy with more segments far away
            let mut many = AroundSource::default();
            many.add_line(&[a, b, mid]);
            for _ in 0..40 {
                let c = (-a.0 * 0.5, wrap(a.1 + 90.0 + rng.f()));
                many.add_line(&[c, (c.0 + 0.001, wrap(c.1 + 0.001))]);
            }
            let mut plain_many = AroundSource::default();
            plain_many.segments = many.segments.clone();
            line.prepare(r);
            many.prepare(r);
            let rects = line.bbox_rects(r).into_owned();
            cut += (rects.len() > 6) as usize;
            let many_rects = many.bbox_rects(r).into_owned();
            let (ca, cb, cm) = (
                crate::geo::cartesian(a.0, a.1),
                crate::geo::cartesian(b.0, b.1),
                crate::geo::cartesian(mid.0, mid.1),
            );
            for k in 0..600 {
                let (u, v) = if k % 2 == 0 { (ca, cb) } else { (cb, cm) };
                let t = rng.f() * 1.04 - 0.02;
                let w = u.scale(1.0 - t).add(&v.scale(t));
                let w = w.scale(1.0 / w.dot(&w).sqrt());
                let (plat, plon) = (w.0.asin().to_degrees(), w.1.atan2(w.2).to_degrees());
                let off = r * [1.0, 0.999, 1.001, 1.02, 0.5][k % 5] + rng.f() * 2.0;
                let (qlat, qlon) = dest(plat, plon, rng.f() * std::f64::consts::TAU, off);
                let p = Pt::from_ll(qlat, qlon);
                let q = Pt::from_ll(
                    (p.lat() + (rng.f() - 0.5) * 0.002).clamp(-90.0, 90.0),
                    wrap(p.lon() + (rng.f() - 0.5) * 0.002),
                );
                for g in [EGeom::Point(p), EGeom::Line(vec![Some(p), Some(q)])] {
                    let want = around_match(&both, &g, r);
                    assert_eq!(
                        around_match(&line, &g, r),
                        want,
                        "case {case} {a:?} {b:?} {mid:?} r {r}: {g:?}"
                    );
                    assert_eq!(
                        around_match(&many, &g, r),
                        around_match(&plain_many, &g, r),
                        "index: case {case} {a:?} {b:?} r {r}: {g:?}"
                    );
                    if want {
                        hits += 1;
                        let mut bx = Rect::point(p);
                        if matches!(g, EGeom::Line(_)) {
                            bx.extend(q);
                        }
                        let bx = if matches!(g, EGeom::Point(_)) {
                            bx
                        } else {
                            bx.arc_box()
                        };
                        if !bx.may_cross() {
                            assert!(
                                rects.iter().any(|x| grow(x).intersects(&bx)),
                                "outside the cover: case {case} {a:?} {b:?} {mid:?} r {r}: {g:?}"
                            );
                            assert!(
                                many.near_box(&many_rects, &bx),
                                "outside the cells: case {case} {a:?} {b:?} {mid:?} r {r}: {g:?}"
                            );
                        }
                    }
                }
            }
        }
        eprintln!("rv_long: {hits} hits, {cut} cut covers");
        assert!(hits > 50_000 && cut > 50, "{hits} {cut}");
    }
}

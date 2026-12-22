//! The `out` statement (docs/spec/output.md §5–§7, §11).

use super::{Abort, Engine};
use crate::store::Kind;
use super::geom::{way_vertices, way_vertices_by_state};
use super::set::Set;
use crate::geo::{BBox, Pt, Rect, ilon_of_x, lat_of, lon_of};
use crate::model::*;
use crate::output::flags::*;
use crate::output::{GeomOut, Item, TagList, LatLon, MemberGeom, MetaOut, calc_bounds, combine_bounds, pbf};
use crate::ql::ast::{GeomMode, Order, OutFormat, OutMode, OutOpts};
use anyhow::Result;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::io::Write;

pub fn out_flags(o: &OutOpts) -> u32 {
    let mut fl = if o.count {
        ID | COUNT | TAGS
    } else {
        match o.mode {
            OutMode::Ids => ID,
            OutMode::Skel => ID | COORDS | NDS | MEMBERS,
            OutMode::Body => ID | COORDS | NDS | MEMBERS | TAGS,
            OutMode::Tags => ID | TAGS,
            OutMode::Meta => ID | COORDS | NDS | MEMBERS | TAGS | VERSION | META,
        }
    };
    match o.geom {
        GeomMode::Geom => fl |= GEOMETRY | BOUNDS,
        GeomMode::Bb => fl |= BOUNDS,
        GeomMode::Center => fl |= CENTER,
        GeomMode::None => {}
    }
    if o.noids {
        fl &= !ID;
    }
    fl
}

fn ll(p: Pt) -> LatLon {
    (p.lat(), p.lon())
}

fn plain_minmax(pts: &[LatLon]) -> Option<(f64, f64, f64, f64)> {
    if pts.is_empty() {
        return None;
    }
    let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for (lat, lon) in pts {
        b.0 = b.0.min(*lat);
        b.1 = b.1.min(*lon);
        b.2 = b.2.max(*lat);
        b.3 = b.3.max(*lon);
    }
    Some(b)
}

pub fn inside_clip(p: Pt, b: &BBox) -> bool {
    use crate::geo::{ilat, ilon};
    let (s, n, w, e) = (ilat(b.south), ilat(b.north), ilon(b.west), ilon(b.east));
    let lo = p.ilon();
    s <= p.y && p.y <= n && if w <= e { w <= lo && lo <= e } else { lo >= w || lo <= e }
}

/// Geometry of a way for printing.
/// Position used by the C++ code for missing nodes in `bb`/`center`.
const SENTINEL: LatLon = (-91.0, -214.7483648);

/// Whether a way with a missing node keeps the positions of its other nodes
/// in C++: only when its C++ index stores geometry (compound, bit 0 clear).
pub(crate) fn cpp_keeps_partial_way(idx: u32) -> bool {
    idx & 0x8000_0000 != 0 && idx & 1 == 0
}

/// Way positions as the C++ geometry store yields them: with a missing
/// node, only ways whose C++ index stores geometry (compound, bit 0 clear)
/// keep their other positions; others do not have a geometry at all.
pub fn cpp_way_positions(v: Vec<Option<Pt>>, idx: u32) -> Vec<Option<Pt>> {
    if v.iter().any(|p| p.is_none()) && !cpp_keeps_partial_way(idx) {
        return Vec::new();
    }
    v
}

/// Way positions inside a bbox, with the neighbours of segments that cross it.
pub fn clip_way(v: &[Option<Pt>], b: &BBox) -> Vec<Option<Pt>> {
    let n = v.len();
    (0..n)
        .map(|i| {
            let p = v[i]?;
            let seg = |a: Option<Pt>, c: Pt| a.is_some_and(|a| crate::geo::bbox_intersects(b, ll(a), ll(c)));
            let keep = inside_clip(p, b) || (i > 0 && seg(v[i - 1], p)) || (i + 1 < n && v[i + 1].is_some_and(|nx| crate::geo::bbox_intersects(b, ll(p), ll(nx))));
            keep.then_some(p)
        })
        .collect()
}

/// Positions of a relation's member way next to or inside a bbox.
pub fn clip_member_way(v: &[Option<Pt>], b: &BBox) -> Vec<Option<Pt>> {
    let n = v.len();
    let inside = |p: Option<Pt>| p.is_some_and(|p| inside_clip(p, b));
    (0..n).map(|i| (inside(v[i]) || (i > 0 && inside(v[i - 1])) || (i + 1 < n && inside(v[i + 1]))).then_some(v[i]).flatten()).collect()
}

/// Geometry of a way for printing. Missing nodes are invalid positions in
/// `geom` and the C++ sentinel coordinate in `bb`/`center`.
pub fn way_geom(v: &[Option<Pt>], fl: u32, clip: Option<&BBox>) -> GeomOut {
    let mut g = GeomOut::default();
    if fl & GEOMETRY != 0 {
        if v.is_empty() {
            g.way_pts = Some(Vec::new());
            g.bounds = Some((100.0, 200.0, 100.0, 200.0));
            return g;
        }
        let pts: Vec<Option<LatLon>> = match clip {
            None => v.iter().map(|p| p.map(ll)).collect(),
            Some(b) => clip_way(v, b).into_iter().map(|p| p.map(ll)).collect(),
        };
        let valid: Vec<LatLon> = pts.iter().flatten().copied().collect();
        g.bounds = calc_bounds(valid.iter());
        g.center = g.bounds.map(|b| crate::output::bounds_center(&b));
        g.way_pts = Some(pts);
        return g;
    }
    let pts: Vec<LatLon> = v.iter().map(|p| p.map(ll).unwrap_or(SENTINEL)).collect();
    if let Some(b) = plain_minmax(&pts) {
        if fl & BOUNDS != 0 {
            g.bounds = Some(b);
        }
        if fl & CENTER != 0 {
            g.center = Some(((b.0 + b.2) / 2.0, (b.1 + b.3) / 2.0));
        }
    }
    g
}

#[cfg(test)]
thread_local! {
    /// Turns off `bb` and `center` from stored boxes.
    pub(super) static BOXES_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `bb` and `center` from a stored box, which is the box of the positions
/// `way_geom` and `rel_geom` take their minimum and maximum of: the same
/// numbers, as the decoding of a coordinate keeps its order.
fn box_geom(b: &Rect, fl: u32) -> GeomOut {
    let mut g = GeomOut::default();
    if b.is_empty() {
        return g;
    }
    let b = (lat_of(b.y0), lon_of(ilon_of_x(b.x0)), lat_of(b.y1), lon_of(ilon_of_x(b.x1)));
    if fl & BOUNDS != 0 {
        g.bounds = Some(b);
    }
    if fl & CENTER != 0 {
        g.center = Some(((b.0 + b.2) / 2.0, (b.1 + b.3) / 2.0));
    }
    g
}

/// Elements prepared and printed at a time.
const WINDOW: usize = 8192;
/// The same for PBF: whole blocks, enough of them for the thread pool.
const PBF_WINDOW: usize = 8 * pbf::BLOCK;

/// Print windows whose meta data is fetched at once (512k elements, about
/// 25 MB of meta data): the elements of one window are spread over many
/// meta chunks, which the following windows need again.
const fn meta_windows(window: usize) -> usize {
    (512 << 10) / window
}

/// The elements whose meta data is fetched with window `i`.
fn meta_span<T>(all: &[T], i: usize, window: usize) -> &[T] {
    &all[i * window..((i + meta_windows(window)) * window).min(all.len())]
}

/// The meta data of the elements of window `i` (`len` elements) out of
/// that of its span, which holds one entry per element in print order;
/// empty when no meta data is printed.
fn meta_window(metas: &[Option<Meta>], i: usize, len: usize, window: usize) -> &[Option<Meta>] {
    let start = (i % meta_windows(window)) * window;
    metas.get(start..start + len).unwrap_or(&[])
}

/// What is printed for element `k` of a window: its meta data and user name.
fn meta_out<'a>(mw: &[Option<Meta>], k: usize, users: &'a HashMap<u32, String>) -> Option<MetaOut<'a>> {
    let m = (*mw.get(k)?)?;
    Some(MetaOut { meta: m, user: users.get(&m.uid).map(|s| s.as_str()) })
}

impl<'s, W: Write> Engine<'s, W> {
    pub fn print(&mut self, s: &Set, o: &OutOpts) -> Result<()> {
        let fl = out_flags(o);
        let mut remaining = o.limit.unwrap_or(u64::MAX);
        if o.count {
            if remaining == 0 {
                return Ok(());
            }
            let mut tags = vec![
                ("nodes".to_string(), s.nodes.len().to_string()),
                ("ways".to_string(), s.ways.len().to_string()),
                ("relations".to_string(), s.rels.len().to_string()),
            ];
            let mut total = s.nodes.len() + s.ways.len() + s.rels.len();
            if self.area_level {
                tags.push(("areas".to_string(), s.areas.len().to_string()));
                total += s.areas.len();
            }
            tags.push(("total".to_string(), total.to_string()));
            self.p.item(&Item::Derived { tname: "count", id: 0, tags: TagList::Pairs(&tags) }, fl, &GeomOut::default(), None)?;
            return Ok(());
        }
        let mut window = WINDOW;
        if *self.p.format() == OutFormat::Pbf {
            window = PBF_WINDOW;
            // Areas and derived elements come last: fail before the others go out.
            if ((s.nodes.len() + s.ways.len() + s.rels.len()) as u64) < remaining {
                for (found, what) in [(!s.areas.is_empty(), "areas"), (!s.derived.is_empty(), "derived elements")] {
                    if found {
                        return Err(Abort(pbf::no_place_for(what)).into());
                    }
                }
            }
        }
        let qt = o.order == Order::Quadtile;
        let clip = o.geom_bbox.as_ref();
        let want_meta = fl & META != 0;
        // At `NOW`, C++ prints attic elements of a set (left by `retro`)
        // only without tags, and without geometry.
        let now = self.f.time() == NOW;
        let history = self.f.has_read_history();
        let shown = |expires: Stamp| expires == NOW || !now || fl & TAGS == 0;

        // Nodes
        let mut nodes: Vec<&Node> = if history {
            s.nodes.iter().filter(|n| shown(n.expires)).collect()
        } else {
            s.nodes.iter().collect()
        };
        if qt {
            if history {
                nodes.sort_by_key(|n| (n.expires != NOW, crate::geo::tile_of(n.pos), n.id));
            } else {
                nodes.sort_by_key(|n| (crate::geo::tile_of(n.pos), n.id));
            }
        } else if history {
            nodes.sort_by_key(|n| (n.id, n.expires != NOW));
        }
        let nodes: Vec<&Node> = nodes.into_iter().take(remaining.min(usize::MAX as u64) as usize).collect();
        remaining -= nodes.len() as u64;
        let no_geom = GeomOut::default();
        // Elements are prepared and printed in windows to bound memory.
        let mut metas: Vec<Option<Meta>> = Vec::new();
        for (i, win) in nodes.chunks(window).enumerate() {
            if want_meta && i % meta_windows(window) == 0 {
                metas = self.print_meta(meta_span(&nodes, i, window))?;
            }
            let mw = meta_window(&metas, i, win.len(), window);
            let users = self.users_for(mw.iter().flatten())?;
            let list: Vec<(Item, GeomOut, Option<MetaOut>)> = win
                .iter()
                .enumerate()
                .map(|(k, n)| (Item::Node(n), GeomOut::default(), meta_out(mw, k, &users)))
                .collect();
            self.p.items(&list, fl)?;
            self.check()?;
        }

        // Ways
        let mut ways: Vec<&Way> = if history {
            s.ways.iter().filter(|w| shown(w.expires)).collect()
        } else {
            s.ways.iter().collect()
        };
        if qt {
            if history {
                ways.sort_by_key(|w| (w.expires != NOW, crate::geo::cpp_index_order(w.idx), w.id));
            } else {
                ways.sort_by_key(|w| (crate::geo::cpp_index_order(w.idx), w.id));
            }
        } else if history {
            ways.sort_by_key(|w| (w.id, w.expires != NOW));
        }
        let ways: Vec<&Way> = ways.into_iter().take(remaining.min(usize::MAX as u64) as usize).collect();
        remaining -= ways.len() as u64;
        let need_geom = fl & (GEOMETRY | BOUNDS | CENTER) != 0;
        // `bb` and `center` of a way with all its nodes come from its box
        let boxes = fl & GEOMETRY == 0;
        #[cfg(test)]
        let boxes = boxes && !BOXES_OFF.get();
        let by_box = |w: &Way| boxes && w.expires == NOW && !w.missing && !w.bbox.is_empty();
        let mut metas: Vec<Option<Meta>> = Vec::new();
        for (i, win) in ways.chunks(window).enumerate() {
            // the vertices of a window are dropped with it
            let _scope = self.f.limits.mem_scope();
            let needs_vertices: Vec<_> = if need_geom {
                win.iter().copied().filter(|w| !by_box(w) && !(now && w.expires != NOW)).collect()
            } else {
                Vec::new()
            };
            let historical = history && needs_vertices.iter().any(|w| w.expires != NOW);
            let mut attic_verts = if historical { way_vertices_by_state(&self.f, &needs_vertices)? } else { HashMap::default() };
            let mut verts = if historical || needs_vertices.is_empty() { HashMap::default() } else { way_vertices(&self.f, &needs_vertices)? };
            if want_meta && i % meta_windows(window) == 0 {
                metas = self.print_meta(meta_span(&ways, i, window))?;
            }
            let mw = meta_window(&metas, i, win.len(), window);
            let users = self.users_for(mw.iter().flatten())?;
            let list: Vec<(Item, GeomOut, Option<MetaOut>)> = win
                .iter()
                .enumerate()
                .map(|(k, w)| {
                    let g = match if historical { attic_verts.remove(&(w.id, w.expires)) } else { verts.remove(&w.id) } {
                        Some(v) => way_geom(&cpp_way_positions(v, w.idx), fl, clip),
                        None if need_geom && by_box(w) => box_geom(&w.bbox, fl),
                        None => GeomOut::default(),
                    };
                    (Item::Way(w), g, meta_out(mw, k, &users))
                })
                .collect();
            self.p.items(&list, fl)?;
            self.check()?;
        }

        // Relations
        let mut rels: Vec<&Relation> = if history {
            s.rels.iter().filter(|r| shown(r.expires)).collect()
        } else {
            s.rels.iter().collect()
        };
        if qt {
            if history {
                rels.sort_by_key(|r| (r.expires != NOW, crate::geo::cpp_index_order(r.idx), r.id));
            } else {
                rels.sort_by_key(|r| (crate::geo::cpp_index_order(r.idx), r.id));
            }
        } else if history {
            rels.sort_by_key(|r| (r.id, r.expires != NOW));
        }
        let rels: Vec<&Relation> = rels.into_iter().take(remaining.min(usize::MAX as u64) as usize).collect();
        remaining -= rels.len() as u64;
        let mut metas: Vec<Option<Meta>> = Vec::new();
        for (i, win) in rels.chunks(window).enumerate() {
            let _scope = self.f.limits.mem_scope();
            if want_meta && i % meta_windows(window) == 0 {
                metas = self.print_meta(meta_span(&rels, i, window))?;
            }
            let mw = meta_window(&metas, i, win.len(), window);
            let users = self.users_for(mw.iter().flatten())?;
            let boxed = if need_geom && boxes && clip.is_none() && (!history || win.iter().all(|r| r.expires == NOW)) { self.rels_by_box(win)? } else { HashSet::default() };
            let open: Vec<&Relation> = win.iter().copied().filter(|r| !boxed.contains(&r.id) && !(now && r.expires != NOW)).collect();
            let (npos, wverts) = if need_geom { self.member_geometry(&open)? } else { (HashMap::default(), HashMap::default()) };
            let list: Vec<(Item, GeomOut, Option<MetaOut>)> = win
                .iter()
                .enumerate()
                .map(|(k, r)| {
                    let g = if boxed.contains(&r.id) {
                        box_geom(&r.bbox, fl)
                    } else if need_geom && !(now && r.expires != NOW) {
                        rel_geom(r, fl, clip, &npos, &wverts)
                    } else {
                        GeomOut::default()
                    };
                    (Item::Relation(r), g, meta_out(mw, k, &users))
                })
                .collect();
            self.p.items(&list, fl)?;
            self.check()?;
        }

        // Areas (only when the query uses areas)
        if self.area_level {
            let mut areas: Vec<&Area> = s.areas.iter().collect();
            if qt {
                areas.sort_by_key(|a| (crate::geo::cpp_index_order(a.idx), a.id));
            }
            let areas: Vec<&Area> = areas.into_iter().take(remaining.min(usize::MAX as u64) as usize).collect();
            remaining -= areas.len() as u64;
            for a in areas {
                self.p.item(&Item::Derived { tname: "area", id: a.id, tags: TagList::Sorted(&a.tags) }, fl, &no_geom, None)?;
            }
        }

        // Derived elements
        let mut derived: Vec<&super::set::Derived> = s.derived.iter().collect();
        derived.sort_by_key(|d| d.id);
        for d in derived.into_iter().take(remaining.min(usize::MAX as u64) as usize) {
            let g = GeomOut { derived: d.geom.clone(), ..Default::default() };
            self.p.item(&Item::Derived { tname: &d.tname, id: d.id, tags: TagList::Pairs(&d.tags) }, fl, &g, None)?;
        }
        Ok(())
    }

    fn print_meta<T: crate::update::Stored>(&self, elems: &[&T]) -> Result<Vec<Option<Meta>>> {
        if !self.f.has_read_history() || elems.iter().all(|e| e.expires() == NOW) {
            return self.f.meta_in_order(T::KIND, &elems.iter().map(|e| (e.cell(), e.id())).collect::<Vec<_>>());
        }
        let metas = self.f.metas_of(elems)?;
        Ok(elems.iter().map(|e| metas.get(&e.set_key()).copied()).collect())
    }

    fn users_for<'m>(&self, metas: impl Iterator<Item = &'m Meta>) -> Result<HashMap<u32, String>> {
        let mut out = HashMap::default();
        for m in metas {
            if let std::collections::hash_map::Entry::Vacant(e) = out.entry(m.uid) {
                if let Some(n) = self.f.user_name(m.uid)? {
                    e.insert(n);
                }
            }
        }
        Ok(out)
    }

    /// The relations whose `bb` and `center` come from their stored box:
    /// the box of their member nodes and the boxes of their member ways,
    /// when every member node exists and every member way that exists has
    /// all its nodes (missing ones enter `rel_geom` as the C++ sentinel),
    /// and the box is less than 180 degrees wide (`rel_geom` treats wider
    /// boxes as across the antimeridian). Member ways are read without their
    /// nodes: a route has thousands of them.
    fn rels_by_box(&self, rels: &[&Relation]) -> Result<HashSet<Id>> {
        let mut nids = Vec::new();
        let mut wids = Vec::new();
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
        let nodes: HashSet<Id> = self.f.snap.cells_of(Kind::Node, &nids)?.into_iter().map(|(id, _)| id).collect();
        let broken: HashSet<Id> = self.f.ways_untagged(&wids)?.into_iter().filter(|w| w.missing).map(|w| w.id).collect();
        Ok(rels
            .iter()
            .filter(|r| {
                (r.bbox.is_empty() || r.bbox.x1 - r.bbox.x0 < 1_790_000_000)
                    && r.members.iter().all(|m| match m.mtype {
                        ElemType::Node => nodes.contains(&m.id),
                        ElemType::Way => !broken.contains(&m.id),
                        _ => true,
                    })
            })
            .map(|r| r.id)
            .collect())
    }

    #[allow(clippy::type_complexity)]
    pub fn member_geometry(&self, rels: &[&Relation]) -> Result<(HashMap<Id, Pt>, HashMap<Id, (u32, Vec<Option<Pt>>)>)> {
        let mut nids = Vec::new();
        let mut wids = Vec::new();
        for r in rels {
            for m in &r.members {
                match m.mtype {
                    ElemType::Node => nids.push(m.id),
                    ElemType::Way => wids.push(m.id),
                    _ => {}
                }
            }
        }
        wids.sort_unstable();
        wids.dedup();
        let ways = self.f.ways_untagged(&wids)?;
        let mut wverts = way_vertices(&self.f, &ways)?;
        let mut out = HashMap::default();
        for w in &ways {
            if let Some(v) = wverts.remove(&w.id) {
                out.insert(w.id, (w.idx, cpp_way_positions(v, w.idx)));
            }
        }
        let npos = self.f.node_positions(&nids)?;
        Ok((npos, out))
    }
}

fn rel_geom(r: &Relation, fl: u32, clip: Option<&BBox>, npos: &HashMap<Id, Pt>, wverts: &HashMap<Id, (u32, Vec<Option<Pt>>)>) -> GeomOut {
    let mut g = GeomOut::default();
    // Way member positions; empty if the way is missing, and with a box (as
    // C++, which reads the member ways by their index) if the cell of its
    // index does not meet the box: "geometry": [] instead of nulls.
    let way_pts = |id: Id| -> Vec<Option<Pt>> {
        match wverts.get(&id) {
            Some((idx, _)) if clip.is_some_and(|b| !crate::geo::cpp_index_meets(*idx, b)) => Vec::new(),
            Some((_, v)) => v.clone(),
            None => Vec::new(),
        }
    };
    if fl & GEOMETRY != 0 {
        let mut members = Vec::with_capacity(r.members.len());
        let mut parts = Vec::new();
        for m in &r.members {
            match m.mtype {
                ElemType::Node => {
                    let p = npos.get(&m.id).copied().filter(|p| clip.is_none_or(|b| inside_clip(*p, b)));
                    if let Some(p) = p {
                        let q = ll(p);
                        parts.push((q.0, q.1, q.0, q.1));
                    }
                    members.push(MemberGeom::Node(p.map(ll)));
                }
                ElemType::Way => {
                    let v = way_pts(m.id);
                    let pts: Vec<Option<LatLon>> = match clip {
                        None => v.iter().map(|p| p.map(ll)).collect(),
                        Some(b) => clip_member_way(&v, b).into_iter().map(|p| p.map(ll)).collect(),
                    };
                    let valid: Vec<LatLon> = pts.iter().flatten().copied().collect();
                    if let Some(b) = calc_bounds(valid.iter()) {
                        parts.push(b);
                    }
                    members.push(MemberGeom::Way(pts));
                }
                _ => members.push(MemberGeom::Relation),
            }
        }
        g.bounds = combine_bounds(&parts);
        g.center = g.bounds.map(|b| crate::output::bounds_center(&b));
        g.members = Some(members);
        return g;
    }
    // C++ quirk: missing node members and missing way nodes enter the box
    // as the sentinel coordinate.
    let mut pts: Vec<LatLon> = Vec::new();
    for m in &r.members {
        match m.mtype {
            ElemType::Node => pts.push(npos.get(&m.id).map(|p| ll(*p)).unwrap_or(SENTINEL)),
            ElemType::Way => pts.extend(way_pts(m.id).into_iter().map(|p| p.map(ll).unwrap_or(SENTINEL))),
            _ => {}
        }
    }
    let Some(mut b) = plain_minmax(&pts) else { return g };
    if b.3 - b.1 >= 180.0 {
        let mut minlon = 200.0f64;
        let mut maxlon = -200.0f64;
        for (_, lon) in &pts {
            if *lon >= 0.0 {
                minlon = minlon.min(*lon);
            } else {
                maxlon = maxlon.max(*lon);
            }
        }
        b.1 = minlon;
        b.3 = maxlon;
    }
    if fl & BOUNDS != 0 {
        g.bounds = Some(b);
    }
    if fl & CENTER != 0 {
        g.center = Some(((b.0 + b.2) / 2.0, (b.1 + b.3) / 2.0));
    }
    g
}

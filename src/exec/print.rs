//! The `out` statement (docs/spec/output.md §5–§7, §11).

use super::geom::{way_vertices, way_vertices_by_state};
use super::set::{HasId, Set, sort_by_place};
use super::{Abort, Engine};
use crate::geo::{BBox, Pt, Rect, ilon_of_x, lat_of, lon_of};
use crate::model::*;
use crate::output::flags::*;
use crate::output::{
    GeomOut, Item, LatLon, MemberGeom, MetaOut, TagList, calc_bounds, combine_bounds, pbf,
};
use crate::ql::ast::{GeomMode, Order, OutFormat, OutMode, OutOpts};
use anyhow::Result;
use rustc_hash::FxHashMap as HashMap;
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
    s <= p.y
        && p.y <= n
        && if w <= e {
            w <= lo && lo <= e
        } else {
            lo >= w || lo <= e
        }
}

/// Way positions inside a bbox, with the neighbours of segments that cross it.
pub fn clip_way(v: &[Option<Pt>], b: &BBox) -> Vec<Option<Pt>> {
    let n = v.len();
    (0..n)
        .map(|i| {
            let p = v[i]?;
            let seg = |a: Option<Pt>, c: Pt| {
                a.is_some_and(|a| crate::geo::bbox_intersects(b, ll(a), ll(c)))
            };
            let keep = inside_clip(p, b)
                || (i > 0 && seg(v[i - 1], p))
                || (i + 1 < n
                    && v[i + 1].is_some_and(|nx| crate::geo::bbox_intersects(b, ll(p), ll(nx))));
            keep.then_some(p)
        })
        .collect()
}

/// Positions of a relation's member way next to or inside a bbox; an empty
/// list if the way is outside.
pub fn clip_member_way(v: &[Option<Pt>], b: &BBox) -> Vec<Option<Pt>> {
    let n = v.len();
    let inside = |p: Option<Pt>| p.is_some_and(|p| inside_clip(p, b));
    if !v.iter().any(|p| inside(*p)) {
        return Vec::new();
    }
    (0..n)
        .map(|i| {
            (inside(v[i]) || (i > 0 && inside(v[i - 1])) || (i + 1 < n && inside(v[i + 1])))
                .then_some(v[i])
                .flatten()
        })
        .collect()
}

/// Geometry of a way for printing. `bb` and `center` are those of the nodes
/// that exist, also with a box.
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
    let pts: Vec<LatLon> = v.iter().flatten().copied().map(ll).collect();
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
    /// Overrides `POINTS`.
    pub(super) static POINTS_MAX: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// `bb` and `center` from a stored box, which is the box of the positions
/// `way_geom` and `rel_geom` take their minimum and maximum of: the same
/// numbers, as the decoding of a coordinate keeps its order.
fn box_geom(b: &Rect, fl: u32) -> GeomOut {
    let mut g = GeomOut::default();
    if b.is_empty() {
        return g;
    }
    let b = (
        lat_of(b.y0),
        lon_of(ilon_of_x(b.x0)),
        lat_of(b.y1),
        lon_of(ilon_of_x(b.x1)),
    );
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
const PBF_WINDOW: usize = 8 * pbf::BLOCK;

/// Nodes whose positions are read at once for the ways of several windows:
/// the nodes of one window lie in many node chunks, which the following
/// windows need again.
const POINTS: usize = 1 << 20;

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
fn meta_out<'a>(
    mw: &[Option<Meta>],
    k: usize,
    users: &'a HashMap<u32, String>,
) -> Option<MetaOut<'a>> {
    let m = (*mw.get(k)?)?;
    Some(MetaOut {
        meta: m,
        user: users.get(&m.uid).map(|s| s.as_str()),
    })
}

/// Options shared by all groups of one out statement.
struct Print<'a> {
    fl: u32,
    remaining: u64,
    window: usize,
    qt: bool,
    clip: Option<&'a BBox>,
    now: bool,
    history: bool,
}

impl Print<'_> {
    fn limit<T>(&mut self, group: &mut Vec<T>) {
        group.truncate(self.remaining.min(usize::MAX as u64) as usize);
        self.remaining -= group.len() as u64;
    }

    fn select<'a, T: HasId>(&mut self, group: &'a [T]) -> Vec<&'a T> {
        if self.remaining == 0 {
            return Vec::new();
        }
        // At NOW, C++ prints past states left by retro only without tags.
        let mut elems: Vec<_> = if self.history && self.now && self.fl & TAGS != 0 {
            group.iter().filter(|e| e.key().1 == NOW).collect()
        } else {
            group.iter().collect()
        };
        if self.qt {
            sort_by_place(&mut elems);
        } else if self.history {
            elems.sort_by_key(|e| (e.id(), e.key().1 != NOW));
        }
        self.limit(&mut elems);
        elems
    }

    fn geometry(&self, expires: Stamp) -> Geometry {
        if self.fl & (GEOMETRY | BOUNDS | CENTER) == 0 || (self.now && expires != NOW) {
            return Geometry::Skip;
        }
        #[cfg(test)]
        if BOXES_OFF.get() {
            return Geometry::Read;
        }
        if self.fl & GEOMETRY == 0 && expires == NOW {
            Geometry::Box
        } else {
            Geometry::Read
        }
    }

    fn relation_geometry(&self, r: &Relation) -> Geometry {
        match self.geometry(r.expires) {
            // rel_geom treats a wider box as one across the antimeridian.
            Geometry::Box if !r.bbox.is_empty() && r.bbox.x1 - r.bbox.x0 >= 1_790_000_000 => {
                Geometry::Read
            }
            source => source,
        }
    }
}

#[derive(PartialEq)]
enum Geometry {
    Skip,
    Box,
    Read,
}

enum WayPoints {
    ById(HashMap<Id, Vec<Option<Pt>>>),
    ByState(HashMap<(Id, Stamp), Vec<Option<Pt>>>),
}

impl WayPoints {
    fn take(&mut self, w: &Way) -> Option<Vec<Option<Pt>>> {
        match self {
            Self::ById(verts) => verts.remove(&w.id),
            Self::ByState(verts) => verts.remove(&(w.id, w.expires)),
        }
    }
}

/// PBF cannot represent areas or derived elements. Fail before writing
/// anything if the limit reaches them.
fn window_size(format: &OutFormat, s: &Set, remaining: u64) -> Result<usize> {
    if *format != OutFormat::Pbf {
        return Ok(WINDOW);
    }
    if ((s.nodes.len() + s.ways.len() + s.rels.len()) as u64) < remaining {
        for (found, what) in [
            (!s.areas.is_empty(), "areas"),
            (!s.derived.is_empty(), "derived elements"),
        ] {
            if found {
                return Err(Abort(pbf::no_place_for(what)).into());
            }
        }
    }
    Ok(PBF_WINDOW)
}

impl<'s, W: Write> Engine<'s, W> {
    pub fn print(&mut self, s: &Set, o: &OutOpts) -> Result<()> {
        let remaining = o.limit.unwrap_or(u64::MAX);
        if remaining == 0 {
            return Ok(());
        }
        let fl = out_flags(o);
        if o.count {
            return self.print_count(s, fl);
        }
        let mut out = Print {
            fl,
            remaining,
            window: window_size(self.p.format(), s, remaining)?,
            qt: o.order == Order::Quadtile,
            clip: o.geom_bbox.as_ref(),
            now: self.f.time() == NOW,
            history: self.f.has_read_history(),
        };
        self.print_nodes(&s.nodes, &mut out)?;
        self.print_ways(&s.ways, &mut out)?;
        self.print_relations(&s.rels, &mut out)?;
        self.print_areas_and_derived(s, &mut out)
    }

    fn print_count(&mut self, s: &Set, fl: u32) -> Result<()> {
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
        self.p.item(
            &Item::Derived {
                tname: "count",
                id: 0,
                tags: TagList::Pairs(&tags),
            },
            fl,
            &GeomOut::default(),
            None,
        )?;
        Ok(())
    }

    fn window_meta<'a, T: crate::update::Stored>(
        &self,
        out: &Print,
        all: &[&T],
        i: usize,
        len: usize,
        metas: &'a mut Vec<Option<Meta>>,
    ) -> Result<(&'a [Option<Meta>], HashMap<u32, String>)> {
        if out.fl & META != 0 && i % meta_windows(out.window) == 0 {
            *metas = self.print_meta(meta_span(all, i, out.window))?;
        }
        let mw = meta_window(metas, i, len, out.window);
        Ok((mw, self.users_for(mw.iter().flatten())?))
    }

    fn write_window<'a>(
        &mut self,
        items: impl Iterator<Item = (Item<'a>, GeomOut)>,
        fl: u32,
        mw: &[Option<Meta>],
        users: &HashMap<u32, String>,
    ) -> Result<()> {
        let list: Vec<_> = items
            .enumerate()
            .map(|(k, (item, geom))| (item, geom, meta_out(mw, k, users)))
            .collect();
        self.p.items(&list, fl)?;
        self.check()
    }

    fn print_nodes(&mut self, nodes: &[Node], out: &mut Print) -> Result<()> {
        let nodes = out.select(nodes);
        let mut metas = Vec::new();
        for (i, win) in nodes.chunks(out.window).enumerate() {
            let (mw, users) = self.window_meta(out, &nodes, i, win.len(), &mut metas)?;
            let items = win.iter().map(|n| (Item::Node(n), GeomOut::default()));
            self.write_window(items, out.fl, mw, &users)?;
        }
        Ok(())
    }

    fn print_ways(&mut self, ways: &[Way], out: &mut Print) -> Result<()> {
        let ways = out.select(ways);
        let mut metas = Vec::new();
        // From the window `ready` on, the positions are not in the cache. The
        // first window reads its own: it shall be printed soon.
        let (mut ready, mut span) = (1, 2);
        for (i, win) in ways.chunks(out.window).enumerate() {
            let _scope = self.f.limits.mem_scope();
            if i == ready {
                ready += self.load_way_points(&ways[i * out.window..], span, out)?;
                span *= 2;
            }
            let mut points = self.print_way_points(win, out)?;
            let (mw, users) = self.window_meta(out, &ways, i, win.len(), &mut metas)?;
            let items = win.iter().map(|w| {
                let g = match out.geometry(w.expires) {
                    Geometry::Skip => GeomOut::default(),
                    Geometry::Box => box_geom(&w.bbox, out.fl),
                    Geometry::Read => points
                        .take(w)
                        .map(|v| way_geom(&v, out.fl, out.clip))
                        .unwrap_or_default(),
                };
                (Item::Way(w), g)
            });
            self.write_window(items, out.fl, mw, &users)?;
        }
        Ok(())
    }

    /// Reads the node positions for the first of these ways into the cache:
    /// for one window, or for up to `span` of them with at most `POINTS` nodes
    /// together, or as many as take half of the memory left. Returns the number
    /// of windows.
    fn load_way_points(&self, ways: &[&Way], span: usize, out: &Print) -> Result<usize> {
        let most = POINTS.min(self.f.limits.pairs_room() / 8);
        #[cfg(test)]
        let most = POINTS_MAX.get().unwrap_or(most);
        let mut ids = Vec::new();
        let mut windows = 0;
        for win in ways.chunks(out.window).take(span) {
            let before = ids.len();
            for w in win {
                if out.geometry(w.expires) == Geometry::Read {
                    ids.extend_from_slice(&w.nodes);
                }
            }
            if windows > 0 && ids.len() > most {
                ids.truncate(before);
                break;
            }
            windows += 1;
        }
        self.f.load_positions(ids)?;
        Ok(windows)
    }

    fn print_way_points(&self, win: &[&Way], out: &Print) -> Result<WayPoints> {
        let open: Vec<_> = win
            .iter()
            .copied()
            .filter(|w| out.geometry(w.expires) == Geometry::Read)
            .collect();
        if open.is_empty() {
            return Ok(WayPoints::ById(HashMap::default()));
        }
        if out.history && open.iter().any(|w| w.expires != NOW) {
            return Ok(WayPoints::ByState(way_vertices_by_state(&self.f, &open)?));
        }
        Ok(WayPoints::ById(way_vertices(&self.f, &open)?))
    }

    fn print_relations(&mut self, rels: &[Relation], out: &mut Print) -> Result<()> {
        let rels = out.select(rels);
        let mut metas = Vec::new();
        for (i, win) in rels.chunks(out.window).enumerate() {
            let _scope = self.f.limits.mem_scope();
            let (mw, users) = self.window_meta(out, &rels, i, win.len(), &mut metas)?;
            let open: Vec<_> = win
                .iter()
                .copied()
                .filter(|r| out.relation_geometry(r) == Geometry::Read)
                .collect();
            let (npos, wverts) = if open.is_empty() {
                Default::default()
            } else {
                self.member_geometry(&open)?
            };
            let items = win.iter().map(|r| {
                let g = match out.relation_geometry(r) {
                    Geometry::Skip => GeomOut::default(),
                    Geometry::Box => box_geom(&r.bbox, out.fl),
                    Geometry::Read => rel_geom(r, out.fl, out.clip, &npos, &wverts),
                };
                (Item::Relation(r), g)
            });
            self.write_window(items, out.fl, mw, &users)?;
        }
        Ok(())
    }

    fn print_areas_and_derived(&mut self, s: &Set, out: &mut Print) -> Result<()> {
        let fl = out.fl;
        if self.area_level && out.remaining > 0 {
            let mut areas: Vec<&Area> = s.areas.iter().collect();
            if out.qt {
                sort_by_place(&mut areas);
            }
            out.limit(&mut areas);
            for a in areas {
                self.p.item(
                    &Item::Derived {
                        tname: "area",
                        id: a.id,
                        tags: TagList::Sorted(&a.tags),
                    },
                    fl,
                    &GeomOut::default(),
                    None,
                )?;
            }
        }

        if out.remaining == 0 {
            return Ok(());
        }
        let mut derived: Vec<&super::set::Derived> = s.derived.iter().collect();
        derived.sort_by_key(|d| d.id);
        out.limit(&mut derived);
        for d in derived {
            let g = GeomOut {
                derived: d.geom.clone(),
                ..Default::default()
            };
            self.p.item(
                &Item::Derived {
                    tname: &d.tname,
                    id: d.id,
                    tags: TagList::Pairs(&d.tags),
                },
                fl,
                &g,
                None,
            )?;
        }
        Ok(())
    }

    fn print_meta<T: crate::update::Stored>(&self, elems: &[&T]) -> Result<Vec<Option<Meta>>> {
        if !self.f.has_read_history() || elems.iter().all(|e| e.expires() == NOW) {
            return self.f.meta_in_order(
                T::KIND,
                &elems.iter().map(|e| (e.cell(), e.id())).collect::<Vec<_>>(),
            );
        }
        let metas = self.f.metas_of(elems)?;
        Ok(elems
            .iter()
            .map(|e| metas.get(&e.set_key()).copied())
            .collect())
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

    /// The positions of the member nodes and of the nodes of the member ways.
    pub fn member_geometry(
        &self,
        rels: &[&Relation],
    ) -> Result<(HashMap<Id, Pt>, HashMap<Id, Vec<Option<Pt>>>)> {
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
        Ok((self.f.node_positions(&nids)?, way_vertices(&self.f, &ways)?))
    }
}

fn rel_geom(
    r: &Relation,
    fl: u32,
    clip: Option<&BBox>,
    npos: &HashMap<Id, Pt>,
    wverts: &HashMap<Id, Vec<Option<Pt>>>,
) -> GeomOut {
    let mut g = GeomOut::default();
    // empty if the way is missing
    let way_pts = |id: Id| wverts.get(&id).map_or(&[][..], |v| v);
    if fl & GEOMETRY != 0 {
        let mut members = Vec::with_capacity(r.members.len());
        let mut parts = Vec::new();
        for m in &r.members {
            match m.mtype {
                ElemType::Node => {
                    let p = npos
                        .get(&m.id)
                        .copied()
                        .filter(|p| clip.is_none_or(|b| inside_clip(*p, b)));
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
                        Some(b) => clip_member_way(v, b)
                            .into_iter()
                            .map(|p| p.map(ll))
                            .collect(),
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
    let mut pts: Vec<LatLon> = Vec::new();
    for m in &r.members {
        match m.mtype {
            ElemType::Node => pts.extend(npos.get(&m.id).copied().map(ll)),
            ElemType::Way => pts.extend(way_pts(m.id).iter().flatten().copied().map(ll)),
            _ => {}
        }
    }
    let Some(mut b) = plain_minmax(&pts) else {
        return g;
    };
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

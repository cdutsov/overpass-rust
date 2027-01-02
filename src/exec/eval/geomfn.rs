// Contains code translated from C++ to Rust in 2026 from Overpass API,
// Copyright 2008-2018 Roland Olbricht et al. Modified by Chavdar Dutsov.
// GNU Affero General Public License, version 3 or later. See LICENSE and NOTICE.

//! Geometry functions of the evaluator: `length`, `trace`, `hull`, `poly`
//! (docs/spec/evaluators.md §10).

use super::polygon::polygon;
use crate::geo::{V3, cartesian, great_circle_dist};
use crate::output::{DGeom, LatLon};
use rustc_hash::FxHashMap;

fn gc(a: LatLon, b: LatLon) -> f64 {
    great_circle_dist(a.0, a.1, b.0, b.1)
}

/// Length in meters.
pub fn length(g: &DGeom) -> f64 {
    match g {
        // Folds start at +0.0: `Iterator::sum` for floats starts at -0.0.
        DGeom::Collection(c) | DGeom::PartialRel(c) => c.iter().map(length).fold(0.0, |a, b| a + b),
        DGeom::LineString(p) => p.windows(2).map(|w| gc(w[0], w[1])).fold(0.0, |a, b| a + b),
        DGeom::PartialWay(p) => {
            // A single valid run is the line; otherwise sum where both ends are known.
            p.windows(2)
                .filter_map(|w| match (w[0], w[1]) {
                    (Some(a), Some(b)) => Some(gc(a, b)),
                    _ => None,
                })
                .fold(0.0, |a, b| a + b)
        }
        _ => 0.0,
    }
}

fn lt(a: &LatLon, b: &LatLon) -> std::cmp::Ordering {
    a.0.partial_cmp(&b.0)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
}

fn collect_trace(g: &DGeom, nodes: &mut Vec<LatLon>, lines: &mut Vec<Vec<LatLon>>) {
    if let Some(c) = g.components() {
        for x in c {
            collect_trace(x, nodes, lines);
        }
    } else if let Some(l) = g.line() {
        lines.push(l);
    } else if let Some(ml) = g.multiline() {
        lines.extend(ml);
    } else if let Some(c) = g.center() {
        nodes.push(c);
    }
}

/// `trace(g)`: points and line pieces split where they touch.
pub fn trace(g: &DGeom) -> DGeom {
    let mut nodes = Vec::new();
    let mut lines = Vec::new();
    collect_trace(g, &mut nodes, &mut lines);
    nodes.sort_by(lt);
    nodes.dedup();
    let key = |p: &LatLon| (p.0.to_bits(), p.1.to_bits());
    let mut cnt: rustc_hash::FxHashMap<(u64, u64), u32> = rustc_hash::FxHashMap::default();
    for n in &nodes {
        *cnt.entry(key(n)).or_default() += 1;
    }
    for l in &lines {
        if l.is_empty() {
            continue;
        }
        *cnt.entry(key(&l[0])).or_default() += 2;
        *cnt.entry(key(l.last().unwrap())).or_default() += 2;
        for p in l.get(1..l.len().saturating_sub(1)).unwrap_or(&[]) {
            *cnt.entry(key(p)).or_default() += 1;
        }
    }
    let mut out: Vec<DGeom> = nodes.iter().map(|p| DGeom::Point(*p)).collect();
    let mut seen: rustc_hash::FxHashSet<Vec<(u64, u64)>> = rustc_hash::FxHashSet::default();
    let mut emit = |piece: Vec<LatLon>, out: &mut Vec<DGeom>| {
        let oriented: Vec<(u64, u64)> = if piece.len() > 1
            && lt(piece.last().unwrap(), &piece[0]) == std::cmp::Ordering::Less
        {
            piece.iter().rev().map(key).collect()
        } else {
            piece.iter().map(key).collect()
        };
        if seen.insert(oriented) {
            out.push(DGeom::LineString(piece));
        }
    };
    for l in &lines {
        if l.is_empty() {
            continue;
        }
        if l.len() == 1 {
            emit(vec![l[0], l[0]], &mut out);
            continue;
        }
        let mut cur = vec![l[0]];
        for (i, p) in l.iter().enumerate().skip(1) {
            cur.push(*p);
            if i + 1 < l.len() && cnt.get(&key(p)).copied().unwrap_or(0) > 1 {
                emit(std::mem::take(&mut cur), &mut out);
                cur.push(*p);
            }
        }
        emit(cur, &mut out);
    }
    DGeom::Collection(out)
}

fn collect_points(g: &DGeom, out: &mut Vec<LatLon>) {
    if let Some(c) = g.components() {
        for x in c {
            collect_points(x, out);
        }
    } else if let Some(l) = g.line() {
        out.extend(l);
    } else if let Some(ml) = g.multiline() {
        out.extend(ml.into_iter().flatten());
    } else if let Some(c) = g.center() {
        out.push(c);
    }
}

/// `Spherical_Vector(lhs, rhs)`: cross product divided by its length
/// (a zero vector yields NaNs, as in C++).
fn norm_cross(a: &V3, b: &V3) -> V3 {
    let c = a.cross(b);
    let n = (c.0 * c.0 + c.1 * c.1 + c.2 * c.2).sqrt();
    V3(c.0 / n, c.1 / n, c.2 / n)
}

struct HullSeg {
    pt: LatLon,
    v: V3,
    edge: V3,
}

/// `hull(g)`: spherical convex hull (algorithm of the C++ implementation).
pub fn hull(g: &DGeom) -> DGeom {
    let mut pts = Vec::new();
    collect_points(g, &mut pts);
    pts.sort_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
    });
    pts.dedup();
    match pts.len() {
        0 => return DGeom::Null,
        1 => return DGeom::Point(pts[0]),
        2 => return DGeom::LineString(vec![pts[0], pts[1], pts[0]]),
        _ => {}
    }
    let (w, e) = longitude_extremes(&pts);
    let mut segs = initial_hull(&pts, w, e);
    if !segs.is_empty() {
        for p in pts {
            extend_hull(&mut segs, p);
        }
    }
    let ring: Vec<LatLon> = segs.iter().map(|s| s.pt).collect();
    if ring.len() < 3 {
        return DGeom::LineString(ring);
    }
    let rings = polygon(&[ring]);
    if rings.is_empty() {
        return DGeom::LineString(vec![w, e]);
    }
    DGeom::Polygon(rings)
}

// The first and last points after cutting the circle at its largest gap.
fn longitude_extremes(pts: &[LatLon]) -> (LatLon, LatLon) {
    let last = pts.len() - 1;
    let mut gap = pts[0].1 + 360.0 - pts[last].1;
    let mut w = pts[0];
    let mut e = pts[last];
    for i in 1..pts.len() {
        if pts[i].1 - pts[i - 1].1 > gap {
            gap = pts[i].1 - pts[i - 1].1;
            w = pts[i];
            e = pts[i - 1];
        }
    }
    (w, e)
}

fn initial_hull(pts: &[LatLon], w: LatLon, e: LatLon) -> Vec<HullSeg> {
    let (a, b) = if w.1 != e.1 {
        (w, e)
    } else {
        let mut s = pts[0];
        let mut n = pts[0];
        for p in pts {
            if p.0 < s.0 {
                s = *p;
            }
            if p.0 > n.0 {
                n = *p;
            }
        }
        if n.0 == s.0 {
            return Vec::new();
        }
        (s, n)
    };
    let av = cartesian(a.0, a.1);
    let bv = cartesian(b.0, b.1);
    vec![
        HullSeg {
            pt: a,
            v: av,
            edge: norm_cross(&bv, &av),
        },
        HullSeg {
            pt: b,
            v: bv,
            edge: norm_cross(&av, &bv),
        },
    ]
}

// Replace the visible chain of edges by two edges meeting at p.
fn extend_hull(segs: &mut Vec<HullSeg>, p: LatLon) {
    let sv = cartesian(p.0, p.1);
    // `while (edge*s < 1e-8) ++it; if (it != end && edge*s >= 1e-8)` (NaN stops the scan).
    let mut i = 0;
    while i < segs.len() && segs[i].edge.dot(&sv) < 1e-8 {
        i += 1;
    }
    if i == segs.len() || !(segs[i].edge.dot(&sv) >= 1e-8) {
        return;
    }
    let (first, last) = visible_chain(segs, &sv, i);
    segs[last].edge = norm_cross(&sv, &segs[last].v);
    let prev = if first == 0 {
        segs.len() - 1
    } else {
        first - 1
    };
    let edge = norm_cross(&segs[prev].v, &sv);
    segs.splice(first..last, [HullSeg { pt: p, v: sv, edge }]);
}

// A chain crossing the end of the ring starts at zero after truncation.
fn visible_chain(segs: &mut Vec<HullSeg>, sv: &V3, i: usize) -> (usize, usize) {
    let visible = |s: &HullSeg| s.edge.dot(sv) >= 0.0;
    if visible(&segs[0]) {
        while segs.len() > 1 && visible(segs.last().unwrap()) {
            segs.pop();
        }
        let count = segs.iter().take_while(|s| visible(s)).count();
        (0, count.saturating_sub(1))
    } else {
        let first = segs[..i].iter().rposition(|s| !visible(s)).unwrap() + 1;
        let last = i + segs[i..].iter().take_while(|s| visible(s)).count() - 1;
        (first, last)
    }
}

/// Lines joined at their ends into closed rings. None without lines or when a ring stays open.
pub fn closed_rings(lines: Vec<Vec<LatLon>>) -> Option<Vec<Vec<LatLon>>> {
    let key = |p: &LatLon| (p.0.to_bits(), p.1.to_bits());
    let ends = |l: &[LatLon]| Some((key(l.first()?), key(l.last()?)));
    let mut at: FxHashMap<(u64, u64), Vec<usize>> = FxHashMap::default();
    for (i, l) in lines.iter().enumerate() {
        let (a, b) = ends(l)?;
        at.entry(a).or_default().push(i);
        at.entry(b).or_default().push(i);
    }
    let mut lines: Vec<Option<Vec<LatLon>>> = lines.into_iter().map(Some).collect();
    let mut rings = Vec::new();
    for i in 0..lines.len() {
        let Some(mut ring) = lines[i].take() else {
            continue;
        };
        loop {
            let (start, end) = ends(&ring)?;
            if start == end {
                break;
            }
            let there = at.get_mut(&end)?;
            let mut next = std::iter::from_fn(|| there.pop()).find_map(|k| lines[k].take())?;
            if ends(&next)?.0 != end {
                next.reverse();
            }
            ring.extend(next.into_iter().skip(1));
        }
        rings.push(ring);
    }
    (!rings.is_empty()).then_some(rings)
}

/// `poly(l1, l2, ...)`: every argument with a line geometry becomes a ring,
/// closed when it is open; lines of fewer than 2 points are skipped. Without
/// an area there is no geometry.
pub fn make_polygon(gs: &[DGeom]) -> DGeom {
    let rings: Vec<Vec<LatLon>> = gs.iter().filter_map(|g| g.line()).collect();
    let rings = polygon(&rings);
    if rings.is_empty() {
        DGeom::Null
    } else {
        DGeom::Polygon(rings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hull_keeps_its_points_inside() {
        // 2 m wide and 15 km long; with points every 0.1 degrees it fell into two rings
        let thin = [(47.0, 9.0), (47.0, 9.2), (47.00002, 9.05)];
        assert!(
            matches!(hull(&DGeom::LineString(thin.to_vec())), DGeom::Polygon(r) if r.len() == 1)
        );
        // the last point was 5.6 m outside
        let wide = [(70.0, 9.0), (70.0, 9.28), (69.9, 9.1), (70.00005, 9.14)];
        let DGeom::Polygon(rings) = hull(&DGeom::LineString(wide.to_vec())) else {
            panic!()
        };
        let north = rings[0]
            .windows(2)
            .find(|w| w[1].1 <= 9.14 && 9.14 <= w[0].1)
            .unwrap();
        let at = north[0].0
            + (north[1].0 - north[0].0) * (9.14 - north[0].1) / (north[1].1 - north[0].1);
        assert!((at - 70.00005).abs() < 3e-6, "{at}");
    }

    #[test]
    fn shapes_without_area_have_a_valid_center() {
        let row = DGeom::LineString(vec![(47.0, 9.0), (47.0, 9.01), (47.0, 9.02)]);
        assert!(matches!(hull(&row), DGeom::LineString(l) if l == [(47.0, 9.0), (47.0, 9.02)]));
        let across = DGeom::LineString(vec![(47.0, 179.99), (47.0, -180.0), (47.0, -179.99)]);
        assert!(
            matches!(hull(&across), DGeom::LineString(l) if l == [(47.0, 179.99), (47.0, -179.99)])
        );
        for flat in [
            vec![(47.0, 9.0), (47.001, 9.001), (47.0, 9.0)],
            vec![(47.0, 9.0)],
        ] {
            let got = make_polygon(&[DGeom::LineString(flat)]);
            assert!(matches!(got, DGeom::Null) && got.center().is_none());
        }
        assert!(matches!(make_polygon(&[]), DGeom::Null));
    }
}

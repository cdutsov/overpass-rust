//! The rings of `poly()` and `hull()` as a polygon (docs/spec/evaluators.md §10.4).

use crate::exec::fetch::{thread_expired, thread_hold};
use crate::geo::cartesian;
use crate::output::LatLon;
use rustc_hash::FxHashMap;

/// Longitude and latitude on the grid of the output, 1e-7 degrees.
type P = (i64, i64);
type Edge = (P, P);

const DEGREE: i64 = 10_000_000;
const TURN: i64 = 360 * DEGREE;
/// Memory a point takes while a polygon is built.
const POINT_BYTES: u64 = 128;
/// Memory a crossing takes while the edges are cut.
const CROSSING_BYTES: u64 = 2 * size_of::<P>() as u64;

/// Which side of the line from `a` to `b` the point `p` is on: above 0 left.
fn side(a: P, b: P, p: P) -> i128 {
    (b.0 - a.0) as i128 * (p.1 - a.1) as i128 - (b.1 - a.1) as i128 * (p.0 - a.0) as i128
}

/// Points on the great circle between `a` and `b`, at most 0.02 degrees apart:
/// the straight lines between them stay within 30 cm of it up to 70 degrees north.
/// Both directions of an edge give the same points. An edge over a pole or
/// from one has the pole with the longitude of each side.
fn arc(a: LatLon, b: LatLon) -> Vec<LatLon> {
    if (b.0, b.1) < (a.0, a.1) {
        return arc(b, a).into_iter().rev().collect();
    }
    let turned = a.0 != b.0 && a.1 != b.1;
    let over = match (a.0 == -90.0, b.0 == 90.0) {
        (true, true) => vec![(0.0, a.1)],
        (true, false) if turned => vec![(-90.0, b.1)],
        (false, true) if turned => vec![(90.0, a.1)],
        (false, false) if ((b.1 - a.1).abs() - 180.0).abs() < 1e-7 => {
            let pole = if a.0 + b.0 < 0.0 { -90.0 } else { 90.0 };
            vec![(pole, a.1), (pole, b.1)]
        }
        _ => Vec::new(),
    };
    if !over.is_empty() {
        let ends = [vec![a], over, vec![b]].concat();
        let mut out: Vec<LatLon> = ends
            .windows(2)
            .flat_map(|e| [arc(e[0], e[1]), vec![e[1]]].concat())
            .collect();
        out.pop();
        return out;
    }
    let (u, v) = (cartesian(a.0, a.1), cartesian(b.0, b.1));
    // At a right angle to `u`, towards `v`: exact also for an edge that goes
    // nearly halfway around the globe, where `u` and `v` cancel each other.
    let w = u.cross(&v).cross(&u);
    let sin = w.dot(&w).sqrt();
    let angle = sin.atan2(u.dot(&v));
    // less 1e-6: a whole number of steps does not depend on the last bits of the angle
    let n = (angle.to_degrees() / 0.02 - 1e-6).ceil() as usize;
    (1..n)
        .map(|i| {
            let t = angle * i as f64 / n as f64;
            let p = u.scale(t.cos()).add(&w.scale(t.sin() / sin));
            (
                p.0.atan2(p.1.hypot(p.2)).to_degrees(),
                p.1.atan2(p.2).to_degrees(),
            )
        })
        .collect()
}

/// Keep longitudes continuous across the date line. The last point can
/// differ from the first by whole turns around a pole.
fn ring(line: &[LatLon]) -> Vec<P> {
    let grid = |p: LatLon| {
        let x = (p.1 * DEGREE as f64).round() as i64;
        (
            if x == -TURN / 2 { TURN / 2 } else { x },
            (p.0 * DEGREE as f64).round() as i64,
        )
    };
    let mut out = vec![grid(line[0])];
    let mut last = out[0].0;
    for (i, &a) in line.iter().enumerate() {
        let b = line[(i + 1) % line.len()];
        let mut points = arc(a, b);
        points.push(b);
        if thread_expired() || !thread_hold(points.len() as u64 * POINT_BYTES) {
            return Vec::new();
        }
        for (x, y) in points.into_iter().map(grid) {
            // from the two longitudes only: a step of 180 degrees and the way back cancel
            let turns = ((x - last) as f64 / TURN as f64).round() as i64;
            out.push((out[out.len() - 1].0 + x - last - turns * TURN, y));
            last = x;
        }
    }
    out
}

/// Put all the rings in the same turn. Cut the globe where there is a gap
/// between rings, so touching edges and holes stay with their outer ring.
/// When the rings cover every longitude we have to cut through some of them.
fn gap(lines: &[Vec<P>]) -> Option<i64> {
    let mut spans = Vec::with_capacity(lines.len());
    // The part east of 180 degrees also lies west of the first span.
    let mut end = -TURN;
    for line in lines {
        let west = line.iter().map(|p| p.0).min()?;
        let east = line.iter().map(|p| p.0).max()?;
        if east - west >= TURN {
            return None;
        }
        let by = (west + TURN / 2).div_euclid(TURN) * TURN;
        spans.push((west - by, east - by));
        end = end.max(east - by - TURN);
    }
    spans.sort_unstable();
    let mut widest = (0, 0);
    for (west, east) in spans {
        widest = widest.max((west - end, west));
        end = end.max(east);
    }
    (widest.0 > 0).then_some(widest.1)
}

/// Part of the way from a to b on the output grid, with ties towards
/// the larger coordinate. Rounding the distance from a would put a crossing
/// halfway between two grid points in different places on the way back.
fn interpolate(a: i64, b: i64, part: i128, whole: i128) -> i64 {
    a + (i128::from(b - a) * part + whole / 2).div_euclid(whole) as i64
}

fn join_ends(edges: &mut Vec<Edge>, ends: &mut [P]) {
    ends.sort_unstable();
    let (pairs, rest) = ends.as_chunks::<2>();
    debug_assert!(rest.is_empty());
    edges.extend(pairs.iter().map(|&[a, b]| (a, b)));
}

/// A ring that winds an odd number of times can close at either pole.
/// Choose the smaller of the two regions in the longitude-latitude plane.
/// For a ring that crosses the equator, measure the region closed at the
/// north pole after cancelling even edges, just as for the final polygon.
fn closing_pole(edges: &[Edge], ends: &[P]) -> Option<i64> {
    let north = 90 * DEGREE;
    if edges.iter().all(|(a, b)| a.1 >= 0 && b.1 >= 0) {
        return Some(north);
    }
    if edges.iter().all(|(a, b)| a.1 < 0 && b.1 < 0) {
        return Some(-north);
    }
    if !thread_hold((edges.len() + ends.len()) as u64 * POINT_BYTES) {
        return None;
    }
    let mut cap = edges.to_vec();
    let mut loose = ends.to_vec();
    let top = ((-TURN / 2, north), (TURN / 2, north));
    cap.push(top);
    loose.extend([top.0, top.1]);
    join_ends(&mut cap, &mut loose);
    let border = directed(cut(cap));
    if thread_expired() || !thread_hold(0) {
        return None;
    }
    // The inside lies on the left of each directed edge. The sum of the
    // cross products gives twice the area, with holes subtracted.
    let twice_area: i128 = border.into_iter().map(|(a, b)| side((0, 0), a, b)).sum();
    let half_world = i128::from(TURN) * i128::from(north);
    Some(if twice_area <= 2 * half_world {
        north
    } else {
        -north
    })
}

/// Cut each edge at the date line once, however often the line winds
/// around the globe. At each side join the loose ends in latitude order.
fn at_dateline(lines: &[Vec<P>]) -> Vec<Edge> {
    let mut edges = Vec::new();
    let mut ends = Vec::new();
    let east = TURN / 2;
    for line in lines {
        let (first_edge, first_end) = (edges.len(), ends.len());
        for w in line.windows(2) {
            let (mut a, mut b) = (w[0].min(w[1]), w[0].max(w[1]));
            let by = (a.0 + east).div_euclid(TURN) * TURN;
            a.0 -= by;
            b.0 -= by;
            // The pairs of ends below give the edges on the meridian.
            if b.0 == -east {
                continue;
            }
            if b.0 > east {
                if !thread_hold(2 * POINT_BYTES) {
                    return Vec::new();
                }
                let y = interpolate(a.1, b.1, (east - a.0).into(), (b.0 - a.0).into());
                edges.extend([(a, (east, y)), ((-east, y), (b.0 - TURN, b.1))]);
                ends.extend([(east, y), (-east, y)]);
            } else {
                edges.push((a, b));
                if a.0 == -east {
                    ends.push(a);
                }
                if b.0 == east {
                    ends.push(b);
                }
            }
        }
        let turns = (line[line.len() - 1].0 - line[0].0) / TURN;
        if turns % 2 != 0 {
            let Some(pole) = closing_pole(&edges[first_edge..], &ends[first_end..]) else {
                return Vec::new();
            };
            edges.push(((-east, pole), (east, pole)));
            ends.extend([(-east, pole), (east, pole)]);
        }
        if thread_expired() {
            return Vec::new();
        }
    }
    join_ends(&mut edges, &mut ends);
    edges
}

/// Where two edges cross, touch or overlap.
fn meet((a, b): Edge, (c, d): Edge) -> Vec<P> {
    let within = |p: P, (q, r): Edge| {
        p.0 >= q.0.min(r.0) && p.0 <= q.0.max(r.0) && p.1 >= q.1.min(r.1) && p.1 <= q.1.max(r.1)
    };
    let (sa, sb, sc, sd) = (side(c, d, a), side(c, d, b), side(a, b, c), side(a, b, d));
    let mut out: Vec<P> = [
        (sa, a, (c, d)),
        (sb, b, (c, d)),
        (sc, c, (a, b)),
        (sd, d, (a, b)),
    ]
    .into_iter()
    .filter(|&(s, p, e)| s == 0 && within(p, e))
    .map(|x| x.1)
    .collect();
    if out.is_empty() && (sa > 0) != (sb > 0) && (sc > 0) != (sd > 0) {
        let (part, whole) = (sa.abs(), (sa - sb).abs());
        out.push((
            interpolate(a.0, b.0, part, whole),
            interpolate(a.1, b.1, part, whole),
        ));
    }
    out
}

/// Whether the edge goes through the square of the grid point `p`: the places
/// that are rounded to `p`, half a unit to each side without the north and
/// east border.
fn through((a, b): Edge, p: P) -> bool {
    let s = 2 * side(a, b, p);
    let half = ((b.0 - a.0) + (b.1 - a.1).abs()) as i128;
    // the line through a corner alone: only the southwest one belongs to `p`
    s.abs() < half || (s == half && b.1 < a.1)
}

/// Turn the edges to run east, or north on a meridian, sort them and leave
/// out what is there twice: that does not separate anything.
fn odd(edges: &mut Vec<Edge>) {
    edges
        .iter_mut()
        .for_each(|e| *e = (e.0.min(e.1), e.0.max(e.1)));
    edges.sort_unstable();
    let mut kept = 0;
    let mut i = 0;
    while i < edges.len() {
        let e = edges[i];
        let n = edges[i..].iter().take_while(|x| **x == e).count();
        if n % 2 == 1 && e.0 != e.1 {
            edges[kept] = e;
            kept += 1;
        }
        i += n;
    }
    edges.truncate(kept);
}

/// The edges after `i` that start west of its east end.
fn candidates(edges: &[Edge], i: usize) -> impl Iterator<Item = Edge> + '_ {
    let (a, b) = edges[i];
    // The edges are sorted by their start. On one meridian this lets the
    // search stop as soon as the next edge is too far north.
    let end = (b.0, a.1.max(b.1));
    edges[i + 1..]
        .iter()
        .copied()
        .take_while(move |e| e.0 <= end)
}

/// Columns of the grid, 0.013 degrees wide.
fn column(p: P) -> i64 {
    p.0 >> 17
}

/// The edges cut until they meet at their ends only, as `odd` leaves them.
/// Where they cross they are cut on the grid, and that moves them a little.
/// So each edge also goes to every other end and crossing in whose square it
/// lies ("snap rounding"). Cut at its own crossings only, a bundle of nearly
/// equal lines crosses again and again until its pieces are as short as the
/// grid. It ends, as every piece spans a unit of the grid.
fn cut(mut edges: Vec<Edge>) -> Vec<Edge> {
    loop {
        odd(&mut edges);
        let mut points = Vec::new();
        for i in 0..edges.len() {
            if !crossings(&edges, i, &mut points) {
                return Vec::new();
            }
        }
        if points.is_empty() {
            return edges;
        }
        points.extend(edges.iter().flat_map(|e| [e.0, e.1]));
        points.sort_unstable_by_key(|&p| (column(p), p.1, p.0));
        points.dedup();
        let mut held = edges.len();
        let mut full = 2 * held + (1 << 16);
        let mut out = Vec::with_capacity(held);
        for edge in edges {
            split_edge(edge, &points, &mut out);
            if out.len() > full {
                odd(&mut out);
                full = full.max(2 * out.len());
            }
            let more = out.len().saturating_sub(held);
            held += more;
            if thread_expired() || !thread_hold(more as u64 * POINT_BYTES) {
                return Vec::new();
            }
        }
        edges = out;
    }
}

fn overlap_lat((a, b): Edge, (c, d): Edge) -> bool {
    c.1.min(d.1) <= a.1.max(b.1) && c.1.max(d.1) >= a.1.min(b.1)
}

fn interior(p: P, (a, b): Edge) -> bool {
    p != a && p != b
}

fn crossings(edges: &[Edge], i: usize, points: &mut Vec<P>) -> bool {
    let edge = edges[i];
    let mut held = 0;
    for (n, other) in candidates(edges, i).enumerate() {
        if n % 1024 == 1023 {
            if thread_expired() || !thread_hold(held) {
                return false;
            }
            held = 0;
        }
        if !overlap_lat(edge, other) {
            continue;
        }
        for p in meet(edge, other) {
            if interior(p, edge) || interior(p, other) {
                points.push(p);
                held += CROSSING_BYTES;
            }
        }
    }
    !thread_expired() && thread_hold(held)
}

fn split_edge((mut a, b): Edge, points: &[P], out: &mut Vec<Edge>) {
    let (south, north) = (a.1.min(b.1), a.1.max(b.1));
    let mut on: Vec<P> = Vec::new();
    for x in column(a)..=column(b) {
        let from = points.partition_point(|&p| (column(p), p.1) < (x, south));
        let near = points[from..]
            .iter()
            .take_while(|&&p| column(p) == x && p.1 <= north);
        on.extend(
            near.filter(|p| {
                p.0 >= a.0 && p.0 <= b.0 && interior(**p, (a, b)) && through((a, b), **p)
            }),
        );
    }
    on.sort_unstable_by_key(|p| (p.0 - a.0) + (p.1 - a.1).abs());
    on.push(b);
    out.extend(on.into_iter().map(|p| (std::mem::replace(&mut a, p), p)));
}

/// The edges of `cut` with the inside on their left, sorted by their start.
/// Inside is what an odd number of edges lies below.
fn directed(edges: Vec<Edge>) -> Vec<Edge> {
    let mut out = edges.clone();
    out.sort_unstable_by_key(|(a, b)| a.0 + b.0);
    // the edges that reach the longitude of the middle, and those east of it
    let (mut open, mut later): (Vec<Edge>, _) = (Vec::new(), edges.into_iter().peekable());
    for e in &mut out {
        // counts for the place south of the edge, or west of one that runs north
        let (a, b) = *e;
        let middle = (a.0 + b.0, a.1 + b.1);
        let twice = |p: P| (2 * p.0, 2 * p.1);
        while let Some(e) = later.next_if(|(c, _)| 2 * c.0 < middle.0) {
            open.push(e);
        }
        open.retain(|(_, d)| middle.0 <= 2 * d.0);
        let below = open
            .iter()
            .filter(|&&(c, d)| side(twice(c), twice(d), middle) > 0)
            .count();
        if (below % 2 == 0) != (a.0 < b.0) {
            *e = (b, a);
        }
        if thread_expired() {
            return Vec::new();
        }
    }
    out.sort_unstable();
    out
}

/// The rings that the edges of `directed` form, from their westernmost point.
/// None passes a point twice.
fn rings(edges: Vec<Edge>) -> Vec<Vec<P>> {
    let mut out = Vec::new();
    let mut used = vec![false; edges.len()];
    for first in 0..edges.len() {
        if used[first] {
            continue;
        }
        let start = edges[first].0;
        let mut path = vec![start];
        let mut place: FxHashMap<P, usize> = [(start, 0)].into_iter().collect();
        while let Some(&at) = path.last() {
            // of several edges the first one clockwise from the last edge: it
            // borders the same piece of the inside
            let angle = |p: P| ((p.1 - at.1) as f64).atan2((p.0 - at.0) as f64);
            let back = path.len().checked_sub(2).map_or(0.0, |i| angle(path[i]));
            let turn = |k: usize| (back - angle(edges[k].1)).rem_euclid(std::f64::consts::TAU);
            let from = edges.partition_point(|e| e.0 < at);
            let ends = (from..edges.len())
                .take_while(|&k| edges[k].0 == at)
                .filter(|&k| !used[k]);
            let Some(k) = ends.min_by(|&i, &j| turn(i).total_cmp(&turn(j))) else {
                break;
            };
            used[k] = true;
            let to = edges[k].1;
            let Some(&i) = place.get(&to) else {
                place.insert(to, path.len());
                path.push(to);
                continue;
            };
            let mut ring = path.split_off(i);
            for p in &ring {
                place.remove(p);
            }
            if i > 0 {
                place.insert(to, i);
                path.push(to);
            }
            let west = (0..ring.len()).min_by_key(|&k| ring[k]).unwrap_or(0);
            ring.rotate_left(west);
            ring.push(ring[0]);
            out.push(ring);
        }
        if thread_expired() {
            return Vec::new();
        }
    }
    out
}

/// A polygon of closed rings from lines: the points with an odd number of
/// lines around them. The rings do not cross each other or themselves. Outer
/// rings come first and run counterclockwise as in GeoJSON, holes clockwise.
/// They can lie across the 180th meridian when there is a gap elsewhere.
pub fn polygon(lines: &[Vec<LatLon>]) -> Vec<Vec<LatLon>> {
    let degrees = |r: Vec<P>| {
        let lon = |x: i64| if x > TURN / 2 { x - TURN } else { x };
        r.into_iter()
            .map(|p| (p.1 as f64 / DEGREE as f64, lon(p.0) as f64 / DEGREE as f64))
            .collect()
    };
    grid_rings(lines).into_iter().map(degrees).collect()
}

/// Square metres on the WGS 84 ellipsoid that an odd number of lines surrounds.
pub fn square_metres(lines: &[Vec<LatLon>]) -> f64 {
    const A: f64 = 6_378_137.0;
    let turned = grid_rings(lines)
        .iter()
        .flat_map(|r| r.windows(2))
        .map(|w| south_of((w[1], w[0])))
        .fold(0.0, |a, b| a + b);
    A * A * authalic(1.0) / 2.0 * turned
}

/// The area between an edge and the equator, below 0 for an edge that runs
/// west. On a sphere of radius 1 whose latitudes keep the areas of the ellipsoid.
fn south_of((a, b): Edge) -> f64 {
    let radians = |x: i64| (x as f64 / DEGREE as f64).to_radians();
    let lat = |y: i64| (authalic(radians(y).sin()) / authalic(1.0)).asin();
    let (width, p, q) = (radians(b.0 - a.0), lat(a.1), lat(b.1));
    let middle = ((p + q) / 2.0).sin();
    if middle.abs() == 1.0 {
        // along a pole, up to a whole turn
        return width * middle;
    }
    2.0 * ((width / 2.0).tan() * middle / ((p - q) / 2.0).cos()).atan()
}

/// Proportional to the area between the equator and a latitude, from its sine.
fn authalic(sin: f64) -> f64 {
    const F: f64 = 1.0 / 298.257_223_563;
    let e2 = F * (2.0 - F);
    let e = e2.sqrt();
    (1.0 - e2) * (sin / (1.0 - e2 * sin * sin) + (e * sin).atanh() / e)
}

/// The rings of `polygon`, with longitudes above 180 degrees across the date line.
fn grid_rings(lines: &[Vec<LatLon>]) -> Vec<Vec<P>> {
    let mut all = Vec::new();
    for line in lines.iter().filter(|l| l.len() > 1) {
        let r = ring(line);
        if r.is_empty() {
            return Vec::new();
        }
        all.push(r);
    }
    let edges = if let Some(west) = gap(&all) {
        for r in &mut all {
            let by = (r[0].0 - west).div_euclid(TURN) * TURN;
            r.iter_mut().for_each(|p| p.0 -= by);
        }
        all.iter()
            .flat_map(|r| r.windows(2).map(|w| (w[0], w[1])))
            .collect()
    } else {
        at_dateline(&all)
    };
    drop(all);
    let mut out = rings(directed(cut(edges)));
    let area = |r: &[P]| r.windows(2).map(|w| side(r[0], w[0], w[1])).sum::<i128>();
    out.sort_by_cached_key(|r| area(r) < 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poly(lines: &[&[(f64, f64)]]) -> Vec<Vec<LatLon>> {
        polygon(&lines.iter().map(|l| l.to_vec()).collect::<Vec<_>>())
    }

    fn on_grid(rings: &[Vec<LatLon>]) -> Vec<Vec<P>> {
        rings
            .iter()
            .map(|r| {
                r.iter()
                    .map(|p| ((p.1 * 1e7).round() as i64, (p.0 * 1e7).round() as i64))
                    .collect()
            })
            .collect()
    }

    fn area(r: &[P]) -> i128 {
        r.windows(2).map(|w| side(r[0], w[0], w[1])).sum()
    }

    fn below(rings: &[Vec<P>], p: P) -> (i32, i32) {
        let mut n = (0, 0);
        for w in rings.iter().flat_map(|r| r.windows(2)) {
            let (a, b) = (w[0].min(w[1]), w[0].max(w[1]));
            if a.0 < p.0 && p.0 <= b.0 && side(a, b, p) > 0 {
                n = (n.0 + 1, n.1 + if a == w[0] { 1 } else { -1 });
            }
        }
        n
    }

    fn assert_simple(rings: &[Vec<P>]) {
        let edges: Vec<Edge> = rings
            .iter()
            .flat_map(|r| r.windows(2).map(|w| (w[0], w[1])))
            .collect();
        assert_eq!(cut(edges.clone()).len(), edges.len());
        assert_eq!(directed(cut(edges.clone())).len(), edges.len());
        for r in rings {
            let mut points = r[1..].to_vec();
            points.sort_unstable();
            points.dedup();
            assert!(
                r.len() > 3 && r[0] == r[r.len() - 1] && points.len() == r.len() - 1,
                "{r:?}"
            );
            assert_eq!(r[0], points[0], "{r:?}");
        }
    }

    #[test]
    fn rings_get_their_directions() {
        let (square, back): ([LatLon; 4], [LatLon; 4]) = (
            [(1.0, 1.0), (1.02, 1.0), (1.02, 1.02), (1.0, 1.02)],
            [(1.0, 1.0), (1.0, 1.02), (1.02, 1.02), (1.02, 1.0)],
        );
        let want = vec![vec![
            (1.0, 1.0),
            (1.0, 1.02),
            (1.02, 1.02),
            (1.02, 1.0),
            (1.0, 1.0),
        ]];
        assert_eq!(poly(&[&square]), want);
        assert_eq!(poly(&[&back]), want);
        let mut closed = back.to_vec();
        closed.push(back[0]);
        assert_eq!(poly(&[&closed]), want);
        let inner: Vec<LatLon> = square
            .iter()
            .map(|p| (p.0 / 2.0 + 0.505, p.1 / 2.0 + 0.505))
            .collect();
        let island: Vec<LatLon> = square
            .iter()
            .map(|p| (p.0 / 5.0 + 0.806, p.1 / 5.0 + 0.806))
            .collect();
        let far: Vec<LatLon> = square.iter().map(|p| (p.0 + 1.0, p.1 + 1.0)).collect();
        let got = on_grid(&poly(&[&inner, &island, &far, &square]));
        assert_simple(&got);
        assert_eq!(
            got.iter().map(|r| area(r).signum()).collect::<Vec<_>>(),
            [1, 1, 1, -1]
        );
        assert_eq!(
            (got[0][0], got[3][0]),
            ((10_000_000, 10_000_000), (10_050_000, 10_050_000))
        );
        assert!(
            poly(&[]).is_empty()
                && poly(&[&[(1.0, 1.0)]]).is_empty()
                && poly(&[&[(1.0, 1.0), (1.0, 1.02)]]).is_empty()
        );
        assert!(
            poly(&[&[(1.0, 1.0), (1.0, 1.01), (1.0, 1.02), (1.0, 1.0)]]).is_empty()
                && poly(&[&square, &back]).is_empty()
        );
    }

    /// Against areas from integrating the ellipsoid numerically.
    #[test]
    fn square_metres_at_the_dateline_and_the_poles() {
        let size = |lines: &[&[LatLon]]| {
            square_metres(&lines.iter().map(|l| l.to_vec()).collect::<Vec<_>>())
        };
        let near = |got: f64, want: f64| (got / want - 1.0).abs() < 1e-6;
        let dateline = [
            (60.0, 179.99),
            (60.0, -179.99),
            (60.01, -179.99),
            (60.01, 179.99),
        ];
        assert!(near(size(&[&dateline]), 1_243_174.5));
        // half of the globe
        let equator = [(0.0, 0.0), (0.0, 120.0), (0.0, -120.0)];
        assert!(near(size(&[&equator]), 255_032_810_862_044.2));
        for pole in [1.0, -1.0] {
            let circle = |lat: f64| -> Vec<LatLon> {
                (-1800..1800)
                    .map(|i| (lat * pole, i as f64 / 10.0))
                    .collect()
            };
            assert!(near(size(&[&circle(80.0)]), 3_908_572_761_836.6));
        }
        // the loops of an eight count both, whichever way they run
        let eight = [(0.0, 0.0), (0.01, 0.01), (0.01, 0.0), (0.0, 0.01)];
        assert!(near(size(&[&eight]), 1_230_907.2 / 2.0));
        assert_eq!(size(&[&eight, &eight]), 0.0);
        assert_eq!(size(&[]), 0.0);
    }

    #[test]
    fn rings_that_cross_or_touch_are_split() {
        let got = on_grid(&poly(&[&[
            (1.0, 1.0),
            (1.01, 1.01),
            (1.0, 1.01),
            (1.01, 1.0),
        ]]));
        assert_simple(&got);
        assert_eq!(
            got.iter().map(|r| (r.len(), area(r))).collect::<Vec<_>>(),
            [(4, 5_000_000_000); 2]
        );
        let square = |at: f64| {
            [
                (at, at),
                (at + 0.01, at),
                (at + 0.01, at + 0.01),
                (at, at + 0.01),
            ]
        };
        let got = on_grid(&poly(&[&square(1.0), &square(1.005)]));
        assert_simple(&got);
        assert_eq!(
            (got.len(), got.iter().map(|r| area(r)).sum::<i128>()),
            (2, 30_000_000_000)
        );
        assert_eq!(
            poly(&[
                &square(1.0),
                &[(1.0, 1.01), (1.01, 1.01), (1.01, 1.02), (1.0, 1.02)]
            ])
            .len(),
            1
        );
        assert_eq!(poly(&[&square(1.0), &square(1.01)]).len(), 2);
        let got = on_grid(&poly(&[
            &square(1.0),
            &[(1.0, 1.0), (1.005, 1.0025), (1.005, 1.005)],
        ]));
        assert_simple(&got);
        assert_eq!(
            got.iter().map(|r| area(r).signum()).collect::<Vec<_>>(),
            [1, -1]
        );
        assert_eq!(
            poly(&[&[
                (1.0, 1.0),
                (1.01, 1.0),
                (1.01, 1.01),
                (1.02, 1.02),
                (1.01, 1.01),
                (1.0, 1.01)
            ]]),
            poly(&[&square(1.0)])
        );
    }

    #[test]
    fn a_crossing_halfway_between_grid_points_is_the_same_in_both_directions() {
        let n = 0.0100001;
        let line = [(0.0, 0.0), (n, n), (n, 0.0), (0.0, n)];
        let mut back = line;
        back.reverse();
        let got = poly(&[&line]);
        assert_eq!(got.len(), 2);
        assert_eq!(got, poly(&[&back]));
        assert!(poly(&[&line, &back]).is_empty());
        assert!(poly(&[&line, &line]).is_empty());
    }

    #[test]
    fn a_double_loop_around_the_other_pole_cancels() {
        for lat in [80.0, -80.0] {
            let cap = [0.0, 120.0, -120.0, 0.0].map(|lon| (lat, lon));
            let other = [0.0, 120.0, -120.0, 0.0].map(|lon| (-0.75 * lat, lon));
            let want = poly(&[&cap]);
            assert!(want.len() == 1 && want[0].contains(&(lat.signum() * 90.0, 180.0)));
            let mut line = cap.to_vec();
            line.extend(other);
            line.extend(other);
            line.push(cap[0]);
            assert!(poly(&[&line]) == want);
            line.reverse();
            assert!(poly(&[&line]) == want);
        }
    }

    #[test]
    fn random_rings_keep_their_inside() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        let mut split = 0;
        for round in 0..2000 {
            let step = [2.0, 7.0, 1000.0][next(3) as usize] * 1e-7;
            let size = 3 + next(8);
            let lines: Vec<Vec<LatLon>> = (0..1 + next(3))
                .map(|_| {
                    (0..2 + next(7))
                        .map(|_| (next(size) as f64 * step, next(size) as f64 * step))
                        .collect()
                })
                .collect();
            let given: Vec<Vec<P>> = on_grid(&lines)
                .into_iter()
                .map(|mut r| {
                    r.push(r[0]);
                    r
                })
                .collect();
            let result = polygon(&lines);
            let got = on_grid(&result);
            assert_simple(&got);
            split += (got.len() > lines.len()) as u32;
            for _ in 0..if step > 1e-5 { 50 } else { 0 } {
                let p = (next(size * 1000) as i64, next(size * 1000) as i64);
                let edge = |r: &Vec<P>| {
                    r.windows(2).any(|w| {
                        let (a, b) = (w[0], w[1]);
                        side(a, b, p).unsigned_abs()
                            <= 4 * ((b.0 - a.0).abs() + (b.1 - a.1).abs()) as u128
                    })
                };
                if !given.iter().any(edge) {
                    let (odd, winding) = (below(&given, p).0 % 2, below(&got, p));
                    assert_eq!(
                        (winding.0 % 2, winding.1),
                        (odd, odd),
                        "{round}: {lines:?} at {p:?} gives {got:?}"
                    );
                }
            }
            let east = |l: &Vec<LatLon>, at: f64| -> Vec<LatLon> {
                l.iter()
                    .map(|p| {
                        let lon = ((p.1 + at) * 1e7).round() / 1e7;
                        (
                            p.0,
                            if lon > 180.0 {
                                ((lon - 360.0) * 1e7).round() / 1e7
                            } else {
                                lon
                            },
                        )
                    })
                    .collect()
            };
            let across = polygon(
                &lines
                    .iter()
                    .map(|l| east(l, 180.0 - 2.0 * step))
                    .collect::<Vec<_>>(),
            );
            let want: Vec<Vec<LatLon>> =
                result.iter().map(|l| east(l, 180.0 - 2.0 * step)).collect();
            let same = |a: &LatLon, b: &LatLon| {
                a.0 == b.0 && (a.1 == b.1 || a.1.abs() == 180.0 && b.1.abs() == 180.0)
            };
            assert!(
                across.len() == want.len()
                    && across.iter().zip(&want).all(
                        |(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
                    ),
                "{round}: {across:?} {want:?}"
            );
        }
        assert!(split > 300, "{split}");
    }

    #[test]
    fn long_edges_follow_the_great_circle() {
        let got = poly(&[&[(47.0, 9.0), (47.0, 19.0), (40.0, 14.0)]]);
        let (u, v) = (cartesian(47.0, 9.0), cartesian(47.0, 19.0));
        let normal = u.cross(&v);
        let north: Vec<&LatLon> = got[0].iter().filter(|p| p.0 >= 47.0).collect();
        assert!(
            north.len() > 60
                && north
                    .iter()
                    .all(|p| normal.dot(&cartesian(p.0, p.1)).abs() < 1e-8)
        );
        assert!(north.iter().any(|p| p.0 > 47.1));
        for line in [
            [(80.0, 0.0), (80.0, 180.0), (80.0, -90.0)],
            [(80.0, 0.0), (80.0, 180.0), (80.0, 90.0)],
            [(0.0, 0.0), (0.0, 180.0), (0.0, 90.0)],
            [(90.0, 0.0), (-90.0, 0.0), (0.0, 50.0)],
        ] {
            let got = poly(&[&line]);
            assert!(
                got.len() == 1 && got[0].iter().any(|p| p.0 == 90.0),
                "{line:?} {got:?}"
            );
            let (west, east) = got[0]
                .iter()
                .fold((180.0f64, -180.0f64), |b, p| (b.0.min(p.1), b.1.max(p.1)));
            assert_eq!(
                (west, east),
                if line[2].1 < 0.0 {
                    (-180.0, 0.0)
                } else {
                    (0.0, line[1].1.max(line[2].1))
                },
                "{line:?}"
            );
        }
        assert_eq!(
            poly(&[&[(90.0, 0.0), (89.98, 0.0), (89.98, 1.0)]]),
            [[
                (89.98, 0.0),
                (89.98, 1.0),
                (90.0, 1.0),
                (90.0, 0.0),
                (89.98, 0.0)
            ]]
        );
    }

    #[test]
    fn edges_nearly_halfway_around_the_globe_follow_a_great_circle() {
        for (a, b) in [
            ((47.0, 9.0), (-47.0, -171.0 + 5e-7)),
            ((0.0, 0.0), (4e-7, 180.0 - 4e-7)),
            ((-30.0, 100.0), (30.0 + 2e-7, -80.0 + 2e-7)),
        ] {
            let line: Vec<_> = [vec![a], arc(a, b), vec![b]]
                .concat()
                .iter()
                .map(|p| cartesian(p.0, p.1))
                .collect();
            let normal = line[0].cross(&line[line.len() / 2]);
            assert!(
                line.len() > 8900 && line.iter().all(|p| normal.dot(p).abs() < 1e-8),
                "{a:?} {b:?}"
            );
            assert!(
                line.windows(2)
                    .all(|w| w[0].dot(&w[1]) > 0.0201f64.to_radians().cos()),
                "{a:?} {b:?}"
            );
        }
        let start = std::time::Instant::now();
        assert_simple(&on_grid(&poly(&[&[
            (47.0, 9.0),
            (-47.0, -171.0 + 5e-7),
            (47.0, 69.0),
        ]])));
        assert!(start.elapsed().as_secs_f64() < 3.0, "{:?}", start.elapsed());
    }

    /// Rings on top of each other but for the last digit cross in many places.
    #[test]
    fn nearly_equal_rings_take_little_time() {
        let corners = [(47.03, 9.01), (47.05, 9.31), (47.33, 9.27), (47.31, 9.04)];
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut digit = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x >> 11) % 3) as f64 * 1e-7 - 1e-7
        };
        let size = |lines: &[Vec<LatLon>]| {
            let got = grid_rings(lines);
            assert_simple(&got);
            got.iter().map(|r| area(r)).sum::<i128>() as f64
        };
        let one = size(&[corners.to_vec()]);
        for n in [2, 3, 12, 13, 40] {
            let lines: Vec<Vec<LatLon>> = (0..n)
                .map(|_| {
                    corners
                        .iter()
                        .map(|p| (p.0 + digit(), p.1 + digit()))
                        .collect()
                })
                .collect();
            let start = std::time::Instant::now();
            let all = size(&lines);
            assert!(
                start.elapsed().as_secs_f64() < 3.0,
                "{n}: {:?}",
                start.elapsed()
            );
            // an even number leaves slivers between the lines
            assert!(
                (all / one - (n % 2) as f64).abs() < 1e-4,
                "{n}: {all} {one}"
            );
        }
    }

    #[test]
    fn edges_on_one_meridian_only_check_their_neighbours() {
        let mut edges: Vec<Edge> = (0..8000).rev().map(|y| ((0, y + 1), (0, y))).collect();
        odd(&mut edges);
        let pairs = (0..edges.len())
            .map(|i| candidates(&edges, i).count())
            .sum::<usize>();
        assert_eq!(pairs, edges.len() - 1);
    }

    #[test]
    fn time_does_not_grow_with_the_square() {
        let mut line: Vec<LatLon> = (0..100)
            .map(|i| {
                (
                    if i % 2 == 0 { -60.0 } else { 60.0 },
                    -150.0 + 3.0 * i as f64,
                )
            })
            .collect();
        line.extend([(-70.0, 150.0), (-70.0, -150.0)]);
        let start = std::time::Instant::now();
        let got = poly(&[&line]);
        assert!(got.len() == 1 && got[0].len() > 100_000);
        assert!(start.elapsed().as_secs_f64() < 3.0, "{:?}", start.elapsed());
    }

    #[test]
    fn rings_at_the_dateline_keep_their_neighbours() {
        let rect = |west, east| [(0.0, west), (0.0, east), (0.06, east), (0.06, west)];
        let across = rect(179.97, -179.97);
        let beside = rect(179.94, 179.97);
        let far = rect(-0.04, 0.04);
        let hole = [
            (0.01, -179.999),
            (0.01, -179.99),
            (0.03, -179.99),
            (0.03, -179.999),
        ];
        let joined = poly(&[&across, &beside]);
        let with_hole = poly(&[&across, &hole]);
        assert_eq!((joined.len(), with_hole.len()), (1, 2));
        assert!(area(&on_grid(&with_hole)[1]) < 0);
        let got = poly(&[&across, &beside, &far]);
        assert!(got.len() == 2 && got.contains(&joined[0]), "{got:?}");
        let got = poly(&[&across, &hole, &far]);
        assert!(got.len() == 3 && got[2] == with_hole[1], "{got:?}");
    }

    #[test]
    fn retracing_an_edge_keeps_the_same_pole() {
        for lat in [1.0, -1.0] {
            let a = (lat, 0.0);
            let line = [a, (lat, 120.0), (lat, -120.0)];
            let want = poly(&[&line]);
            let mut there_and_back = line.to_vec();
            there_and_back.extend([a, (-89.0 * lat, 0.0), a]);
            assert!(poly(&[&there_and_back]) == want);
            there_and_back.reverse();
            assert!(poly(&[&there_and_back]) == want);
        }
    }

    #[test]
    fn a_way_there_and_back_does_not_change_the_area() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        let size = |line: &[LatLon]| {
            grid_rings(&[line.to_vec()])
                .iter()
                .map(|r| area(r))
                .sum::<i128>() as f64
                / 2e14
        };
        for round in 0..40 {
            // not symmetric to the equator, where both poles can be as near
            let mut p = || {
                (
                    [-90.0, -61.0, -32.0, 1.0, 29.0, 58.0, 90.0][next(7) as usize],
                    next(13) as f64 * 30.0 - 180.0,
                )
            };
            let line: Vec<LatLon> = (0..4).map(|_| p()).collect();
            let want = size(&line);
            let far = (
                p().0,
                if line[3].1 > 0.0 {
                    line[3].1 - 180.0
                } else {
                    line[3].1 + 180.0
                },
            );
            let spur = [&line[..], &[far, line[3]]].concat();
            let back: Vec<LatLon> = line.iter().rev().copied().collect();
            for other in [spur, back, [&line[2..], &line[..2]].concat()] {
                assert!(
                    (size(&other) - want).abs() < 0.01,
                    "{round}: {line:?} {want}, {other:?} {}",
                    size(&other)
                );
            }
        }
    }

    #[test]
    fn turns_around_a_pole_cancel_in_pairs() {
        let (a, b, c) = ((89.99, 0.0), (89.99, 120.0), (89.99, -120.0));
        let (d, e, f) = ((89.999, 0.0), (89.999, -120.0), (89.999, 120.0));
        let once = poly(&[&[a, b, c, a, d, e, f, d]]);
        let twice = poly(&[&[a, b, c, a, b, c, a, d, e, f, d, e, f, d]]);
        let three = poly(&[&[a, b, c, a, b, c, a, b, c, a, d, e, f, d, e, f, d, e, f, d]]);
        assert!(!once.is_empty());
        assert!(
            three.iter().flatten().all(|p| p.1.abs() <= 180.0),
            "{three:?}"
        );
        assert!(twice.is_empty(), "{twice:?}");
        assert_eq!(three, once);
    }

    #[test]
    fn rings_around_a_pole() {
        for (lat, pole) in [(80.0, 90.0), (-80.0, -90.0)] {
            for order in [
                [0.0, 120.0, -120.0],
                [0.0, -120.0, 120.0],
                [170.0, 50.0, -70.0],
            ] {
                let ring = order.map(|lon| (lat, lon));
                let got = poly(&[&ring]);
                let grid = on_grid(&got);
                assert_simple(&grid);
                assert!(
                    got.len() == 1
                        && area(&grid[0]) > 0
                        && got[0].contains(&(pole, 180.0))
                        && got[0].contains(&(pole, -180.0))
                );
                for at in [0.0, 180.0, 170.0] {
                    let east = |by: f64| {
                        if at + by > 180.0 {
                            at + by - 360.0
                        } else {
                            at + by
                        }
                    };
                    let hole = [
                        (lat * 1.06, at - 2.0),
                        (lat * 1.06, east(2.0)),
                        (lat * 1.08, at),
                    ];
                    let got = on_grid(&poly(&[&ring, &hole]));
                    assert_simple(&got);
                    let inside =
                        |lat: f64, lon: f64| below(&got, ((lon * 1e7) as i64, (lat * 1e7) as i64));
                    let middle = lat * 1.065;
                    assert_eq!(
                        [
                            inside(middle, at - 0.1),
                            inside(middle, east(0.1)),
                            inside(middle, 90.3),
                            inside(lat * 1.1, at - 0.1),
                            inside(0.0, 90.3)
                        ]
                        .map(|n| (n.0 % 2, n.1)),
                        [(0, 0), (0, 0), (1, 1), (1, 1), (0, 0)],
                        "{lat} {order:?} {at}"
                    );
                }
            }
        }
        let equator = [(0.0, 0.0), (0.0, 120.0), (0.0, -120.0)];
        let half = poly(&[&equator]);
        assert!(half.len() == 1 && half[0].contains(&(90.0, 180.0)));
        let mut line = equator.to_vec();
        line.extend([equator[0], (-1.0, 0.0), equator[0]]);
        assert!(poly(&[&line]) == half);
    }
}

//! The rings of `poly()` and `hull()` as a polygon (docs/spec/evaluators.md §10.4).

use crate::exec::fetch::{thread_expired, thread_hold};
use crate::geo::cartesian;
use crate::output::LatLon;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;

/// Longitude and latitude on the grid of the output, 1e-7 degrees.
type P = (i64, i64);
type Edge = (P, P);

const DEGREE: i64 = 10_000_000;
const TURN: i64 = 360 * DEGREE;
/// Memory a point takes while a polygon is built.
const POINT_BYTES: u64 = 128;

/// Which side of the line from `a` to `b` the point `p` is on: above 0 left.
fn side(a: P, b: P, p: P) -> i128 {
    (b.0 - a.0) as i128 * (p.1 - a.1) as i128 - (b.1 - a.1) as i128 * (p.0 - a.0) as i128
}

/// Points on the great circle between `a` and `b`, at most 0.1 degrees apart.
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
        let mut out: Vec<LatLon> = ends.windows(2).flat_map(|e| [arc(e[0], e[1]), vec![e[1]]].concat()).collect();
        out.pop();
        return out;
    }
    let (u, v) = (cartesian(a.0, a.1), cartesian(b.0, b.1));
    let angle = u.dot(&v).clamp(-1.0, 1.0).acos();
    // less 1e-9: a whole number of steps does not depend on the last bit of `acos`
    let n = (angle.to_degrees() / 0.1 - 1e-9).ceil() as usize;
    (1..n)
        .map(|i| {
            let t = angle * i as f64 / n as f64;
            let p = u.scale((angle - t).sin()).add(&v.scale(t.sin()));
            (p.0.atan2(p.1.hypot(p.2)).to_degrees(), p.1.atan2(p.2).to_degrees())
        })
        .collect()
}

/// The closed ring of a line on the grid. Longitudes go on past 180 degrees;
/// a ring around a pole ends with an edge of a full turn at the pole.
fn ring(line: &[LatLon]) -> Vec<P> {
    let grid = |p: LatLon| ((p.1 * DEGREE as f64).round() as i64, (p.0 * DEGREE as f64).round() as i64);
    let mut out = vec![grid(line[0])];
    for (i, &a) in line.iter().enumerate() {
        let b = line[(i + 1) % line.len()];
        let mut points = arc(a, b);
        points.push(b);
        if !thread_hold(points.len() as u64 * POINT_BYTES) {
            return Vec::new();
        }
        for (x, y) in points.into_iter().map(grid) {
            let turns = (out[out.len() - 1].0 - x) as f64 / TURN as f64;
            out.push((x + turns.round() as i64 * TURN, y));
        }
    }
    let (first, last) = (out[0], out[out.len() - 1]);
    if first.0 != last.0 {
        let pole = if out.iter().map(|p| p.1).sum::<i64>() < 0 { -90 * DEGREE } else { 90 * DEGREE };
        out.extend([(last.0, pole), (first.0, pole), first]);
    }
    out
}

/// The part of a closed ring west of a meridian (`sign` 1) or east (-1).
fn half(ring: &[P], x: i64, sign: i64) -> Vec<P> {
    let mut out = Vec::new();
    for (a, b) in ring.windows(2).map(|w| (w[0], w[1])) {
        if (x - a.0) * sign >= 0 {
            out.push(a);
        }
        if (a.0 < x) != (b.0 < x) && a.0 != x && b.0 != x {
            out.push((x, a.1 + ((b.1 - a.1) as f64 * (x - a.0) as f64 / (b.0 - a.0) as f64).round() as i64));
        }
    }
    out.extend(out.first().copied());
    out
}

/// Where two edges cross, touch or overlap.
fn meet((a, b): Edge, (c, d): Edge) -> Vec<P> {
    let within = |p: P, (q, r): Edge| p.0 >= q.0.min(r.0) && p.0 <= q.0.max(r.0) && p.1 >= q.1.min(r.1) && p.1 <= q.1.max(r.1);
    let (sa, sb, sc, sd) = (side(c, d, a), side(c, d, b), side(a, b, c), side(a, b, d));
    let mut out: Vec<P> = [(sa, a, (c, d)), (sb, b, (c, d)), (sc, c, (a, b)), (sd, d, (a, b))].into_iter().filter(|&(s, p, e)| s == 0 && within(p, e)).map(|x| x.1).collect();
    if out.is_empty() && (sa > 0) != (sb > 0) && (sc > 0) != (sd > 0) {
        let t = sa as f64 / (sa - sb) as f64;
        out.push((a.0 + ((b.0 - a.0) as f64 * t).round() as i64, a.1 + ((b.1 - a.1) as f64 * t).round() as i64));
    }
    out
}

/// The edges cut until they meet at their ends only. A cut on the grid can
/// lead to another one. It ends, as every piece spans a unit of the grid.
fn cut(mut edges: Vec<Edge>) -> Vec<Edge> {
    loop {
        edges.retain(|e| e.0 != e.1);
        edges.sort_unstable_by_key(|(a, b)| a.0.min(b.0));
        let mut cuts: Vec<Vec<P>> = vec![Vec::new(); edges.len()];
        for (i, &(a, b)) in edges.iter().enumerate() {
            let mut held = 0;
            for (j, &(c, d)) in edges.iter().enumerate().skip(i + 1).take_while(|(_, (c, d))| c.0.min(d.0) <= a.0.max(b.0)) {
                if c.1.min(d.1) > a.1.max(b.1) || c.1.max(d.1) < a.1.min(b.1) {
                    continue;
                }
                for p in meet((a, b), (c, d)) {
                    for (k, (q, r)) in [(i, (a, b)), (j, (c, d))] {
                        if p != q && p != r {
                            cuts[k].push(p);
                            held += POINT_BYTES;
                        }
                    }
                }
            }
            if thread_expired() || !thread_hold(held) {
                return Vec::new();
            }
        }
        if cuts.iter().all(Vec::is_empty) {
            return edges;
        }
        edges = edges
            .into_iter()
            .zip(cuts)
            .flat_map(|((mut a, b), mut points)| {
                points.sort_unstable_by_key(|p| (p.0 - a.0).abs() + (p.1 - a.1).abs());
                points.push(b);
                points.into_iter().map(move |p| (std::mem::replace(&mut a, p), p))
            })
            .collect();
    }
}

/// The ends of the edges by their start, each edge with the inside on its
/// left. Inside is what an odd number of edges lies below.
fn directed(edges: Vec<Edge>) -> BTreeMap<P, Vec<P>> {
    let mut edges: Vec<Edge> = edges.into_iter().map(|(a, b)| (a.min(b), a.max(b))).collect();
    edges.sort_unstable();
    // an edge that is there twice does not separate anything
    let edges: Vec<Edge> = edges.chunk_by(|a, b| a == b).filter(|c| c.len() % 2 == 1).map(|c| c[0]).collect();
    let mut by_middle = edges.clone();
    by_middle.sort_unstable_by_key(|(a, b)| a.0 + b.0);
    // the edges that reach the longitude of the middle, and those east of it
    let (mut open, mut later): (Vec<Edge>, _) = (Vec::new(), edges.into_iter().peekable());
    let mut next: BTreeMap<P, Vec<P>> = BTreeMap::new();
    for (a, b) in by_middle {
        // counts for the place south of the edge, or west of one that runs north
        let middle = (a.0 + b.0, a.1 + b.1);
        let twice = |p: P| (2 * p.0, 2 * p.1);
        while let Some(e) = later.next_if(|(c, _)| 2 * c.0 < middle.0) {
            open.push(e);
        }
        open.retain(|(_, d)| middle.0 <= 2 * d.0);
        let below = open.iter().filter(|&&(c, d)| side(twice(c), twice(d), middle) > 0).count();
        let (from, to) = if (below % 2 == 0) == (a.0 < b.0) { (a, b) } else { (b, a) };
        next.entry(from).or_default().push(to);
        if thread_expired() {
            return BTreeMap::new();
        }
    }
    next
}

/// The rings that directed edges form, from their westernmost point. None
/// passes a point twice.
fn rings(mut next: BTreeMap<P, Vec<P>>) -> Vec<Vec<P>> {
    let mut out = Vec::new();
    while let Some((&start, _)) = next.first_key_value() {
        let mut path = vec![start];
        let mut place: FxHashMap<P, usize> = [(start, 0)].into_iter().collect();
        while let Some(&at) = path.last() {
            let Some(ends) = next.get_mut(&at) else { break };
            // of several edges the first one clockwise from the last edge: it
            // borders the same piece of the inside
            let angle = |p: P| ((p.1 - at.1) as f64).atan2((p.0 - at.0) as f64);
            let back = path.len().checked_sub(2).map_or(0.0, |i| angle(path[i]));
            let turn = |p: P| (back - angle(p)).rem_euclid(std::f64::consts::TAU);
            let k = (0..ends.len()).min_by(|&i, &j| turn(ends[i]).total_cmp(&turn(ends[j]))).unwrap_or(0);
            let to = ends.swap_remove(k);
            if ends.is_empty() {
                next.remove(&at);
            }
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
/// They can lie across the 180th meridian, unless one goes around a pole.
pub fn polygon(lines: &[Vec<LatLon>]) -> Vec<Vec<LatLon>> {
    let mut all: Vec<Vec<P>> = lines.iter().filter(|l| l.len() > 1).map(|l| ring(l)).filter(|r| !r.is_empty()).collect();
    let span = |r: &[P]| {
        let x = || r.iter().map(|p| p.0);
        let (west, east) = (x().min().unwrap_or(0), x().max().unwrap_or(0));
        (east - west, (west + east) / 2)
    };
    let turns = |x: i64| (x as f64 / TURN as f64).round() as i64 * TURN;
    if all.iter().flat_map(|r| r.windows(2)).any(|w| (w[0].0 - w[1].0).abs() >= TURN) {
        // a ring around a pole does not close in the plane: cut at 180 degrees
        let mut parts = Vec::new();
        for r in &all {
            let (width, middle) = span(r);
            for k in 0..=width / TURN + 1 {
                let at = turns(middle - width / 2) + k * TURN;
                let part = half(&half(r, at + TURN / 2, 1), at - TURN / 2, -1);
                parts.push(part.into_iter().map(|p| (p.0 - at, p.1)).collect());
            }
        }
        all = parts;
    } else {
        // lines on both sides of the 180th meridian: next to the widest one
        let middle = all.iter().map(|r| span(r)).max().map_or(0, |s| s.1);
        for r in &mut all {
            let by = turns(middle - span(r).1);
            r.iter_mut().for_each(|p| p.0 += by);
        }
    }
    let mut out = rings(directed(cut(all.iter().flat_map(|r| r.windows(2).map(|w| (w[0], w[1]))).collect())));
    let area = |r: &[P]| r.windows(2).map(|w| side(r[0], w[0], w[1])).sum::<i128>();
    out.sort_by_key(|r| area(r) < 0);
    let degrees = |r: Vec<P>| {
        let by = turns(span(&r).1);
        let lon = |x: i64| if x.abs() > TURN / 2 { x - x.signum() * TURN } else { x };
        r.into_iter().map(|p| (p.1 as f64 / DEGREE as f64, lon(p.0 - by) as f64 / DEGREE as f64)).collect()
    };
    out.into_iter().map(degrees).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poly(lines: &[&[(f64, f64)]]) -> Vec<Vec<LatLon>> {
        polygon(&lines.iter().map(|l| l.to_vec()).collect::<Vec<_>>())
    }

    fn on_grid(rings: &[Vec<LatLon>]) -> Vec<Vec<P>> {
        rings.iter().map(|r| r.iter().map(|p| ((p.1 * 1e7).round() as i64, (p.0 * 1e7).round() as i64)).collect()).collect()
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
        let edges: Vec<Edge> = rings.iter().flat_map(|r| r.windows(2).map(|w| (w[0], w[1]))).collect();
        assert_eq!(cut(edges.clone()).len(), edges.len());
        assert!(directed(edges.clone()).values().map(Vec::len).sum::<usize>() == edges.len());
        for r in rings {
            let mut points = r[1..].to_vec();
            points.sort_unstable();
            points.dedup();
            assert!(r.len() > 3 && r[0] == r[r.len() - 1] && points.len() == r.len() - 1, "{r:?}");
            assert_eq!(r[0], points[0], "{r:?}");
        }
    }

    #[test]
    fn rings_get_their_directions() {
        let (square, back): ([LatLon; 4], [LatLon; 4]) = ([(1.0, 1.0), (1.05, 1.0), (1.05, 1.05), (1.0, 1.05)], [(1.0, 1.0), (1.0, 1.05), (1.05, 1.05), (1.05, 1.0)]);
        let want = vec![vec![(1.0, 1.0), (1.0, 1.05), (1.05, 1.05), (1.05, 1.0), (1.0, 1.0)]];
        assert_eq!(poly(&[&square]), want);
        assert_eq!(poly(&[&back]), want);
        let mut closed = back.to_vec();
        closed.push(back[0]);
        assert_eq!(poly(&[&closed]), want);
        let inner: Vec<LatLon> = square.iter().map(|p| (p.0 / 2.0 + 0.51, p.1 / 2.0 + 0.51)).collect();
        let island: Vec<LatLon> = square.iter().map(|p| (p.0 / 5.0 + 0.82, p.1 / 5.0 + 0.82)).collect();
        let far: Vec<LatLon> = square.iter().map(|p| (p.0 + 1.0, p.1 + 1.0)).collect();
        let got = on_grid(&poly(&[&inner, &island, &far, &square]));
        assert_simple(&got);
        assert_eq!(got.iter().map(|r| area(r).signum()).collect::<Vec<_>>(), [1, 1, 1, -1]);
        assert_eq!((got[0][0], got[3][0]), ((10_000_000, 10_000_000), (10_100_000, 10_100_000)));
        assert!(poly(&[]).is_empty() && poly(&[&[(1.0, 1.0)]]).is_empty() && poly(&[&[(1.0, 1.0), (1.0, 1.05)]]).is_empty());
        assert!(poly(&[&[(1.0, 1.0), (1.0, 1.02), (1.0, 1.05), (1.0, 1.0)]]).is_empty() && poly(&[&square, &back]).is_empty());
    }

    #[test]
    fn rings_that_cross_or_touch_are_split() {
        let got = on_grid(&poly(&[&[(1.0, 1.0), (1.04, 1.04), (1.0, 1.04), (1.04, 1.0)]]));
        assert_simple(&got);
        assert_eq!(got.iter().map(|r| (r.len(), area(r))).collect::<Vec<_>>(), [(4, 80_000_000_000); 2]);
        let square = |at: f64| [(at, at), (at + 0.04, at), (at + 0.04, at + 0.04), (at, at + 0.04)];
        let got = on_grid(&poly(&[&square(1.0), &square(1.02)]));
        assert_simple(&got);
        assert_eq!((got.len(), got.iter().map(|r| area(r)).sum::<i128>()), (2, 480_000_000_000));
        assert_eq!(poly(&[&square(1.0), &[(1.0, 1.04), (1.04, 1.04), (1.04, 1.08), (1.0, 1.08)]]).len(), 1);
        assert_eq!(poly(&[&square(1.0), &square(1.04)]).len(), 2);
        let got = on_grid(&poly(&[&square(1.0), &[(1.0, 1.0), (1.02, 1.01), (1.02, 1.02)]]));
        assert_simple(&got);
        assert_eq!(got.iter().map(|r| area(r).signum()).collect::<Vec<_>>(), [1, -1]);
        assert_eq!(poly(&[&[(1.0, 1.0), (1.04, 1.0), (1.04, 1.04), (1.08, 1.08), (1.04, 1.04), (1.0, 1.04)]]), poly(&[&square(1.0)]));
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
            let lines: Vec<Vec<LatLon>> = (0..1 + next(3)).map(|_| (0..2 + next(7)).map(|_| (next(size) as f64 * step, next(size) as f64 * step)).collect()).collect();
            let given: Vec<Vec<P>> = on_grid(&lines).into_iter().map(|mut r| { r.push(r[0]); r }).collect();
            let result = polygon(&lines);
            let got = on_grid(&result);
            assert_simple(&got);
            split += (got.len() > lines.len()) as u32;
            for _ in 0..if step > 1e-5 { 50 } else { 0 } {
                let p = (next(size * 1000) as i64, next(size * 1000) as i64);
                let edge = |r: &Vec<P>| r.windows(2).any(|w| {
                    let (a, b) = (w[0], w[1]);
                    side(a, b, p).unsigned_abs() <= 4 * ((b.0 - a.0).abs() + (b.1 - a.1).abs()) as u128
                });
                if !given.iter().any(edge) {
                    let (odd, winding) = (below(&given, p).0 % 2, below(&got, p));
                    assert_eq!((winding.0 % 2, winding.1), (odd, odd), "{round}: {lines:?} at {p:?} gives {got:?}");
                }
            }
            let east = |l: &Vec<LatLon>, at: f64| -> Vec<LatLon> {
                l.iter().map(|p| {
                    let lon = ((p.1 + at) * 1e7).round() / 1e7;
                    (p.0, if lon > 180.0 { ((lon - 360.0) * 1e7).round() / 1e7 } else { lon })
                }).collect()
            };
            let across = polygon(&lines.iter().map(|l| east(l, 180.0 - 2.0 * step)).collect::<Vec<_>>());
            let want: Vec<Vec<LatLon>> = result.iter().map(|l| east(l, 180.0 - 2.0 * step)).collect();
            let same = |a: &LatLon, b: &LatLon| a.0 == b.0 && (a.1 == b.1 || a.1.abs() == 180.0 && b.1.abs() == 180.0);
            assert!(across.len() == want.len() && across.iter().zip(&want).all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))), "{round}: {across:?} {want:?}");
        }
        assert!(split > 300, "{split}");
    }

    #[test]
    fn long_edges_follow_the_great_circle() {
        let got = poly(&[&[(47.0, 9.0), (47.0, 19.0), (40.0, 14.0)]]);
        let (u, v) = (cartesian(47.0, 9.0), cartesian(47.0, 19.0));
        let normal = u.cross(&v);
        let north: Vec<&LatLon> = got[0].iter().filter(|p| p.0 >= 47.0).collect();
        assert!(north.len() > 60 && north.iter().all(|p| normal.dot(&cartesian(p.0, p.1)).abs() < 1e-8));
        assert!(north.iter().any(|p| p.0 > 47.1));
        for line in [[(80.0, 0.0), (80.0, 180.0), (80.0, -90.0)], [(80.0, 0.0), (80.0, 180.0), (80.0, 90.0)], [(0.0, 0.0), (0.0, 180.0), (0.0, 90.0)], [(90.0, 0.0), (-90.0, 0.0), (0.0, 50.0)]] {
            let got = poly(&[&line]);
            assert!(got.len() == 1 && got[0].iter().any(|p| p.0 == 90.0), "{line:?} {got:?}");
            let (west, east) = got[0].iter().fold((180.0f64, -180.0f64), |b, p| (b.0.min(p.1), b.1.max(p.1)));
            assert_eq!((west, east), if line[2].1 < 0.0 { (-180.0, 0.0) } else { (0.0, line[1].1.max(line[2].1)) }, "{line:?}");
        }
        assert_eq!(poly(&[&[(90.0, 0.0), (89.95, 0.0), (89.95, 1.0)]]), [[(89.95, 0.0), (89.95, 1.0), (90.0, 1.0), (90.0, 0.0), (89.95, 0.0)]]);
    }

    #[test]
    fn time_does_not_grow_with_the_square() {
        let mut line: Vec<LatLon> = (0..100).map(|i| (if i % 2 == 0 { -60.0 } else { 60.0 }, -150.0 + 3.0 * i as f64)).collect();
        line.extend([(-70.0, 150.0), (-70.0, -150.0)]);
        let start = std::time::Instant::now();
        let got = poly(&[&line]);
        assert!(got.len() == 1 && got[0].len() > 100_000);
        assert!(start.elapsed().as_secs_f64() < 3.0, "{:?}", start.elapsed());
    }

    #[test]
    fn rings_around_a_pole() {
        for (lat, pole) in [(80.0, 90.0), (-80.0, -90.0)] {
            for order in [[0.0, 120.0, -120.0], [0.0, -120.0, 120.0], [170.0, 50.0, -70.0]] {
                let ring = order.map(|lon| (lat, lon));
                let got = poly(&[&ring]);
                let grid = on_grid(&got);
                assert_simple(&grid);
                assert!(got.len() == 1 && area(&grid[0]) > 0 && got[0].contains(&(pole, 180.0)) && got[0].contains(&(pole, -180.0)));
                for at in [0.0, 180.0, 170.0] {
                    let east = |by: f64| if at + by > 180.0 { at + by - 360.0 } else { at + by };
                    let hole = [(lat * 1.06, at - 2.0), (lat * 1.06, east(2.0)), (lat * 1.08, at)];
                    let got = on_grid(&poly(&[&ring, &hole]));
                    assert_simple(&got);
                    let inside = |lat: f64, lon: f64| below(&got, ((lon * 1e7) as i64, (lat * 1e7) as i64));
                    let middle = lat * 1.065;
                    assert_eq!([inside(middle, at - 0.1), inside(middle, east(0.1)), inside(middle, 90.3), inside(lat * 1.1, at - 0.1), inside(0.0, 90.3)].map(|n| (n.0 % 2, n.1)), [(0, 0), (0, 0), (1, 1), (1, 1), (0, 0)], "{lat} {order:?} {at}");
                }
            }
        }
        assert_eq!(poly(&[&[(0.0, 0.0), (0.0, 120.0), (0.0, -120.0)]]).len(), 1);
    }
}

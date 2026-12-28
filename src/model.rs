//! OSM element model shared by storage, executor and output.

use crate::geo::{Cell, Pt, Rect};
use std::fmt;

pub type Id = u64;

/// A time as the C++ code packs it (`year<<26 | month<<22 | day<<17 | hour<<12
/// | minute<<6 | second`), compared as an integer.
pub type Stamp = u64;

/// The `expires` of current data, and the time of a query without a date.
pub const NOW: Stamp = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ElemType {
    Node,
    Way,
    Relation,
    Area,
    Derived,
}

impl ElemType {
    pub fn name(self) -> &'static str {
        match self {
            ElemType::Node => "node",
            ElemType::Way => "way",
            ElemType::Relation => "relation",
            ElemType::Area => "area",
            ElemType::Derived => "derived",
        }
    }
    pub fn code(self) -> u8 {
        self as u8
    }
    pub fn from_code(c: u8) -> ElemType {
        match c {
            0 => ElemType::Node,
            1 => ElemType::Way,
            2 => ElemType::Relation,
            3 => ElemType::Area,
            _ => ElemType::Derived,
        }
    }
    pub fn from_name(s: &str) -> Option<ElemType> {
        Some(match s {
            "node" | "n" => ElemType::Node,
            "way" | "w" => ElemType::Way,
            "relation" | "rel" | "r" => ElemType::Relation,
            "area" => ElemType::Area,
            _ => return None,
        })
    }
}

impl fmt::Display for ElemType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Tags of an element, sorted by key and value.
///
/// All keys and values share one string buffer, so an element costs two
/// allocations regardless of its number of tags.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Tags {
    data: String,
    /// End offsets of each key and value in `data`.
    ends: Vec<(u32, u32)>,
}

impl Tags {
    pub fn new() -> Tags {
        Tags::default()
    }

    pub fn with_capacity(n: usize, bytes: usize) -> Tags {
        Tags {
            data: String::with_capacity(bytes),
            ends: Vec::with_capacity(n),
        }
    }

    /// Make room for `n` more tags with `bytes` bytes of keys and values.
    #[inline]
    pub fn reserve(&mut self, n: usize, bytes: usize) {
        self.data.reserve_exact(bytes);
        self.ends.reserve_exact(n);
    }

    /// Append a tag; callers keep keys sorted (see `from_pairs`).
    pub fn push(&mut self, k: &str, v: &str) {
        self.data.push_str(k);
        let ke = self.data.len() as u32;
        self.data.push_str(v);
        self.ends.push((ke, self.data.len() as u32));
    }

    /// Build from unsorted pairs, sorted by key and value. As in C++ a key
    /// may have several values; the same pair counts once.
    pub fn from_pairs<K: AsRef<str>, V: AsRef<str>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Tags {
        let mut v: Vec<(K, V)> = pairs.into_iter().collect();
        v.sort_by(|a, b| (a.0.as_ref(), a.1.as_ref()).cmp(&(b.0.as_ref(), b.1.as_ref())));
        v.dedup_by(|a, b| a.0.as_ref() == b.0.as_ref() && a.1.as_ref() == b.1.as_ref());
        let bytes = v
            .iter()
            .map(|(k, x)| k.as_ref().len() + x.as_ref().len())
            .sum();
        let mut t = Tags::with_capacity(v.len(), bytes);
        for (k, x) in &v {
            t.push(k.as_ref(), x.as_ref());
        }
        t
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Remove all tags, keeping the memory.
    pub fn clear(&mut self) {
        self.data.clear();
        self.ends.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    #[inline]
    pub fn at(&self, i: usize) -> (&str, &str) {
        let start = if i == 0 {
            0
        } else {
            self.ends[i - 1].1 as usize
        };
        let (ke, ve) = self.ends[i];
        (
            &self.data[start..ke as usize],
            &self.data[ke as usize..ve as usize],
        )
    }

    pub fn iter(&self) -> TagIter<'_> {
        TagIter { t: self, i: 0 }
    }

    /// Position of the first tag with a key not before `key`.
    fn first_of(&self, key: &str) -> usize {
        let (mut lo, mut hi) = (0, self.ends.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.at(mid).0 < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Value of `key`, the first one if it has several.
    pub fn get(&self, key: &str) -> Option<&str> {
        let i = self.first_of(key);
        (i < self.ends.len())
            .then(|| self.at(i))
            .filter(|t| t.0 == key)
            .map(|t| t.1)
    }

    /// All values of `key`.
    pub fn values<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        (self.first_of(key)..self.ends.len())
            .map(|i| self.at(i))
            .take_while(move |t| t.0 == key)
            .map(|t| t.1)
    }

    pub fn byte_len(&self) -> usize {
        self.data.len()
    }
}

impl fmt::Debug for Tags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

pub struct TagIter<'a> {
    t: &'a Tags,
    i: usize,
}

impl<'a> Iterator for TagIter<'a> {
    type Item = (&'a str, &'a str);
    fn next(&mut self) -> Option<Self::Item> {
        if self.i >= self.t.len() {
            return None;
        }
        self.i += 1;
        Some(self.t.at(self.i - 1))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.t.len() - self.i;
        (n, Some(n))
    }
}

impl ExactSizeIterator for TagIter<'_> {}

impl<'a> IntoIterator for &'a Tags {
    type Item = (&'a str, &'a str);
    type IntoIter = TagIter<'a>;
    fn into_iter(self) -> TagIter<'a> {
        self.iter()
    }
}

pub fn tag<'a>(tags: &'a Tags, key: &str) -> Option<&'a str> {
    tags.get(key)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub version: u32,
    /// Seconds since the Unix epoch.
    pub timestamp: i64,
    pub changeset: u64,
    pub uid: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub id: Id,
    pub pos: Pt,
    pub tags: Tags,
    /// When this state ended; `NOW` for current data.
    pub expires: Stamp,
}

impl Node {
    pub fn cell(&self) -> Cell {
        Cell::tile(crate::geo::tile_of(self.pos))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Way {
    pub id: Id,
    pub nodes: Vec<Id>,
    pub tags: Tags,
    /// Bounding rectangle of the member nodes found in the database.
    pub bbox: Rect,
    /// Some referenced node does not exist: spatial filters never match.
    pub missing: bool,
    /// When this state ended; `NOW` for current data.
    pub expires: Stamp,
}

impl Way {
    pub fn cell(&self) -> Cell {
        crate::geo::anchor_cell(&self.bbox)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Member {
    pub mtype: ElemType,
    pub id: Id,
    /// Shared with other members of the same block that have this role.
    pub role: std::sync::Arc<str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Relation {
    pub id: Id,
    pub members: Vec<Member>,
    pub tags: Tags,
    /// Bounding rectangle of node and way members found in the database.
    pub bbox: Rect,
    /// Has an existing node member or a complete way member, i.e. can
    /// match spatial filters.
    pub spatial: bool,
    /// When this state ended; `NOW` for current data.
    pub expires: Stamp,
}

impl Relation {
    pub fn cell(&self) -> Cell {
        crate::geo::anchor_cell(&self.bbox)
    }
}

/// A DB area (`update::areas`). Its geometry lives in per-tile blocks
/// stored separately (see `exec::areageom`).
#[derive(Clone, Debug, PartialEq)]
pub struct Area {
    pub id: Id,
    pub tags: Tags,
    /// Block tiles (2^20 units square) that hold blocks of this area.
    pub used: Vec<u32>,
    pub bbox: Rect,
}

impl Area {
    pub fn cell(&self) -> Cell {
        crate::geo::anchor_cell(&self.bbox)
    }
}

pub const AREA_WAY_OFFSET: Id = 2_400_000_000;
pub const AREA_REL_OFFSET: Id = 3_600_000_000;

/// Unix timestamp to `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_timestamp(ts: i64) -> String {
    let mut b = Vec::with_capacity(20);
    put_timestamp(&mut b, ts);
    // digits and ASCII punctuation, or the output of `format!`
    String::from_utf8(b).unwrap_or_default()
}

/// `format_timestamp` into a byte buffer (`out meta` writes one per
/// element).
pub fn put_timestamp(b: &mut Vec<u8>, ts: i64) {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    if !(0..=9999).contains(&y) {
        use std::io::Write;
        let _ = write!(
            b,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            y,
            m,
            d,
            secs / 3600,
            (secs / 60) % 60,
            secs % 60
        );
        return;
    }
    #[inline(always)]
    fn two(v: u32) -> [u8; 2] {
        [b'0' + (v / 10) as u8, b'0' + (v % 10) as u8]
    }
    let (y, secs) = (y as u32, secs as u32);
    let (yh, yl) = (two(y / 100), two(y % 100));
    let (mo, da) = (two(m), two(d));
    let (h, mi, se) = (two(secs / 3600), two(secs / 60 % 60), two(secs % 60));
    b.extend_from_slice(&[
        yh[0], yh[1], yl[0], yl[1], b'-', mo[0], mo[1], b'-', da[0], da[1], b'T', h[0], h[1], b':',
        mi[0], mi[1], b':', se[0], se[1], b'Z',
    ]);
}

/// A date as C++ `Timestamp(string)` reads it: 19 characters or more with
/// digits at the field positions; separators and field ranges are not
/// checked. 0 if the form does not fit.
pub fn parse_stamp(s: &str) -> Stamp {
    let b = s.as_bytes();
    let digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    if b.len() < 19 || !digits.iter().all(|&i| b[i].is_ascii_digit()) {
        return 0;
    }
    let num = |r: std::ops::Range<usize>| b[r].iter().fold(0u64, |v, c| v * 10 + (c - b'0') as u64);
    (num(0..4) & 0x3fff) << 26
        | (num(5..7) & 0xf) << 22
        | (num(8..10) & 0x1f) << 17
        | (num(11..13) & 0x1f) << 12
        | (num(14..16) & 0x3f) << 6
        | (num(17..19) & 0x3f)
}

/// The packed form of Unix time `ts`.
pub fn stamp_of(ts: i64) -> Stamp {
    let (y, m, d) = civil_from_days(ts.div_euclid(86_400));
    let secs = ts.rem_euclid(86_400) as u64;
    (y as u64 & 0x3fff) << 26
        | (m as u64) << 22
        | (d as u64) << 17
        | (secs / 3600) << 12
        | (secs / 60 % 60) << 6
        | (secs % 60)
}

/// The Unix time of a packed time, if it is a valid date (`stamp_of` inverted).
pub fn unix_of(s: Stamp) -> Option<i64> {
    let (y, m, d) = (
        s >> 26 & 0x3fff,
        (s >> 22 & 0xf) as u32,
        (s >> 17 & 0x1f) as u32,
    );
    let (h, mi, sec) = (s >> 12 & 0x1f, s >> 6 & 0x3f, s & 0x3f);
    if s >> 40 != 0
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
        || h > 23
        || mi > 59
        || sec > 59
    {
        return None;
    }
    let t = days_from_civil(y as i64, m, d) * 86_400 + (h * 3600 + mi * 60 + sec) as i64;
    (stamp_of(t) == s).then_some(t)
}

/// Text form of a packed time, as C++ `Timestamp::str`.
pub fn format_stamp(s: Stamp) -> String {
    if s == NOW {
        return "NOW".to_string();
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        s >> 26 & 0x3fff,
        s >> 22 & 0xf,
        s >> 17 & 0x1f,
        s >> 12 & 0x1f,
        s >> 6 & 0x3f,
        s & 0x3f
    )
}

/// Parse `YYYY-MM-DDTHH:MM:SSZ` (the time part and `Z` optional).
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = b.get(r)?;
        if part.iter().all(|c| c.is_ascii_digit()) {
            std::str::from_utf8(part).ok()?.parse().ok()
        } else {
            None
        }
    };
    let y = num(0..4)?;
    if b.get(4) != Some(&b'-') {
        return None;
    }
    let mo = num(5..7)?;
    if b.get(7) != Some(&b'-') {
        return None;
    }
    let d = num(8..10)?;
    let (mut h, mut mi, mut se) = (0, 0, 0);
    if b.len() > 10 {
        if b[10] != b'T' && b[10] != b' ' {
            return None;
        }
        h = num(11..13)?;
        mi = num(14..16)?;
        se = num(17..19)?;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 24 || mi > 59 || se > 60 {
        return None;
    }
    Some(days_from_civil(y, mo as u32, d as u32) * 86_400 + h * 3600 + mi * 60 + se)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_roundtrip() {
        for s in [
            "1970-01-01T00:00:00Z",
            "2024-03-20T22:57:12Z",
            "2000-02-29T12:00:00Z",
        ] {
            assert_eq!(format_timestamp(parse_timestamp(s).unwrap()), s);
        }
        assert_eq!(
            parse_timestamp("2012-09-14"),
            parse_timestamp("2012-09-14T00:00:00Z")
        );
    }

    #[test]
    fn stamps_order_like_times() {
        let s = "2013-07-01T09:02:11Z";
        assert_eq!(format_stamp(parse_stamp(s)), s);
        assert_eq!(stamp_of(parse_timestamp(s).unwrap()), parse_stamp(s));
        assert!(parse_stamp("2013-07-01T09:02:12Z") > parse_stamp(s));
        assert!(parse_stamp("2013-07-02T00:00:00Z") > parse_stamp("2013-07-01T23:59:59Z"));
        // As in C++: fields are not checked.
        assert_eq!(
            format_stamp(parse_stamp("2013-02-31T99:00:00Z")),
            "2013-02-31T03:00:00Z"
        );
        assert_eq!(parse_stamp("2013-07-01"), 0);
        assert_eq!(parse_stamp("2013-07-01T09:02:1xZ"), 0);
    }

    /// The byte writer gives what `format!` gave, also outside the years
    /// with four digits.
    #[test]
    fn put_timestamp_matches_format() {
        let old = |ts: i64| {
            let days = ts.div_euclid(86_400);
            let secs = ts.rem_euclid(86_400);
            let (y, m, d) = civil_from_days(days);
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                y,
                m,
                d,
                secs / 3600,
                (secs / 60) % 60,
                secs % 60
            )
        };
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut cases: Vec<i64> = vec![
            0,
            -1,
            1,
            86_399,
            86_400,
            951_782_400,
            1_732_406_400,
            253_402_300_799,
            253_402_300_800,
            -62_167_219_200,
            -62_167_219_201,
            i32::MAX as i64,
            i32::MIN as i64,
            1 << 40,
            -(1 << 40),
        ];
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // mostly the years of OSM data, some far outside
            cases.push(if x & 15 == 0 {
                (x >> 20) as i64 - (1 << 42)
            } else {
                1_100_000_000 + (x % 800_000_000) as i64
            });
        }
        for ts in cases {
            assert_eq!(format_timestamp(ts), old(ts), "{ts}");
        }
    }
}

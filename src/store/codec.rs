//! Compact binary encoding of stored values.
//!
//! Element chunks (data and meta tables) start with a one byte compression
//! flag (0 = raw, 1 = lz4 with prepended size). Their payload holds the
//! elements of a key range sorted by (cell, id); one chunk may span many
//! cells. It begins with a head: the element count, the cells as runs
//! (run count; per run the cell delta and length) and the ids (zigzag delta
//! at a run start, plain delta inside a run). Columns specific to the
//! element type follow. Tags come last: a per-chunk dictionary of keys and
//! of values, a tag count per element and (key, value) index pairs.
//!
//! Index values (id buckets, tag index entries, relation member buckets)
//! are uncompressed delta-coded varint lists.

use crate::geo::{Cell, CodeRange, Pt, Rect, cell_in_ranges, morton, unmorton};
use crate::model::*;
use super::{Kind, Table};
use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use std::ops::Range;

const COMPRESS_THRESHOLD: usize = 512;

/// Largest element chunk value of the tables with large chunks: four LMDB
/// overflow pages (4 KiB each, 16 bytes of page header).
pub const CHUNK_MAX: usize = 4 * 4096 - 16;

/// Largest element chunk value of the tables with small chunks: one LMDB
/// overflow page. Elements read by id (recursion, members, way geometry,
/// `out meta`) decode the whole chunk that holds them, so small chunks cut
/// the work per scattered element. The cost is about 5 % more db and 4x the
/// keys. Values of half a page or less would sit in the leaf pages, which
/// measured 1.5x slower with a cold cache.
pub const SMALL_CHUNK_MAX: usize = 4096 - 16;

/// How the chunks of a table are built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Chunks are packed close to this size (single items may exceed it).
    pub max: usize,
    /// lz4 when worthwhile, else always raw (the reader takes both).
    pub lz4: bool,
}

/// The chunk layout of `table`, for the import and the update path alike
/// (an update repacks dirty chunks with it). Element data and meta get small
/// chunks, because they are mostly read by id; areas (read by region) and
/// attic keep large ones. lz4 stays on everywhere: raw node and way data
/// measured about +12 % throughput for 11 % more db.
pub fn layout(table: Table) -> Layout {
    let max = match table {
        Table::Data(Kind::Area) | Table::Attic(_) => CHUNK_MAX,
        Table::Data(_) | Table::Meta(_) => SMALL_CHUNK_MAX,
    };
    Layout { max, lz4: true }
}

thread_local! {
    /// Set while `pack` builds chunks of a table without lz4.
    static RAW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Largest tag index entry or relation member bucket: small enough to stay
/// inside an LMDB leaf page.
pub const ENTRY_MAX: usize = 1900;

pub struct Writer {
    pub buf: Vec<u8>,
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Writer {
        Writer { buf: Vec::with_capacity(256) }
    }
    #[inline]
    pub fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }
    #[inline]
    pub fn zigzag(&mut self, v: i64) {
        self.varint(((v << 1) ^ (v >> 63)) as u64);
    }
    #[inline]
    pub fn str(&mut self, s: &str) {
        self.varint(s.len() as u64);
        self.buf.extend_from_slice(s.as_bytes());
    }
    #[inline]
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Finish the block, compressing it when worthwhile (never inside a
    /// `pack` of a table without lz4).
    pub fn finish(self) -> Vec<u8> {
        if self.buf.len() >= COMPRESS_THRESHOLD && !RAW.with(|r| r.get()) {
            let c = lz4_flex::compress_prepend_size(&self.buf);
            if c.len() + 1 < self.buf.len() {
                let mut out = Vec::with_capacity(c.len() + 1);
                out.push(1);
                out.extend_from_slice(&c);
                return out;
            }
        }
        let mut out = Vec::with_capacity(self.buf.len() + 1);
        out.push(0);
        out.extend_from_slice(&self.buf);
        out
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

#[cold]
#[inline(never)]
fn truncated() -> anyhow::Error {
    anyhow::anyhow!("truncated block")
}

#[cold]
#[inline(never)]
fn bad_varint() -> anyhow::Error {
    anyhow::anyhow!("bad varint")
}

/// The sum of the eight bytes of `w`: four 16-bit lanes of two bytes each
/// (at most 510), whose sum lands in the top lane without a carry.
#[inline(always)]
fn byte_sum(w: u64) -> u64 {
    const BYTES: u64 = 0x00ff_00ff_00ff_00ff;
    ((w & BYTES) + ((w >> 8) & BYTES)).wrapping_mul(0x0001_0001_0001_0001) >> 48
}

/// Stored strings as `&str` (invalid UTF-8, which the writer never
/// produces, reads as U+FFFD).
#[inline]
fn as_str(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or("\u{fffd}")
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    /// Bytes not yet read.
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    pub fn at_end(&self) -> bool {
        self.pos >= self.buf.len()
    }
    /// Errors are built out of line (`truncated`, `bad_varint`), which keeps
    /// this loop small enough to inline into the decoding loops.
    #[inline(always)]
    pub fn varint(&mut self) -> Result<u64> {
        let mut v: u64 = 0;
        let mut shift = 0;
        let mut pos = self.pos;
        loop {
            let Some(&b) = self.buf.get(pos) else { return Err(truncated()) };
            pos += 1;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                self.pos = pos;
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err(bad_varint());
            }
        }
    }
    #[inline]
    pub fn zigzag(&mut self) -> Result<i64> {
        let v = self.varint()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    /// `varint` without a branch per byte where eight bytes are left: the
    /// end of the varint is found in a word, and its 7-bit groups are
    /// packed together in three steps. Varints of mixed lengths (the node
    /// deltas of ways, relation members) mispredict the loop; the ids of a
    /// chunk head, mostly one byte, do not (the loop is faster there).
    #[inline(always)]
    pub fn fast_varint(&mut self) -> Result<u64> {
        let Some(b) = self.buf.get(self.pos..self.pos + 8) else { return self.varint() };
        let w = u64::from_le_bytes(b.try_into().unwrap());
        let ends = !w & 0x8080_8080_8080_8080;
        if ends == 0 {
            // longer than eight bytes
            return self.varint();
        }
        // the bytes up to the first end, without their high bits
        let mut x = w & (ends ^ (ends - 1)) & 0x7f7f_7f7f_7f7f_7f7f;
        x = ((x & 0x7f00_7f00_7f00_7f00) >> 1) | (x & 0x007f_007f_007f_007f);
        x = ((x & 0x3fff_0000_3fff_0000) >> 2) | (x & 0x0000_3fff_0000_3fff);
        x = ((x & 0x0fff_ffff_0000_0000) >> 4) | (x & 0x0000_0000_0fff_ffff);
        self.pos += (ends.trailing_zeros() as usize + 1) / 8;
        Ok(x)
    }
    #[inline(always)]
    pub fn fast_zigzag(&mut self) -> Result<i64> {
        let v = self.fast_varint()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    #[inline]
    pub fn byte(&mut self) -> Result<u8> {
        let Some(&b) = self.buf.get(self.pos) else { return Err(truncated()) };
        self.pos += 1;
        Ok(b)
    }
    /// The next `n` bytes.
    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let Some(b) = self.buf.get(self.pos..self.pos.saturating_add(n)) else { return Err(truncated()) };
        self.pos += n;
        Ok(b)
    }
    #[inline]
    pub fn str_ref(&mut self) -> Result<&'a str> {
        Ok(as_str(self.bytes_ref()?))
    }
    /// A length-prefixed string as bytes, not yet checked to be UTF-8.
    #[inline]
    pub fn bytes_ref(&mut self) -> Result<&'a [u8]> {
        let n = self.varint()? as usize;
        self.take(n)
    }
    /// Step over `n` varints without decoding them: a varint ends at a byte
    /// below 0x80, and those are counted eight bytes at a time.
    #[inline]
    pub fn skip_varints(&mut self, mut n: usize) -> Result<()> {
        const HIGH: u64 = 0x8080_8080_8080_8080;
        const LOW: u64 = 0x0101_0101_0101_0101;
        let mut pos = self.pos;
        while n > 0 {
            match self.buf.get(pos..pos + 8) {
                Some(b) => {
                    // byte i: the varints ending in bytes 0..=i (at most 8)
                    let ends = (!u64::from_le_bytes(b.try_into().unwrap()) & HIGH) >> 7;
                    let upto = ends.wrapping_mul(LOW);
                    let c = (upto >> 56) as usize;
                    if c < n {
                        n -= c;
                        pos += 8;
                        continue;
                    }
                    // the first byte where n end: 0x80 + upto - n has its
                    // high bit set from there on (no borrow, upto <= 8)
                    let reached = ((upto | HIGH) - n as u64 * LOW) & HIGH;
                    pos += reached.trailing_zeros() as usize / 8 + 1;
                    n = 0;
                }
                None => {
                    let Some(&b) = self.buf.get(pos) else { return Err(truncated()) };
                    pos += 1;
                    n -= (b < 0x80) as usize;
                }
            }
        }
        self.pos = pos;
        Ok(())
    }
    /// The next eight bytes when they are eight one-byte varints.
    #[inline(always)]
    fn eight_small(&self) -> Option<u64> {
        let b = self.buf.get(self.pos..self.pos + 8)?;
        let w = u64::from_le_bytes(b.try_into().unwrap());
        (w & 0x8080_8080_8080_8080 == 0).then_some(w)
    }
    /// The sum of the next `n` varints. Eight one-byte varints (the tag
    /// counts of untagged nodes) are added at a time.
    #[inline]
    pub fn sum_varints(&mut self, mut n: usize) -> Result<u64> {
        let mut sum = 0u64;
        while n > 0 {
            if n >= 8 {
                if let Some(w) = self.eight_small() {
                    sum = sum.wrapping_add(byte_sum(w));
                    self.pos += 8;
                    n -= 8;
                    continue;
                }
            }
            sum = sum.wrapping_add(self.varint()?);
            n -= 1;
        }
        Ok(sum)
    }
    /// The sum of the next `n` zigzag varints (the node deltas of the ways
    /// before a picked one), eight one-byte ones at a time: a byte `b`
    /// stands for `b >> 1`, negated and less one when `b` is odd, so eight
    /// of them sum to the sum of their halves less the sum of the odd bytes.
    #[inline]
    pub fn sum_zigzags(&mut self, mut n: usize) -> Result<i64> {
        let mut sum = 0i64;
        while n > 0 {
            if n >= 8 {
                if let Some(w) = self.eight_small() {
                    let odd = (w & 0x0101_0101_0101_0101) * 0xff;
                    sum = sum.wrapping_add(byte_sum((w >> 1) & 0x7f7f_7f7f_7f7f_7f7f) as i64 - byte_sum(w & odd) as i64);
                    self.pos += 8;
                    n -= 8;
                    continue;
                }
            }
            sum = sum.wrapping_add(self.fast_zigzag()?);
            n -= 1;
        }
        Ok(sum)
    }
    /// Element count with a sanity bound: every element takes at least one
    /// byte, so a corrupt count cannot cause a huge allocation.
    pub fn count(&mut self) -> Result<usize> {
        let n = self.varint()? as usize;
        if n > self.remaining().saturating_mul(8) + 64 {
            bail!("corrupt block: count {n}");
        }
        Ok(n)
    }
}

/// Decompress a stored block value into its payload.
pub fn payload(value: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    match value.first() {
        Some(0) => Ok(std::borrow::Cow::Borrowed(&value[1..])),
        Some(1) => Ok(std::borrow::Cow::Owned(lz4_flex::decompress_size_prepended(&value[1..])?)),
        _ => bail!("unknown block encoding"),
    }
}

/// Cells as one ordered number: level, then Morton code.
#[inline]
pub fn cell_value(c: Cell) -> u64 {
    ((c.level as u64) << 32) | c.code as u64
}

#[inline]
pub fn cell_from_value(v: u64) -> Cell {
    Cell { level: (v >> 32) as u8, code: v as u32 }
}

/// South-west corner of a cell in key space.
fn cell_origin(cell: Cell) -> Pt {
    if cell.level == 255 || cell.level == 0 {
        return Pt { y: 0, x: 0 };
    }
    let (ty, tx) = unmorton(cell.code);
    Pt { y: ty << 16, x: tx << 16 }
}

/// Which elements of a chunk to decode.
#[derive(Clone, Copy)]
pub enum Pick<'a> {
    All,
    /// Elements with these ids (sorted).
    Ids(&'a [Id]),
    /// Elements whose cell lies in these ranges (sorted, see `CodeRange`).
    Cells(&'a [CodeRange]),
}

impl Pick<'_> {
    fn test(&self, cell: Cell, id: Id) -> bool {
        match self {
            Pick::All => true,
            Pick::Ids(ids) => ids.binary_search(&id).is_ok(),
            Pick::Cells(ranges) => cell_in_ranges(cell, ranges),
        }
    }

    /// At most this many of the `n` elements of a chunk are picked, as far
    /// as the pick tells without its tests (`Cells`: all of them).
    fn bound(&self, n: usize) -> usize {
        match self {
            Pick::All | Pick::Cells(_) => n,
            Pick::Ids(ids) => ids.len().min(n),
        }
    }
}

/// Tests the elements of a chunk head against a `Pick`, in the order of
/// the head: sorted by (cell, id), so the cell stays the same and the ids
/// ascend over a run of elements. A cell is looked up in the ranges once
/// per run; an id is searched from the place of the previous one of its
/// run (a node chunk holds thousands of ids in a few runs).
struct Picker<'a> {
    pick: Pick<'a>,
    /// `cell_value` of the cell of the previous element (u64::MAX before
    /// the first: no cell has that value).
    cell: u64,
    /// Id of the previous element.
    id: Id,
    /// `Cells`: whether the cell lies in the ranges.
    cell_ok: bool,
    /// `Ids`: the ids before this place are below `id`.
    at: usize,
    /// `Ids`: the id at `at` (Id::MAX past the end).
    next: Id,
}

impl<'a> Picker<'a> {
    fn new(pick: Pick<'a>) -> Picker<'a> {
        Picker { pick, cell: u64::MAX, id: 0, cell_ok: false, at: 0, next: 0 }
    }

    #[inline(always)]
    fn test(&mut self, cell: Cell, id: Id) -> bool {
        let key = cell_value(cell);
        match self.pick {
            Pick::All => true,
            Pick::Ids(ids) => {
                // within a run, below the next wanted id: most elements
                if key == self.cell && id >= self.id && id < self.next {
                    self.id = id;
                    return false;
                }
                self.seek(ids, key, id)
            }
            Pick::Cells(r) => {
                if key != self.cell {
                    self.cell = key;
                    self.cell_ok = cell_in_ranges(cell, r);
                }
                self.cell_ok
            }
        }
    }

    /// `Ids`: move `at` to the first id not below `id`; whether it is `id`.
    #[inline(never)]
    fn seek(&mut self, ids: &[Id], key: u64, id: Id) -> bool {
        if key != self.cell || id < self.id {
            self.cell = key;
            self.at = ids.partition_point(|x| *x < id);
        } else if self.at < ids.len() && ids[self.at] < id {
            // gallop: the next wanted id is mostly close
            let mut step = 1;
            while self.at + step < ids.len() && ids[self.at + step] < id {
                self.at += step;
                step *= 2;
            }
            let end = (self.at + step).min(ids.len());
            self.at += 1 + ids[self.at + 1..end].partition_point(|x| *x < id);
        }
        self.id = id;
        self.next = ids.get(self.at).copied().unwrap_or(Id::MAX);
        self.at < ids.len() && self.next == id
    }
}

// ---------------------------------------------------------------------------
// Chunk head and tags, shared by all element chunks.

fn write_head(w: &mut Writer, keys: &[(Cell, Id)]) {
    w.varint(keys.len() as u64);
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for (c, _) in keys {
        let v = cell_value(*c);
        match runs.last_mut() {
            Some((cv, n)) if *cv == v => *n += 1,
            _ => runs.push((v, 1)),
        }
    }
    w.varint(runs.len() as u64);
    let mut prev = 0u64;
    for (v, n) in &runs {
        w.varint(v.wrapping_sub(prev));
        w.varint(*n);
        prev = *v;
    }
    let mut prev_id = 0u64;
    let mut i = 0;
    for (_, n) in &runs {
        for j in 0..*n as usize {
            let id = keys[i].1;
            if j == 0 {
                w.zigzag(id.wrapping_sub(prev_id) as i64);
            } else {
                w.varint(id - prev_id);
            }
            prev_id = id;
            i += 1;
        }
    }
}

fn read_head(r: &mut Reader) -> Result<Vec<(Cell, Id)>> {
    let n = r.count()?;
    let nruns = r.count()?;
    let mut runs = Vec::with_capacity(nruns.min(n));
    let mut prev = 0u64;
    let mut total = 0usize;
    for _ in 0..nruns {
        prev = prev.wrapping_add(r.varint()?);
        let len = r.varint()? as usize;
        total = total.saturating_add(len);
        runs.push((cell_from_value(prev), len));
    }
    if total != n {
        bail!("corrupt chunk head");
    }
    let mut out = Vec::with_capacity(n);
    let mut prev_id = 0u64;
    for (cell, len) in runs {
        for j in 0..len {
            let id = if j == 0 { prev_id.wrapping_add(r.zigzag()? as u64) } else { prev_id.wrapping_add(r.varint()?) };
            out.push((cell, id));
            prev_id = id;
        }
    }
    Ok(out)
}

/// The head of a chunk of `n` elements in `nruns` runs (both read
/// already), tested against `pick` as it is read, without a list of it:
/// `f(place, cell, id)` gets the picked elements in order. For `Pick::Ids`
/// the ids after the last wanted one found are stepped over (an element is
/// stored once, so once all are found no other can be picked). Leaves `r`
/// after the head.
#[inline(always)]
fn pick_head(r: &mut Reader, n: usize, nruns: usize, pick: Pick, mut f: impl FnMut(usize, Cell, Id)) -> Result<()> {
    // the runs are read beside the ids, which follow them
    let mut runs = Reader { buf: r.buf, pos: r.pos };
    r.skip_varints(2 * nruns)?;
    let want = match pick {
        Pick::Ids(ids) => ids.len(),
        _ => usize::MAX,
    };
    if want == 0 {
        return r.skip_varints(n);
    }
    let mut picker = Picker::new(pick);
    let (mut found, mut prev, mut prev_id, mut i) = (0, 0u64, 0u64, 0usize);
    for _ in 0..nruns {
        prev = prev.wrapping_add(runs.varint()?);
        let len = runs.varint()? as usize;
        if len > n - i {
            bail!("corrupt chunk head");
        }
        let cell = cell_from_value(prev);
        for j in 0..len {
            let id = if j == 0 { prev_id.wrapping_add(r.zigzag()? as u64) } else { prev_id.wrapping_add(r.varint()?) };
            if picker.test(cell, id) {
                f(i, cell, id);
                found += 1;
                if found == want {
                    return r.skip_varints(n - i - 1);
                }
            }
            prev_id = id;
            i += 1;
        }
    }
    if i != n {
        bail!("corrupt chunk head");
    }
    Ok(())
}

fn write_tags<'a>(w: &mut Writer, all: impl Iterator<Item = &'a Tags> + Clone) {
    let mut keys: FxHashMap<&str, u64> = FxHashMap::default();
    let mut vals: FxHashMap<&str, u64> = FxHashMap::default();
    let mut key_list: Vec<&str> = Vec::new();
    let mut val_list: Vec<&str> = Vec::new();
    let mut refs: Vec<(u64, u64)> = Vec::new();
    for t in all.clone() {
        for (k, v) in t.iter() {
            let ki = *keys.entry(k).or_insert_with(|| {
                key_list.push(k);
                key_list.len() as u64 - 1
            });
            let vi = *vals.entry(v).or_insert_with(|| {
                val_list.push(v);
                val_list.len() as u64 - 1
            });
            refs.push((ki, vi));
        }
    }
    w.varint(key_list.len() as u64);
    for k in &key_list {
        w.str(k);
    }
    w.varint(val_list.len() as u64);
    for v in &val_list {
        w.str(v);
    }
    for t in all {
        w.varint(t.len() as u64);
    }
    for (k, v) in refs {
        w.varint(k);
        w.varint(v);
    }
}

/// A string of a chunk's tag tables, checked as UTF-8 on first use.
enum Lazy<'a> {
    Raw(&'a [u8]),
    Str(&'a str),
}

impl<'a> Lazy<'a> {
    #[inline]
    fn len(&self) -> usize {
        match *self {
            Lazy::Str(s) => s.len(),
            Lazy::Raw(b) => b.len(),
        }
    }

    #[inline]
    fn get(&mut self) -> &'a str {
        match *self {
            Lazy::Str(s) => s,
            Lazy::Raw(b) => {
                let s = as_str(b);
                *self = Lazy::Str(s);
                s
            }
        }
    }
}

/// The string tables of a tag section. Each string is checked as UTF-8
/// when an element first uses it (sparse picks use few of them).
fn tag_strings<'a>(r: &mut Reader<'a>) -> Result<(Vec<Lazy<'a>>, Vec<Lazy<'a>>)> {
    let nk = r.count()?;
    let mut keys: Vec<Lazy> = Vec::with_capacity(nk);
    for _ in 0..nk {
        keys.push(Lazy::Raw(r.bytes_ref()?));
    }
    let nv = r.count()?;
    let mut vals: Vec<Lazy> = Vec::with_capacity(nv);
    for _ in 0..nv {
        vals.push(Lazy::Raw(r.bytes_ref()?));
    }
    Ok((keys, vals))
}

/// The tag counts of a tag section of `n` elements, read as the picked
/// elements are visited (ascending places): `next(at)` moves the
/// references (`r`, which `new` puts after the counts) to those of the
/// element at `at` and gives its count. The counts and references of the
/// elements in between are stepped over without a list of them.
struct TagCounts<'a> {
    counts: Reader<'a>,
    /// Place of the element whose count `counts` is at.
    i: usize,
    n: usize,
}

impl<'a> TagCounts<'a> {
    fn new(r: &mut Reader<'a>, n: usize) -> Result<TagCounts<'a>> {
        let counts = Reader { buf: r.buf, pos: r.pos };
        r.skip_varints(n)?;
        Ok(TagCounts { counts, i: 0, n })
    }

    #[inline]
    fn next(&mut self, r: &mut Reader, at: usize) -> Result<usize> {
        if at < self.i || at >= self.n {
            bail!("corrupt tag section");
        }
        let before = self.counts.sum_varints(at - self.i)?;
        r.skip_varints((before as usize).saturating_mul(2))?;
        self.i = at + 1;
        Ok(self.counts.varint()? as usize)
    }
}

/// Append the `c` tags at `r` to `t`.
#[inline]
fn push_tags<'a>(r: &mut Reader<'a>, c: usize, keys: &mut [Lazy<'a>], vals: &mut [Lazy<'a>], t: &mut Tags) -> Result<()> {
    // A first pass over the references sums the string lengths, so the
    // buffer of the tags is allocated once instead of growing by doubling.
    let start = r.pos;
    let mut bytes = 0;
    for _ in 0..c {
        let (ki, vi) = (r.varint()? as usize, r.varint()? as usize);
        let (Some(k), Some(v)) = (keys.get(ki), vals.get(vi)) else { bail!("corrupt tag reference") };
        bytes += k.len() + v.len();
    }
    r.pos = start;
    t.reserve(c, bytes);
    for _ in 0..c {
        let (ki, vi) = (r.varint()? as usize, r.varint()? as usize);
        let (Some(k), Some(v)) = (keys.get_mut(ki).map(Lazy::get), vals.get_mut(vi).map(Lazy::get)) else { bail!("corrupt tag reference") };
        t.push(k, v);
    }
    Ok(())
}

/// Read the tag section for the elements at `picked` (ascending positions
/// among `n`); `set(k, tags)` receives the tags of `picked[k]`.
fn read_tags(r: &mut Reader, n: usize, picked: &[usize], mut set: impl FnMut(usize, Tags)) -> Result<()> {
    if picked.is_empty() {
        return Ok(());
    }
    let (mut keys, mut vals) = tag_strings(r)?;
    let mut counts = TagCounts::new(r, n)?;
    for (p, &at) in picked.iter().enumerate() {
        let c = counts.next(r, at)?;
        let mut t = Tags::new();
        push_tags(r, c, &mut keys, &mut vals, &mut t)?;
        set(p, t);
    }
    Ok(())
}

/// What the `decode_*_where` functions keep: the elements whose tags pass
/// `keep`, in chunks whose payload passes `chunk`, which is false only
/// where no element can pass `keep` (a value the filters need does not
/// occur in it). The others are not decoded whole.
#[derive(Clone, Copy)]
pub struct TagTest<'a> {
    pub chunk: &'a (dyn Fn(&[u8]) -> bool + Sync),
    pub keep: &'a (dyn Fn(&Tags) -> bool + Sync),
    /// Keys that every element passing `keep` has (may be empty). A chunk
    /// without one of them in its key table is not read further, and the
    /// tags of an element are built only when its references hold them
    /// all: `nwr["shop"]["name"~"x"]` over a region builds the tags of the
    /// shops, not of every tagged element.
    pub keys: &'a [&'a str],
    /// Tests of a key: every element passing `keep` has, for each of them,
    /// a key that passes it (the key regex of `[~"k"~"v"]`; may be empty).
    /// Each is asked once per key of the key table of a chunk; a chunk
    /// without such a key is not read further, and the tags of an element
    /// are built only when its keys serve them all.
    pub key_tests: &'a [&'a (dyn Fn(&str) -> bool + Sync)],
    /// The tests of `keep` decided on the tag references of an element
    /// (`RefTest`), or None. When given, an element passes `keep` exactly
    /// when it passes all of them, and its tags are built only when it
    /// does: each key of the key table of a chunk is matched and each
    /// value tested at most once per chunk (`RefPlan`).
    pub refs: Option<&'a [RefTest<'a>]>,
}

impl TagTest<'_> {
    /// Whether the key table of a chunk can show that no element passes:
    /// a key is required, or a key test is asked for every key.
    fn needs_keys(&self) -> bool {
        !self.keys.is_empty() || !self.key_tests.is_empty() || self.refs.is_some_and(|t| t.iter().any(|t| matches!(t, RefTest::Has(_) | RefTest::Value { neg: false, .. })))
    }
}

/// A test of a string: a value or a key.
pub trait StrTest: Sync {
    fn test(&self, s: &str) -> bool;
}

/// Equality.
impl StrTest for String {
    fn test(&self, s: &str) -> bool {
        self == s
    }
}

/// One test of the tags of an element (`TagTest::refs`). A key may have
/// several values (stored tags are sorted by key, so `Tags::values` gives
/// all references with that key).
#[derive(Clone, Copy)]
pub enum RefTest<'a> {
    /// The element has the key.
    Has(&'a str),
    /// The element does not have the key.
    Lacks(&'a str),
    /// Some value of the key passes `value`; with `neg`, none does (also
    /// when the key is missing).
    Value { key: &'a str, value: &'a dyn StrTest, neg: bool },
    /// Some tag has a key that passes `key` and a value that passes `value`.
    KeyValue { key: &'a dyn StrTest, value: &'a dyn StrTest },
}

/// The tests of `TagTest::refs` prepared for the key table of one chunk.
struct RefPlan<'a> {
    tests: &'a [RefTest<'a>],
    /// Per key of the key table: the tests about it (of the `lazy` ones,
    /// only once `asked` for that key).
    keys: Vec<u64>,
    /// The key tests of `RefTest::KeyValue`, asked for a key only when an
    /// element has it, and whether they have been for each key: sparse
    /// picks (index candidates) use a few keys of a table of hundreds.
    /// Asked for every key up front when `TagTest::key_tests` has them.
    /// All tests when none can reject the chunk.
    lazy: u64,
    asked: Vec<bool>,
    /// The tests that look at values.
    values: u64,
    /// The tests whose key an element must have, must not have.
    has: u64,
    lacks: u64,
    /// The value tests a value of an element must pass, none may pass.
    pos: u64,
    neg: u64,
    /// Per test, the verdicts on the values of the value table found so
    /// far: 0 unknown, 1 fails, 2 passes (allocated on first use).
    verdicts: Vec<Vec<u8>>,
}

impl<'a> RefPlan<'a> {
    /// The plan for the key table at `pos` (the start of a tag section);
    /// None when a key some test needs is not in it: no element of the
    /// chunk passes. At most 64 tests.
    fn new(tests: &'a [RefTest<'a>], buf: &[u8], pos: usize, eager: bool) -> Result<Option<RefPlan<'a>>> {
        let mut r = Reader { buf, pos };
        let nk = r.count()?;
        let mut p = RefPlan { tests, keys: Vec::with_capacity(nk), lazy: 0, asked: Vec::new(), values: 0, has: 0, lacks: 0, pos: 0, neg: 0, verdicts: vec![Vec::new(); tests.len()] };
        for (j, t) in tests.iter().enumerate() {
            let bit = 1u64 << j;
            match *t {
                RefTest::Has(_) => p.has |= bit,
                RefTest::Lacks(_) => p.lacks |= bit,
                RefTest::Value { neg: false, .. } | RefTest::KeyValue { .. } => p.pos |= bit,
                RefTest::Value { neg: true, .. } => p.neg |= bit,
            }
            if matches!(t, RefTest::Value { .. } | RefTest::KeyValue { .. }) {
                p.values |= bit;
            }
            if !eager && matches!(t, RefTest::KeyValue { .. }) {
                p.lazy |= bit;
            }
        }
        if (p.has | p.pos) & !p.lazy == 0 {
            // no test can reject the chunk: every key is matched on first use
            p.lazy = u64::MAX.checked_shr(64 - tests.len() as u32).unwrap_or(0);
            p.keys = vec![0; nk];
            p.asked = vec![false; nk];
            return Ok(Some(p));
        }
        if p.lazy != 0 {
            p.asked = vec![false; nk];
        }
        let mut seen = 0u64;
        for _ in 0..nk {
            // keys compared as bytes, as `key_bits` does
            let k = r.bytes_ref()?;
            let mut m = 0;
            for (j, t) in tests.iter().enumerate() {
                let hit = match *t {
                    RefTest::Has(key) | RefTest::Lacks(key) | RefTest::Value { key, .. } => key.as_bytes() == k,
                    RefTest::KeyValue { key, .. } => p.lazy & 1 << j == 0 && key.test(as_str(k)),
                };
                if hit {
                    m |= 1 << j;
                }
            }
            seen |= m;
            p.keys.push(m);
        }
        let need = (p.has | p.pos) & !p.lazy;
        Ok((seen & need == need).then_some(p))
    }

    /// The tests about the key at `ki`, the lazy ones asked now if not yet.
    #[inline]
    fn key(&mut self, ki: usize, keys: &mut [Lazy]) -> Result<u64> {
        let Some(&m) = self.keys.get(ki) else { bail!("corrupt tag reference") };
        if self.lazy == 0 || self.asked[ki] {
            return Ok(m);
        }
        self.asked[ki] = true;
        let k = keys[ki].get();
        let mut add = 0;
        let mut todo = self.lazy;
        while todo != 0 {
            let j = todo.trailing_zeros() as usize;
            todo &= todo - 1;
            let hit = match self.tests[j] {
                RefTest::Has(key) | RefTest::Lacks(key) | RefTest::Value { key, .. } => key == k,
                RefTest::KeyValue { key, .. } => key.test(k),
            };
            if hit {
                add |= 1 << j;
            }
        }
        self.keys[ki] = m | add;
        Ok(m | add)
    }

    /// Whether the element whose `c` tag references are at `r` passes all
    /// tests; leaves `r` after them.
    #[inline]
    fn passes(&mut self, r: &mut Reader, c: usize, keys: &mut [Lazy], vals: &mut [Lazy]) -> Result<bool> {
        let (mut present, mut hit) = (0u64, 0u64);
        for _ in 0..c {
            let (ki, vi) = (r.varint()? as usize, r.varint()? as usize);
            let m = self.key(ki, keys)?;
            if m == 0 {
                continue;
            }
            present |= m;
            let mut todo = m & self.values & !hit;
            while todo != 0 {
                let j = todo.trailing_zeros() as usize;
                todo &= todo - 1;
                let seen = &mut self.verdicts[j];
                if seen.is_empty() {
                    seen.resize(vals.len(), 0);
                }
                let Some(v) = seen.get_mut(vi) else { bail!("corrupt tag reference") };
                if *v == 0 {
                    let s = vals[vi].get();
                    let pass = match self.tests[j] {
                        RefTest::Value { value, .. } | RefTest::KeyValue { value, .. } => value.test(s),
                        _ => false,
                    };
                    *v = 1 + pass as u8;
                }
                if *v == 2 {
                    hit |= 1 << j;
                }
            }
        }
        Ok(self.decide(present, hit))
    }

    #[inline]
    fn decide(&self, present: u64, hit: u64) -> bool {
        present & self.has == self.has && present & self.lacks == 0 && hit & self.pos == self.pos && hit & self.neg == 0
    }
}

/// Step over the head of a chunk (`read_head` without its list); the
/// number of elements.
fn skip_head(r: &mut Reader) -> Result<usize> {
    let n = r.count()?;
    let nruns = r.count()?;
    r.skip_varints(2 * nruns)?;
    r.skip_varints(n)?;
    Ok(n)
}

/// What the keys of the key table at `pos` (the start of a tag section)
/// serve of the needs of `test`: per key a bit for each required key it is
/// (`TagTest::keys`) and for each key test it passes
/// (`TagTest::key_tests`). None when a need is served by no key: no element
/// of the chunk passes. Empty when there are no needs (or more than 32:
/// then they are left to `keep`). A region scan asks this before it reads
/// the head of a chunk and picks its elements: most chunks of a region lack
/// a key that is not a common one, and reading the head and picking was
/// half of the time spent on them.
fn key_bits(buf: &[u8], pos: usize, test: &TagTest) -> Result<Option<Vec<u32>>> {
    let needs = test.keys.len() + test.key_tests.len();
    if needs == 0 || needs > 32 {
        return Ok(Some(Vec::new()));
    }
    let mut r = Reader { buf, pos };
    let nk = r.count()?;
    let mut bits = Vec::with_capacity(nk);
    let mut seen = 0u32;
    for _ in 0..nk {
        let k = r.bytes_ref()?;
        let mut b = 0u32;
        for (j, want) in test.keys.iter().enumerate() {
            if want.as_bytes() == k {
                b |= 1 << j;
            }
        }
        if !test.key_tests.is_empty() {
            let key = as_str(k);
            for (j, t) in test.key_tests.iter().enumerate() {
                if t(key) {
                    b |= 1 << (test.keys.len() + j);
                }
            }
        }
        seen |= b;
        bits.push(b);
    }
    Ok((seen == u32::MAX >> (32 - needs)).then_some(bits))
}

/// What the key table of a chunk tells of `TagTest` before its elements
/// are read: the needs each key serves (`key_bits`), or the reference tests
/// prepared for it (`RefPlan`, for up to 64 of them).
enum KeyInfo<'a> {
    Bits(Vec<u32>),
    Refs(RefPlan<'a>),
}

/// `KeyInfo` of the key table at `pos`; None when no element of the chunk
/// passes. Each key is matched once.
fn key_info<'a>(buf: &[u8], pos: usize, test: &TagTest<'a>) -> Result<Option<KeyInfo<'a>>> {
    Ok(match test.refs {
        Some(refs) if refs.len() <= 64 => RefPlan::new(refs, buf, pos, !test.key_tests.is_empty())?.map(KeyInfo::Refs),
        _ => key_bits(buf, pos, test)?.map(KeyInfo::Bits),
    })
}

/// The picked elements (positions among `n`, ascending) whose tags pass
/// `keep`, with their tags, from the tag section at `r`. The tags of each
/// are tested in one reused buffer and copied when they pass; with a
/// `RefPlan`, they are decided on the references and built only when they
/// pass.
fn tags_passing(r: &mut Reader, n: usize, picked: &[usize], test: TagTest, info: Option<KeyInfo>) -> Result<Vec<(usize, Tags)>> {
    let keep = test.keep;
    let mut out = Vec::new();
    if picked.is_empty() {
        return Ok(out);
    }
    let info = match info {
        Some(i) => i,
        None => match key_info(r.buf, r.pos, &test)? {
            Some(i) => i,
            None => return Ok(out),
        },
    };
    let (mut keys, mut vals) = tag_strings(r)?;
    let mut counts = TagCounts::new(r, n)?;
    // what each key of the key table serves (`key_bits`), and all needs
    let bits = match info {
        KeyInfo::Bits(b) => b,
        KeyInfo::Refs(mut plan) => {
            let empty = plan.decide(0, 0);
            for &i in picked {
                let c = counts.next(r, i)?;
                if c == 0 {
                    if empty {
                        out.push((i, Tags::new()));
                    }
                    continue;
                }
                let start = r.pos;
                if plan.passes(r, c, &mut keys, &mut vals)? {
                    r.pos = start;
                    let mut t = Tags::new();
                    push_tags(r, c, &mut keys, &mut vals, &mut t)?;
                    out.push((i, t));
                }
            }
            return Ok(out);
        }
    };
    let all = if bits.is_empty() { 0 } else { u32::MAX >> (32 - (test.keys.len() + test.key_tests.len())) };
    let mut t = Tags::new();
    let mut empty: Option<bool> = None;
    for &i in picked {
        let c = counts.next(r, i)?;
        if c == 0 {
            // most nodes: the test of an element without tags, made once
            if all == 0 && *empty.get_or_insert_with(|| keep(&Tags::new())) {
                out.push((i, Tags::new()));
            }
        } else {
            let start = r.pos;
            let mut have = 0;
            if all != 0 {
                for _ in 0..c {
                    let ki = r.varint()? as usize;
                    r.varint()?;
                    have |= bits.get(ki).copied().unwrap_or(0);
                }
            }
            if have == all {
                r.pos = start;
                t.clear();
                push_tags(r, c, &mut keys, &mut vals, &mut t)?;
                if keep(&t) {
                    out.push((i, t.clone()));
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Nodes: coordinates relative to their level-16 tile (the cell).

pub fn encode_nodes(nodes: &[&Node]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<(Cell, Id)> = nodes.iter().map(|n| (n.cell(), n.id)).collect();
    write_head(&mut w, &keys);
    for n in nodes {
        w.u16((n.pos.y & 0xffff) as u16);
        w.u16((n.pos.x & 0xffff) as u16);
    }
    write_tags(&mut w, nodes.iter().map(|n| &n.tags));
    w.finish()
}

/// The picked nodes of a node chunk at `r` as (place, cell, id), and the
/// coordinate column; leaves `r` at the tag section.
fn pick_nodes<'a>(r: &mut Reader<'a>, pick: Pick) -> Result<(usize, Vec<(usize, Cell, Id)>, &'a [u8])> {
    let (n, found) = pick_all(r, pick)?;
    let coords = r.take(n.checked_mul(4).ok_or_else(truncated)?)?;
    Ok((n, found, coords))
}

/// Position of the node at place `i` of a chunk in `cell`.
#[inline]
fn node_pos(coords: &[u8], i: usize, cell: Cell) -> Pt {
    let (ty, tx) = unmorton(cell.code);
    let c = &coords[4 * i..4 * i + 4];
    let ly = u16::from_le_bytes([c[0], c[1]]) as u32;
    let lx = u16::from_le_bytes([c[2], c[3]]) as u32;
    Pt { y: (ty << 16) | ly, x: (tx << 16) | lx }
}

pub fn decode_nodes(value: &[u8], pick: Pick, with_tags: bool) -> Result<Vec<Node>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let (n, found, coords) = pick_nodes(&mut r, pick)?;
    let mut out: Vec<Node> = found.iter().map(|&(i, cell, id)| Node { id, pos: node_pos(coords, i, cell), tags: Tags::new(), expires: NOW }).collect();
    if with_tags && !found.is_empty() {
        let picked: Vec<usize> = found.iter().map(|f| f.0).collect();
        read_tags(&mut r, n, &picked, |k, t| out[k].tags = t)?;
    }
    Ok(out)
}

/// The positions of the nodes with the given ids (sorted) in a node chunk,
/// as (id, position): `decode_nodes` without tags for `Pick::Ids`, without
/// building the nodes (way geometry reads a few nodes out of the thousands
/// of a chunk).
pub fn decode_node_positions(value: &[u8], ids: &[Id]) -> Result<Vec<(Id, Pt)>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let (_, found, coords) = pick_nodes(&mut r, Pick::Ids(ids))?;
    Ok(found.into_iter().map(|(i, cell, id)| (id, node_pos(coords, i, cell))).collect())
}

/// `decode_nodes` with tags of the picked nodes whose tags pass `keep`.
pub fn decode_nodes_where(value: &[u8], pick: Pick, test: TagTest) -> Result<Vec<Node>> {
    let data = payload(value)?;
    if !(test.chunk)(&data) {
        return Ok(Vec::new());
    }
    let mut r = Reader::new(&data);
    let mut info = None;
    if test.needs_keys() {
        let n = skip_head(&mut r)?;
        r.take(4 * n)?;
        match key_info(&data, r.pos, &test)? {
            Some(i) => info = Some(i),
            None => return Ok(Vec::new()),
        }
        r = Reader::new(&data);
    }
    let (n, found, coords) = pick_nodes(&mut r, pick)?;
    let picked: Vec<usize> = found.iter().map(|f| f.0).collect();
    let pass = tags_passing(&mut r, n, &picked, test, info)?;
    // `pass` is a part of `found`, in its order
    let mut found = found.into_iter();
    Ok(pass
        .into_iter()
        .filter_map(|(i, tags)| {
            let (_, cell, id) = found.find(|f| f.0 == i)?;
            Some(Node { expires: crate::model::NOW, id, pos: node_pos(coords, i, cell), tags })
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Ways

fn write_rect(w: &mut Writer, cell: Cell, r: &Rect) {
    let o = cell_origin(cell);
    w.varint((r.y0 - o.y.min(r.y0)) as u64);
    w.varint((r.x0 - o.x.min(r.x0)) as u64);
    w.varint((r.y1 - r.y0) as u64);
    w.varint((r.x1 - r.x0) as u64);
}

fn read_rect(r: &mut Reader, cell: Cell) -> Result<Rect> {
    let o = cell_origin(cell);
    let y0 = o.y as u64 + r.varint()?;
    let x0 = o.x as u64 + r.varint()?;
    let y1 = y0 + r.varint()?;
    let x1 = x0 + r.varint()?;
    if y1 > u32::MAX as u64 || x1 > u32::MAX as u64 {
        bail!("corrupt bounding box");
    }
    Ok(Rect { y0: y0 as u32, x0: x0 as u32, y1: y1 as u32, x1: x1 as u32 })
}

/// Bounding box and one flag: bit 0 = box present, bit 1 = `flag`.
fn write_box(w: &mut Writer, cell: Cell, r: &Rect, flag: bool) {
    w.varint((!r.is_empty()) as u64 | (flag as u64) << 1);
    if !r.is_empty() {
        write_rect(w, cell, r);
    }
}

fn read_box(r: &mut Reader, cell: Cell) -> Result<(Rect, bool)> {
    let h = r.varint()?;
    let rect = if h & 1 != 0 { read_rect(r, cell)? } else { Rect::EMPTY };
    Ok((rect, h & 2 != 0))
}

pub fn encode_ways(ways: &[&Way]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<(Cell, Id)> = ways.iter().map(|x| (x.cell(), x.id)).collect();
    write_head(&mut w, &keys);
    let mut pidx = 0i64;
    let mut pn = 0i64;
    for (way, (cell, _)) in ways.iter().zip(&keys) {
        write_box(&mut w, *cell, &way.bbox, way.missing);
        w.zigzag(way.idx as i64 - pidx);
        pidx = way.idx as i64;
        w.varint(way.nodes.len() as u64);
        for &nd in &way.nodes {
            w.zigzag((nd as i64).wrapping_sub(pn));
            pn = nd as i64;
        }
    }
    write_tags(&mut w, ways.iter().map(|x| &x.tags));
    w.finish()
}

/// Step over the bodies of `k` ways: the box flags, the box when present,
/// the index and the node list.
fn skip_way_bodies(r: &mut Reader, k: usize) -> Result<()> {
    for _ in 0..k {
        let h = r.varint()?;
        r.skip_varints(if h & 1 != 0 { 5 } else { 1 })?;
        let nn = r.count()?;
        r.skip_varints(nn)?;
    }
    Ok(())
}

/// Step over the bodies of `k` ways, adding their index deltas to `pidx`
/// and their node deltas to `pn` (both are deltas across ways).
fn sum_way_bodies(r: &mut Reader, k: usize, pidx: &mut i64, pn: &mut i64) -> Result<()> {
    for _ in 0..k {
        let h = r.varint()?;
        if h & 1 != 0 {
            r.skip_varints(4)?;
        }
        *pidx = pidx.wrapping_add(r.zigzag()?);
        let nn = r.count()?;
        *pn = pn.wrapping_add(r.sum_zigzags(nn)?);
    }
    Ok(())
}

/// The picked elements of a chunk at `r` as (place, cell, id), and the
/// element count; leaves `r` after the head.
fn pick_all(r: &mut Reader, pick: Pick) -> Result<(usize, Vec<(usize, Cell, Id)>)> {
    let n = r.count()?;
    let nruns = r.count()?;
    let mut found = Vec::with_capacity(pick.bound(n));
    pick_head(r, n, nruns, pick, |i, cell, id| found.push((i, cell, id)))?;
    Ok((n, found))
}

/// The (cell, id) of the picked elements of an element chunk of any kind
/// (they share the head), without reading the elements.
pub fn decode_keys(value: &[u8], pick: Pick) -> Result<Vec<(Cell, Id)>> {
    let data = payload(value)?;
    let (_, found) = pick_all(&mut Reader::new(&data), pick)?;
    Ok(found.into_iter().map(|(_, cell, id)| (cell, id)).collect())
}

/// The ways of a chunk; the ways between picked ones are stepped over
/// with their deltas summed, and those after the last picked one are not
/// read at all without tags.
pub fn decode_ways(value: &[u8], pick: Pick, with_tags: bool) -> Result<Vec<Way>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let (n, found) = pick_all(&mut r, pick)?;
    let mut out = Vec::with_capacity(found.len());
    let (mut pidx, mut pn) = (0i64, 0i64);
    let mut i = 0;
    for &(at, cell, id) in &found {
        sum_way_bodies(&mut r, at - i, &mut pidx, &mut pn)?;
        let (bbox, missing) = read_box(&mut r, cell)?;
        pidx = pidx.wrapping_add(r.zigzag()?);
        let nn = r.count()?;
        let mut nodes = Vec::with_capacity(nn);
        for _ in 0..nn {
            pn = pn.wrapping_add(r.fast_zigzag()?);
            nodes.push(pn as u64);
        }
        out.push(Way { id, nodes, tags: Tags::new(), bbox, idx: pidx as u32, missing, expires: NOW });
        i = at + 1;
    }
    if with_tags && !found.is_empty() {
        skip_way_bodies(&mut r, n - i)?;
        let picked: Vec<usize> = found.iter().map(|f| f.0).collect();
        read_tags(&mut r, n, &picked, |k, t| out[k].tags = t)?;
    }
    Ok(out)
}

/// `decode_ways` with tags, of the picked ways whose box passes `boxed`
/// and whose node list then passes `keep`. The node list of a way is read
/// into one buffer and copied when the way is kept; the tags of the others
/// are not built (`way(bn)` keeps the ways of a region that use nodes of a
/// set, a part of those stored around them).
pub fn decode_ways_using(value: &[u8], pick: Pick, boxed: impl Fn(&Rect) -> bool, keep: impl Fn(&[Id]) -> bool) -> Result<Vec<Way>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let (n, found) = pick_all(&mut r, pick)?;
    let mut out = Vec::new();
    let mut picked = Vec::new();
    let mut nodes: Vec<Id> = Vec::new();
    let (mut pidx, mut pn) = (0i64, 0i64);
    let mut i = 0;
    for &(at, cell, id) in &found {
        sum_way_bodies(&mut r, at - i, &mut pidx, &mut pn)?;
        i = at + 1;
        let (bbox, missing) = read_box(&mut r, cell)?;
        pidx = pidx.wrapping_add(r.zigzag()?);
        let nn = r.count()?;
        if !boxed(&bbox) {
            pn = pn.wrapping_add(r.sum_zigzags(nn)?);
            continue;
        }
        nodes.clear();
        nodes.reserve(nn);
        for _ in 0..nn {
            pn = pn.wrapping_add(r.fast_zigzag()?);
            nodes.push(pn as u64);
        }
        if keep(&nodes) {
            out.push(Way { expires: crate::model::NOW, id, nodes: nodes.clone(), tags: Tags::new(), bbox, idx: pidx as u32, missing });
            picked.push(at);
        }
    }
    if !picked.is_empty() {
        skip_way_bodies(&mut r, n - i)?;
        read_tags(&mut r, n, &picked, |k, t| out[k].tags = t)?;
    }
    Ok(out)
}

/// `decode_ways` with tags of the picked ways whose tags pass `keep`. A
/// first pass steps over the node lists to the tags (`skip_varints`); the
/// ways that pass are then decoded, the node lists up to the last of them
/// summed (node ids are deltas across ways). Where few pass (the
/// candidates of a tag index read with another tag filter), most of the
/// chunk is not decoded.
pub fn decode_ways_where(value: &[u8], pick: Pick, test: TagTest) -> Result<Vec<Way>> {
    let data = payload(value)?;
    if !(test.chunk)(&data) {
        return Ok(Vec::new());
    }
    let mut r = Reader::new(&data);
    let n = skip_head(&mut r)?;
    let body = r.pos;
    skip_way_bodies(&mut r, n)?;
    let Some(info) = key_info(&data, r.pos, &test)? else { return Ok(Vec::new()) };
    let (_, found) = pick_all(&mut Reader::new(&data), pick)?;
    let picked: Vec<usize> = found.iter().map(|f| f.0).collect();
    let pass = tags_passing(&mut r, n, &picked, test, Some(info))?;
    let mut r = Reader { buf: &data, pos: body };
    let mut out = Vec::with_capacity(pass.len());
    // `pass` is a part of `found`, in its order
    let mut found = found.into_iter();
    let (mut pidx, mut pn) = (0i64, 0i64);
    let mut i = 0;
    for (at, tags) in pass {
        let Some((_, cell, id)) = found.find(|f| f.0 == at) else { bail!("corrupt way chunk") };
        sum_way_bodies(&mut r, at - i, &mut pidx, &mut pn)?;
        i = at + 1;
        let (bbox, missing) = read_box(&mut r, cell)?;
        pidx = pidx.wrapping_add(r.zigzag()?);
        let nn = r.count()?;
        let mut nodes = Vec::with_capacity(nn);
        for _ in 0..nn {
            pn = pn.wrapping_add(r.fast_zigzag()?);
            nodes.push(pn as u64);
        }
        out.push(Way { expires: crate::model::NOW, id, nodes, tags, bbox, idx: pidx as u32, missing });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Relations; roles go through a per-chunk dictionary.

pub fn encode_relations(rels: &[&Relation]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<(Cell, Id)> = rels.iter().map(|x| (x.cell(), x.id)).collect();
    write_head(&mut w, &keys);
    let mut roles: Vec<&str> = Vec::new();
    let mut role_idx: FxHashMap<&str, u64> = FxHashMap::default();
    for rel in rels {
        for m in &rel.members {
            role_idx.entry(&*m.role).or_insert_with(|| {
                roles.push(&*m.role);
                roles.len() as u64 - 1
            });
        }
    }
    w.varint(roles.len() as u64);
    for r in &roles {
        w.str(r);
    }
    let mut pidx = 0i64;
    let mut pm = [0i64; 3];
    for (rel, (cell, _)) in rels.iter().zip(&keys) {
        write_box(&mut w, *cell, &rel.bbox, rel.spatial);
        w.zigzag(rel.idx as i64 - pidx);
        pidx = rel.idx as i64;
        w.varint(rel.members.len() as u64);
        for m in &rel.members {
            let t = m.mtype.code().min(2) as usize;
            w.varint((role_idx[&*m.role] << 2) | t as u64);
            w.zigzag((m.id as i64).wrapping_sub(pm[t]));
            pm[t] = m.id as i64;
        }
    }
    write_tags(&mut w, rels.iter().map(|x| &x.tags));
    w.finish()
}

/// The role table of a relation chunk; a role is made shared on first use.
fn read_roles<'a>(r: &mut Reader<'a>) -> Result<Vec<(&'a str, Option<std::sync::Arc<str>>)>> {
    let nroles = r.count()?;
    let mut roles = Vec::with_capacity(nroles);
    for _ in 0..nroles {
        roles.push((r.str_ref()?, None));
    }
    Ok(roles)
}

/// The members of a relation at `r`; `pm` holds the last member id per type
/// (deltas across relations).
#[inline]
fn read_members(r: &mut Reader, nm: usize, roles: &mut [(&str, Option<std::sync::Arc<str>>)], pm: &mut [i64; 3]) -> Result<Vec<Member>> {
    let mut members = Vec::with_capacity(nm);
    for _ in 0..nm {
        let h = r.fast_varint()?;
        let t = (h & 3) as usize;
        if t == 3 {
            bail!("corrupt relation block: member type 3");
        }
        pm[t] = pm[t].wrapping_add(r.fast_zigzag()?);
        let Some((name, role)) = roles.get_mut((h >> 2) as usize) else { bail!("corrupt relation block: role") };
        let role = role.get_or_insert_with(|| std::sync::Arc::from(*name)).clone();
        members.push(Member { mtype: ElemType::from_code(t as u8), id: pm[t] as u64, role });
    }
    Ok(members)
}

/// Step over the bodies of `k` relations, summing their index and member
/// deltas into `pidx` and `pm`.
fn sum_relation_bodies(r: &mut Reader, k: usize, pidx: &mut i64, pm: &mut [i64; 3]) -> Result<()> {
    for _ in 0..k {
        let h = r.varint()?;
        if h & 1 != 0 {
            r.skip_varints(4)?;
        }
        *pidx = pidx.wrapping_add(r.zigzag()?);
        let nm = r.count()?;
        for _ in 0..nm {
            let t = (r.fast_varint()? & 3) as usize;
            if t == 3 {
                bail!("corrupt relation block: member type 3");
            }
            pm[t] = pm[t].wrapping_add(r.fast_zigzag()?);
        }
    }
    Ok(())
}

/// Step over the bodies of `k` relations: box flags, the box when present,
/// the index, the members (role and type, id).
fn skip_relation_bodies(r: &mut Reader, k: usize) -> Result<()> {
    for _ in 0..k {
        let h = r.varint()?;
        r.skip_varints(if h & 1 != 0 { 5 } else { 1 })?;
        let nm = r.count()?;
        r.skip_varints(nm.saturating_mul(2))?;
    }
    Ok(())
}

/// The relations of a chunk, as `decode_ways`.
pub fn decode_relations(value: &[u8], pick: Pick, with_tags: bool) -> Result<Vec<Relation>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let (n, found) = pick_all(&mut r, pick)?;
    let mut roles = read_roles(&mut r)?;
    let mut out = Vec::with_capacity(found.len());
    let (mut pidx, mut pm) = (0i64, [0i64; 3]);
    let mut i = 0;
    for &(at, cell, id) in &found {
        sum_relation_bodies(&mut r, at - i, &mut pidx, &mut pm)?;
        i = at + 1;
        let (bbox, spatial) = read_box(&mut r, cell)?;
        pidx = pidx.wrapping_add(r.zigzag()?);
        let nm = r.count()?;
        let members = read_members(&mut r, nm, &mut roles, &mut pm)?;
        out.push(Relation { id, members, tags: Tags::new(), bbox, idx: pidx as u32, spatial, expires: NOW });
    }
    if with_tags && !found.is_empty() {
        skip_relation_bodies(&mut r, n - i)?;
        let picked: Vec<usize> = found.iter().map(|f| f.0).collect();
        read_tags(&mut r, n, &picked, |k, t| out[k].tags = t)?;
    }
    Ok(out)
}

/// `decode_relations` with tags of the picked relations whose tags pass
/// `keep`, as `decode_ways_where` (member ids are deltas across
/// relations).
pub fn decode_relations_where(value: &[u8], pick: Pick, test: TagTest) -> Result<Vec<Relation>> {
    let data = payload(value)?;
    if !(test.chunk)(&data) {
        return Ok(Vec::new());
    }
    let mut r = Reader::new(&data);
    let n = skip_head(&mut r)?;
    let roles_at = r.pos;
    let nroles = r.count()?;
    for _ in 0..nroles {
        r.bytes_ref()?;
    }
    skip_relation_bodies(&mut r, n)?;
    let Some(info) = key_info(&data, r.pos, &test)? else { return Ok(Vec::new()) };
    let (_, found) = pick_all(&mut Reader::new(&data), pick)?;
    let picked: Vec<usize> = found.iter().map(|f| f.0).collect();
    let pass = tags_passing(&mut r, n, &picked, test, Some(info))?;
    if pass.is_empty() {
        return Ok(Vec::new());
    }
    let mut r = Reader { buf: &data, pos: roles_at };
    let mut roles = read_roles(&mut r)?;
    let mut out = Vec::with_capacity(pass.len());
    // `pass` is a part of `found`, in its order
    let mut found = found.into_iter();
    let (mut pidx, mut pm) = (0i64, [0i64; 3]);
    let mut i = 0;
    for (at, tags) in pass {
        let Some((_, cell, id)) = found.find(|f| f.0 == at) else { bail!("corrupt relation chunk") };
        sum_relation_bodies(&mut r, at - i, &mut pidx, &mut pm)?;
        i = at + 1;
        let (bbox, spatial) = read_box(&mut r, cell)?;
        pidx = pidx.wrapping_add(r.zigzag()?);
        let nm = r.count()?;
        let members = read_members(&mut r, nm, &mut roles, &mut pm)?;
        out.push(Relation { expires: crate::model::NOW, id, members, tags, bbox, idx: pidx as u32, spatial });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Areas

pub fn encode_areas(areas: &[&Area]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<(Cell, Id)> = areas.iter().map(|x| (x.cell(), x.id)).collect();
    write_head(&mut w, &keys);
    let mut pidx = 0i64;
    for (a, (cell, _)) in areas.iter().zip(&keys) {
        write_box(&mut w, *cell, &a.bbox, false);
        w.zigzag(a.idx as i64 - pidx);
        pidx = a.idx as i64;
        w.varint(a.used.len() as u64);
        let mut pu = 0u64;
        for &u in &a.used {
            w.varint((u as u64).wrapping_sub(pu));
            pu = u as u64;
        }
    }
    write_tags(&mut w, areas.iter().map(|x| &x.tags));
    w.finish()
}

pub fn decode_areas(value: &[u8], pick: Pick) -> Result<Vec<Area>> {
    let mut pick = Picker::new(pick);
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let head = read_head(&mut r)?;
    let mut out = Vec::new();
    let mut picked = Vec::new();
    let mut pidx = 0i64;
    for (i, &(cell, id)) in head.iter().enumerate() {
        let (bbox, _) = read_box(&mut r, cell)?;
        pidx += r.zigzag()?;
        let nu = r.count()?;
        let mut used = Vec::with_capacity(nu);
        let mut pu = 0u64;
        for _ in 0..nu {
            pu = pu.wrapping_add(r.varint()?);
            used.push(pu as u32);
        }
        if pick.test(cell, id) {
            out.push(Area { id, tags: Tags::new(), used, idx: pidx as u32, bbox });
            picked.push(i);
        }
    }
    read_tags(&mut r, head.len(), &picked, |k, t| out[k].tags = t)?;
    Ok(out)
}

/// `decode_areas` of the picked areas whose tags pass `keep`, as
/// `decode_ways_where`; the tile lists of the others are stepped over.
pub fn decode_areas_where(value: &[u8], pick: Pick, test: TagTest) -> Result<Vec<Area>> {
    let mut pick = Picker::new(pick);
    let data = payload(value)?;
    if !(test.chunk)(&data) {
        return Ok(Vec::new());
    }
    let mut r = Reader::new(&data);
    let head = read_head(&mut r)?;
    // per picked area: where its box starts, its index
    let mut picked = Vec::new();
    let mut at = Vec::new();
    let mut pidx = 0i64;
    for (i, &(cell, id)) in head.iter().enumerate() {
        let start = r.pos;
        let h = r.varint()?;
        if h & 1 != 0 {
            r.skip_varints(4)?;
        }
        pidx += r.zigzag()?;
        let nu = r.count()?;
        r.skip_varints(nu)?;
        if pick.test(cell, id) {
            picked.push(i);
            at.push((start, pidx));
        }
    }
    let pass = tags_passing(&mut r, head.len(), &picked, test, None)?;
    let mut out = Vec::with_capacity(pass.len());
    let mut k = 0;
    for (i, tags) in pass {
        while picked[k] != i {
            k += 1;
        }
        let (start, idx) = at[k];
        let mut r = Reader { buf: &data, pos: start };
        let (cell, id) = head[i];
        let (bbox, _) = read_box(&mut r, cell)?;
        r.zigzag()?;
        let nu = r.count()?;
        let mut used = Vec::with_capacity(nu);
        let mut pu = 0u64;
        for _ in 0..nu {
            pu = pu.wrapping_add(r.varint()?);
            used.push(pu as u32);
        }
        out.push(Area { id, tags, used, idx: idx as u32, bbox });
    }
    Ok(out)
}

/// Area blocks of one area in one tile: polylines of (ilat, ilon).
pub fn encode_area_blocks(blocks: &[Vec<(u32, i32)>]) -> Vec<u8> {
    let mut w = Writer::new();
    w.varint(blocks.len() as u64);
    for b in blocks {
        w.varint(b.len() as u64);
        let (mut pl, mut po) = (0i64, 0i64);
        for &(la, lo) in b {
            w.zigzag(la as i64 - pl);
            w.zigzag(lo as i64 - po);
            pl = la as i64;
            po = lo as i64;
        }
    }
    w.finish()
}

pub fn decode_area_blocks(value: &[u8]) -> Result<Vec<Vec<(u32, i32)>>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let m = r.count()?;
        let mut b = Vec::with_capacity(m);
        let (mut pl, mut po) = (0i64, 0i64);
        for _ in 0..m {
            pl += r.zigzag()?;
            po += r.zigzag()?;
            b.push((pl as u32, po as i32));
        }
        out.push(b);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Meta chunks: the meta data of the elements of the data chunk with the same
// key (format 2), columns version, timestamp, changeset, uid (the last three
// as deltas to the previous element). The value starts with a header: the
// flag (META_RAW or META_LZ4) and the latest timestamp of the chunk, so a
// scan for `newer:` passes over a chunk without decompressing it. Values of
// format 1 (flag 0 or 1, no header, own key ranges) are read for `migrate`.

/// Flags of a meta chunk value with a header: the payload after it raw, lz4.
const META_RAW: u8 = 2;
const META_LZ4: u8 = 3;

/// Meta data of one element, stored under the element's (cell, id).
#[derive(Clone, Debug, PartialEq)]
pub struct MetaRec {
    pub cell: Cell,
    pub id: Id,
    pub meta: Meta,
}

/// The latest timestamp of a meta chunk value from its header, without
/// decompressing it; None for a value of format 1 (no header).
pub fn meta_max_time(value: &[u8]) -> Result<Option<i64>> {
    match value.first() {
        Some(&(META_RAW | META_LZ4)) => Ok(Some(Reader { buf: value, pos: 1 }.zigzag()?)),
        Some(0 | 1) => Ok(None),
        _ => bail!("unknown meta chunk encoding"),
    }
}

/// The payload of a meta chunk value of either format.
fn meta_payload(value: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    match value.first() {
        Some(&f @ (META_RAW | META_LZ4)) => {
            let mut r = Reader { buf: value, pos: 1 };
            r.zigzag()?;
            let rest = &value[r.pos..];
            Ok(if f == META_RAW { std::borrow::Cow::Borrowed(rest) } else { std::borrow::Cow::Owned(lz4_flex::decompress_size_prepended(rest)?) })
        }
        _ => payload(value),
    }
}

pub fn encode_meta(recs: &[&MetaRec]) -> Vec<u8> {
    let block = encode_meta_block(recs);
    let max = recs.iter().map(|m| m.meta.timestamp).max().unwrap_or(i64::MIN);
    let mut head = Writer::new();
    head.buf.push(block[0] + META_RAW);
    head.zigzag(max);
    head.buf.extend_from_slice(&block[1..]);
    head.buf
}

/// A meta chunk value of format 1 (no header), for tests of `migrate`.
pub fn encode_meta_v1(recs: &[&MetaRec]) -> Vec<u8> {
    encode_meta_block(recs)
}

fn encode_meta_block(recs: &[&MetaRec]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<(Cell, Id)> = recs.iter().map(|m| (m.cell, m.id)).collect();
    write_head(&mut w, &keys);
    for m in recs {
        w.varint(m.meta.version as u64);
    }
    let mut p = 0i64;
    for m in recs {
        w.zigzag(m.meta.timestamp.wrapping_sub(p));
        p = m.meta.timestamp;
    }
    let mut p = 0i64;
    for m in recs {
        w.zigzag((m.meta.changeset as i64).wrapping_sub(p));
        p = m.meta.changeset as i64;
    }
    let mut p = 0i64;
    for m in recs {
        w.zigzag(m.meta.uid as i64 - p);
        p = m.meta.uid as i64;
    }
    w.finish()
}

/// The sums of a delta column of `n` values at the places `at`
/// (ascending, not empty), handed to `set` with the number of the place;
/// the values after the last place are stepped over.
#[inline(always)]
fn delta_column(r: &mut Reader, n: usize, at: &[u32], mut set: impl FnMut(usize, i64)) -> Result<()> {
    let mut sum = 0i64;
    let mut i = 0u32;
    for (k, &p) in at.iter().enumerate() {
        while i <= p {
            sum = sum.wrapping_add(r.zigzag()?);
            i += 1;
        }
        set(k, sum);
    }
    r.skip_varints(n - i as usize)
}

/// The meta data of the picked elements of a chunk. The head is tested
/// as it is read, and the columns are read for the picked elements only:
/// the version column is stepped over between them, the three delta
/// columns are summed up to the last of them (`out meta` of a box takes a
/// part of most meta chunks it reads, which hold some thousand elements).
pub fn decode_meta(value: &[u8], pick: Pick) -> Result<Vec<MetaRec>> {
    let data = meta_payload(value)?;
    let mut r = Reader::new(&data);
    let n = r.count()?;
    let nruns = r.count()?;
    let mut runs = Vec::with_capacity(nruns.min(n));
    let mut prev = 0u64;
    let mut total = 0usize;
    for _ in 0..nruns {
        prev = prev.wrapping_add(r.varint()?);
        let len = r.varint()? as usize;
        total = total.saturating_add(len);
        runs.push((cell_from_value(prev), len));
    }
    if total != n || n > u32::MAX as usize {
        bail!("corrupt chunk head");
    }
    // the places of the picked elements among the n of the chunk
    let bound = if matches!(pick, Pick::Cells(_)) { 0 } else { pick.bound(n) };
    let mut pick = Picker::new(pick);
    let mut at: Vec<u32> = Vec::with_capacity(bound);
    let mut out: Vec<MetaRec> = Vec::with_capacity(bound);
    let mut prev_id = 0u64;
    let mut i = 0u32;
    for (cell, len) in runs {
        for j in 0..len {
            let id = if j == 0 { prev_id.wrapping_add(r.zigzag()? as u64) } else { prev_id.wrapping_add(r.varint()?) };
            if pick.test(cell, id) {
                at.push(i);
                out.push(MetaRec { cell, id, meta: Meta::default() });
            }
            prev_id = id;
            i += 1;
        }
    }
    if at.is_empty() {
        return Ok(out);
    }
    let mut i = 0;
    for (m, &p) in out.iter_mut().zip(&at) {
        r.skip_varints(p as usize - i)?;
        m.meta.version = r.varint()? as u32;
        i = p as usize + 1;
    }
    r.skip_varints(n - i)?;
    delta_column(&mut r, n, &at, |k, v| out[k].meta.timestamp = v)?;
    delta_column(&mut r, n, &at, |k, v| out[k].meta.changeset = v as u64)?;
    delta_column(&mut r, n, &at, |k, v| out[k].meta.uid = v as u32)?;
    Ok(out)
}

/// Id and timestamp of the picked elements of a meta chunk: the two columns
/// after it are not read.
pub fn decode_meta_times(value: &[u8], pick: Pick) -> Result<Vec<(Id, i64)>> {
    let data = meta_payload(value)?;
    let mut r = Reader::new(&data);
    let head = read_head(&mut r)?;
    for _ in 0..head.len() {
        r.varint()?;
    }
    let mut out = Vec::with_capacity(head.len());
    let mut p = 0i64;
    for &(cell, id) in &head {
        p = p.wrapping_add(r.zigzag()?);
        if pick.test(cell, id) {
            out.push((id, p));
        }
    }
    Ok(out)
}

/// The (cell, id) of the picked elements of a meta chunk whose timestamp
/// and uid pass `keep(timestamp, uid)`. Only the head and the timestamp
/// column are read, and the uid column when `uids` (else `keep` gets uid
/// 0): `node(newer:..)(bbox)` tests the meta data of a region before any
/// element of it is decoded.
pub fn decode_meta_keys_where(value: &[u8], pick: Pick, uids: bool, keep: impl Fn(i64, u32) -> bool) -> Result<Vec<(Cell, Id)>> {
    let data = meta_payload(value)?;
    let mut r = Reader::new(&data);
    let (n, found) = pick_all(&mut r, pick)?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    if n > u32::MAX as usize {
        bail!("corrupt chunk head");
    }
    let at: Vec<u32> = found.iter().map(|f| f.0 as u32).collect();
    // the version column
    r.skip_varints(n)?;
    let mut times = vec![0i64; at.len()];
    delta_column(&mut r, n, &at, |k, v| times[k] = v)?;
    let mut ids = vec![0u32; if uids { at.len() } else { 0 }];
    if uids {
        // the changeset column
        r.skip_varints(n)?;
        delta_column(&mut r, n, &at, |k, v| ids[k] = v as u32)?;
    }
    Ok(found
        .iter()
        .enumerate()
        .filter(|&(k, _)| keep(times[k], if uids { ids[k] } else { 0 }))
        .map(|(_, &(_, cell, id))| (cell, id))
        .collect())
}

// ---------------------------------------------------------------------------
// Attic records: the past states of an element in one cell. A chunk holds the
// head, per record the state count, the byte length and the states, and
// last the tags of all states.
//
// A state is coded against the state before it in the record: its start
// against the end of that one, meta data and tags as "the same" where they
// are (states that a node or member change splits off a version), the
// timestamp as the start of the state where it is, positions and boxes as
// differences, a node or member list as the same, as a change of the list
// before (the items kept at its start and end, and the new middle), or in
// full.

/// A past state of an element, valid from `from` until before `expires`.
#[derive(Clone, Debug, PartialEq)]
pub struct AtticState<T> {
    pub from: Stamp,
    pub expires: Stamp,
    pub meta: Meta,
    /// `None`: not a state but the deletion with this meta data, at time `from`.
    pub elem: Option<T>,
    /// Ways: geometry or node list change with the end of this state, so
    /// that relations using the way get a new state too.
    pub shape_ended: bool,
}

/// The attic states of an element in one cell, sorted by `from`.
#[derive(Clone, Debug, PartialEq)]
pub struct AtticRec<T> {
    pub cell: Cell,
    pub id: Id,
    pub states: Vec<AtticState<T>>,
}

impl<T> AtticRec<T> {
    /// The state in effect at `at`.
    pub fn state_at(&self, at: Stamp) -> Option<&AtticState<T>> {
        self.states.iter().find(|s| s.elem.is_some() && s.from <= at && at < s.expires)
    }
}

/// Flags of an attic state.
const A_ELEM: u64 = 1;
const A_SHAPE_ENDED: u64 = 2;
/// Meta data as the state before.
const A_SAME_META: u64 = 4;
/// Tags as the state before with an element.
const A_SAME_TAGS: u64 = 8;
/// The meta timestamp is the start of the state.
const A_TIME_AT_START: u64 = 16;

/// Element columns of attic records, tags excepted, each coded against the
/// element of the state before in the record (`prev`, `cur`).
pub trait AtticBody: Clone {
    fn write_body(&self, w: &mut Writer, prev: Option<&Self>);
    /// Read the columns of the next state into `cur`, which holds the
    /// element of the state before (or nothing): lists change in place.
    fn step_body(r: &mut Reader, id: Id, cur: &mut Option<Self>) -> Result<()>;
    /// Step over a body without building it.
    fn skip_body(r: &mut Reader) -> Result<()>;
    fn body_tags(&self) -> &Tags;
    fn set_body_tags(&mut self, t: Tags);
}

fn delta(w: &mut Writer, v: u32, prev: u32) {
    w.zigzag(v as i64 - prev as i64);
}

fn undelta(r: &mut Reader, prev: u32) -> Result<u32> {
    let v = prev as i64 + r.zigzag()?;
    u32::try_from(v).map_err(|_| anyhow::anyhow!("corrupt attic record"))
}

fn write_rect_delta(w: &mut Writer, b: &Rect, p: &Rect) {
    for (v, q) in [(b.y0, p.y0), (b.x0, p.x0), (b.y1, p.y1), (b.x1, p.x1)] {
        delta(w, v, q);
    }
}

fn read_rect_delta(r: &mut Reader, p: &Rect) -> Result<Rect> {
    Ok(Rect { y0: undelta(r, p.y0)?, x0: undelta(r, p.x0)?, y1: undelta(r, p.y1)?, x1: undelta(r, p.x1)? })
}

/// A node or member list against the list before: 0 the same, 1 a change
/// (items kept at the start, items kept at the end, the new middle), 2 in
/// full. `put` writes an item, `get` reads one.
fn write_list<I: PartialEq>(w: &mut Writer, list: &[I], prev: Option<&[I]>, mut put: impl FnMut(&mut Writer, &I)) {
    let Some(p) = prev else {
        w.varint(2);
        w.varint(list.len() as u64);
        list.iter().for_each(|i| put(w, i));
        return;
    };
    if p == list {
        w.varint(0);
        return;
    }
    let start = p.iter().zip(list).take_while(|(a, b)| a == b).count();
    let end = p[start..].iter().rev().zip(list[start..].iter().rev()).take_while(|(a, b)| a == b).count();
    if start + end == 0 {
        w.varint(2);
        w.varint(list.len() as u64);
        list.iter().for_each(|i| put(w, i));
        return;
    }
    w.varint(1);
    w.varint(start as u64);
    w.varint(end as u64);
    let middle = &list[start..list.len() - end];
    w.varint(middle.len() as u64);
    middle.iter().for_each(|i| put(w, i));
}

fn read_list<'a, I>(r: &mut Reader<'a>, cur: &mut Vec<I>, mut get: impl FnMut(&mut Reader<'a>) -> Result<I>) -> Result<()> {
    match r.varint()? {
        0 => {}
        1 => {
            let (start, end) = (r.varint()? as usize, r.varint()? as usize);
            let n = r.count()?;
            if start + end > cur.len() {
                bail!("corrupt attic list change");
            }
            let mut middle = Vec::with_capacity(n);
            for _ in 0..n {
                middle.push(get(r)?);
            }
            let stop = cur.len() - end;
            cur.splice(start..stop, middle);
        }
        2 => {
            let n = r.count()?;
            cur.clear();
            cur.reserve(n);
            for _ in 0..n {
                cur.push(get(r)?);
            }
        }
        _ => bail!("corrupt attic list"),
    }
    Ok(())
}

fn skip_list(r: &mut Reader, mut skip: impl FnMut(&mut Reader) -> Result<()>) -> Result<()> {
    let n = match r.varint()? {
        0 => 0,
        1 => {
            r.varint()?;
            r.varint()?;
            r.varint()?
        }
        2 => r.varint()?,
        _ => bail!("corrupt attic list"),
    };
    for _ in 0..n {
        skip(r)?;
    }
    Ok(())
}

impl AtticBody for Node {
    fn write_body(&self, w: &mut Writer, prev: Option<&Self>) {
        let p = prev.map_or(Pt { y: 0, x: 0 }, |p| p.pos);
        delta(w, self.pos.y, p.y);
        delta(w, self.pos.x, p.x);
    }
    fn step_body(r: &mut Reader, id: Id, cur: &mut Option<Node>) -> Result<()> {
        let p = cur.as_ref().map_or(Pt { y: 0, x: 0 }, |c| c.pos);
        let pos = Pt { y: undelta(r, p.y)?, x: undelta(r, p.x)? };
        *cur = Some(Node { id, pos, tags: Tags::new(), expires: NOW });
        Ok(())
    }
    fn skip_body(r: &mut Reader) -> Result<()> {
        r.varint()?;
        r.varint()?;
        Ok(())
    }
    fn body_tags(&self) -> &Tags {
        &self.tags
    }
    fn set_body_tags(&mut self, t: Tags) {
        self.tags = t;
    }
}

impl AtticBody for Way {
    fn write_body(&self, w: &mut Writer, prev: Option<&Self>) {
        write_rect_delta(w, &self.bbox, prev.map_or(&Rect { y0: 0, x0: 0, y1: 0, x1: 0 }, |p| &p.bbox));
        delta(w, self.idx, prev.map_or(0, |p| p.idx));
        w.varint(self.missing as u64);
        let mut last = 0i64;
        write_list(w, &self.nodes, prev.map(|p| p.nodes.as_slice()), |w, &n| {
            w.zigzag((n as i64).wrapping_sub(last));
            last = n as i64;
        });
    }
    fn step_body(r: &mut Reader, id: Id, cur: &mut Option<Way>) -> Result<()> {
        let w = cur.get_or_insert_with(|| Way { id, nodes: Vec::new(), tags: Tags::new(), bbox: Rect { y0: 0, x0: 0, y1: 0, x1: 0 }, idx: 0, missing: false, expires: NOW });
        w.bbox = read_rect_delta(r, &w.bbox)?;
        w.idx = undelta(r, w.idx)?;
        w.missing = r.varint()? != 0;
        let mut last = 0i64;
        read_list(r, &mut w.nodes, |r| {
            last = last.wrapping_add(r.zigzag()?);
            Ok(last as u64)
        })
    }
    fn skip_body(r: &mut Reader) -> Result<()> {
        for _ in 0..6 {
            r.varint()?;
        }
        skip_list(r, |r| r.varint().map(|_| ()))
    }
    fn body_tags(&self) -> &Tags {
        &self.tags
    }
    fn set_body_tags(&mut self, t: Tags) {
        self.tags = t;
    }
}

impl AtticBody for Relation {
    fn write_body(&self, w: &mut Writer, prev: Option<&Self>) {
        write_rect_delta(w, &self.bbox, prev.map_or(&Rect { y0: 0, x0: 0, y1: 0, x1: 0 }, |p| &p.bbox));
        delta(w, self.idx, prev.map_or(0, |p| p.idx));
        w.varint(self.spatial as u64);
        let mut last = 0i64;
        write_list(w, &self.members, prev.map(|p| p.members.as_slice()), |w, m| {
            w.buf.push(m.mtype.code());
            w.zigzag((m.id as i64).wrapping_sub(last));
            last = m.id as i64;
            w.str(&m.role);
        });
    }
    fn step_body(r: &mut Reader, id: Id, cur: &mut Option<Relation>) -> Result<()> {
        let rel = cur.get_or_insert_with(|| Relation { id, members: Vec::new(), tags: Tags::new(), bbox: Rect { y0: 0, x0: 0, y1: 0, x1: 0 }, idx: 0, spatial: false, expires: NOW });
        rel.bbox = read_rect_delta(r, &rel.bbox)?;
        rel.idx = undelta(r, rel.idx)?;
        rel.spatial = r.varint()? != 0;
        let mut last = 0i64;
        let mut roles: FxHashMap<&str, std::sync::Arc<str>> = FxHashMap::default();
        read_list(r, &mut rel.members, |r| {
            let mtype = ElemType::from_code(r.byte()?);
            last = last.wrapping_add(r.zigzag()?);
            let role = r.str_ref()?;
            let role = roles.entry(role).or_insert_with(|| role.into()).clone();
            Ok(Member { mtype, id: last as u64, role })
        })
    }
    fn skip_body(r: &mut Reader) -> Result<()> {
        for _ in 0..6 {
            r.varint()?;
        }
        skip_list(r, |r| {
            r.byte()?;
            r.varint()?;
            r.str_ref()?;
            Ok(())
        })
    }
    fn body_tags(&self) -> &Tags {
        &self.tags
    }
    fn set_body_tags(&mut self, t: Tags) {
        self.tags = t;
    }
}

/// The states of one record, coded against each other (see above); the
/// tags go to `tags`, empty for states without own tags.
fn write_states<'a, T: AtticBody>(b: &mut Writer, states: &'a [AtticState<T>], tags: &mut Vec<&'a Tags>, none: &'a Tags) {
    let (mut end, mut meta) = (0u64, Meta::default());
    let mut prev: Option<&T> = None;
    for (i, s) in states.iter().enumerate() {
        let same_meta = i > 0 && s.meta == meta;
        let at_start = !same_meta && crate::model::unix_of(s.from) == Some(s.meta.timestamp);
        let same_tags = matches!((&s.elem, prev), (Some(e), Some(p)) if e.body_tags() == p.body_tags());
        let mut flags = s.shape_ended as u64 * A_SHAPE_ENDED | same_meta as u64 * A_SAME_META | at_start as u64 * A_TIME_AT_START;
        if s.elem.is_some() {
            flags |= A_ELEM | same_tags as u64 * A_SAME_TAGS;
        }
        b.varint(flags);
        b.zigzag(s.from.wrapping_sub(end) as i64);
        b.varint(s.expires.wrapping_sub(s.from));
        if !same_meta {
            b.zigzag(s.meta.version as i64 - meta.version as i64);
            if !at_start {
                b.zigzag(s.meta.timestamp.wrapping_sub(meta.timestamp));
            }
            b.zigzag((s.meta.changeset as i64).wrapping_sub(meta.changeset as i64));
            b.varint(s.meta.uid as u64);
        }
        match &s.elem {
            Some(e) => {
                e.write_body(b, prev);
                prev = Some(e);
                tags.push(if same_tags { none } else { e.body_tags() });
            }
            None => tags.push(none),
        }
        (end, meta) = (s.expires, s.meta);
    }
}

/// Reads the states of one record in order; `next` gives each with its
/// flags, the element of a state with one being in `cur`.
struct StateReader<'a, T> {
    b: Reader<'a>,
    id: Id,
    end: Stamp,
    meta: Meta,
    cur: Option<T>,
}

impl<'a, T: AtticBody> StateReader<'a, T> {
    fn new(body: &'a [u8], id: Id) -> Self {
        StateReader { b: Reader::new(body), id, end: 0, meta: Meta::default(), cur: None }
    }

    /// (flags, from, expires, meta) of the next state; with `body`, the
    /// element goes to `cur`, else it is skipped.
    fn head(&mut self) -> Result<(u64, Stamp, Stamp, Meta)> {
        let b = &mut self.b;
        let flags = b.varint()?;
        let from = self.end.wrapping_add(b.zigzag()? as u64);
        let expires = from.wrapping_add(b.varint()?);
        if flags & A_SAME_META == 0 {
            let version = (self.meta.version as i64 + b.zigzag()?) as u32;
            let timestamp = if flags & A_TIME_AT_START != 0 { crate::model::unix_of(from).context("corrupt attic time")? } else { self.meta.timestamp.wrapping_add(b.zigzag()?) };
            let changeset = (self.meta.changeset as i64).wrapping_add(b.zigzag()?) as u64;
            self.meta = Meta { version, timestamp, changeset, uid: b.varint()? as u32 };
        }
        self.end = expires;
        Ok((flags, from, expires, self.meta))
    }

    fn body(&mut self) -> Result<()> {
        T::step_body(&mut self.b, self.id, &mut self.cur)
    }
}

pub fn encode_attic<T: AtticBody>(recs: &[&AtticRec<T>]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<(Cell, Id)> = recs.iter().map(|r| (r.cell, r.id)).collect();
    write_head(&mut w, &keys);
    let none = Tags::new();
    let mut tags = Vec::new();
    for r in recs {
        let mut b = Writer::new();
        write_states(&mut b, &r.states, &mut tags, &none);
        w.varint(r.states.len() as u64);
        w.varint(b.buf.len() as u64);
        w.buf.extend_from_slice(&b.buf);
    }
    write_tags(&mut w, tags.into_iter());
    w.finish()
}

pub fn decode_attic<T: AtticBody>(value: &[u8], pick: Pick) -> Result<Vec<AtticRec<T>>> {
    decode_attic_with(value, pick, true)
}

/// `decode_attic`, with the tags of the states only if `with_tags`.
pub fn decode_attic_with<T: AtticBody>(value: &[u8], pick: Pick, with_tags: bool) -> Result<Vec<AtticRec<T>>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let head = read_head(&mut r)?;
    let mut out: Vec<AtticRec<T>> = Vec::new();
    // States with tags of their own among all states of the chunk, with
    // their record and state; and states with the tags of the one before.
    let mut picked = Vec::new();
    let mut slots = Vec::new();
    let mut same = Vec::new();
    let mut total = 0usize;
    for &(cell, id) in &head {
        let n = r.count()?;
        let body = r.bytes_ref()?;
        if pick.test(cell, id) {
            let mut sr = StateReader::<T>::new(body, id);
            let mut states = Vec::with_capacity(n);
            for i in 0..n {
                let (flags, from, expires, meta) = sr.head()?;
                let elem = if flags & A_ELEM != 0 {
                    sr.body()?;
                    if flags & A_SAME_TAGS != 0 {
                        same.push((out.len(), i));
                    } else {
                        picked.push(total + i);
                        slots.push((out.len(), i));
                    }
                    sr.cur.clone()
                } else {
                    None
                };
                states.push(AtticState { from, expires, meta, elem, shape_ended: flags & A_SHAPE_ENDED != 0 });
            }
            out.push(AtticRec { cell, id, states });
        }
        total += n;
    }
    if with_tags {
        read_tags(&mut r, total, &picked, |k, t| {
            let (rec, i) = slots[k];
            if let Some(e) = &mut out[rec].states[i].elem {
                e.set_body_tags(t);
            }
        })?;
        // In record order, so that a chain of "the same" ends at tags of its own.
        for (rec, i) in same {
            let states = &mut out[rec].states;
            let t = states[..i].iter().rev().find_map(|s| s.elem.as_ref()).map(|e| e.body_tags().clone()).unwrap_or_default();
            if let Some(e) = &mut states[i].elem {
                e.set_body_tags(t);
            }
        }
    }
    Ok(out)
}

/// The state in effect at `at` of each picked record, with its `expires`.
/// Only that state is built; `AtticRec::state_at` on `decode_attic` gives the
/// same, at the price of every state of every record with its tags.
pub fn decode_attic_at<T: AtticBody>(value: &[u8], pick: Pick, at: Stamp, with_tags: bool) -> Result<Vec<(T, Stamp, Meta)>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let head = read_head(&mut r)?;
    let mut out: Vec<(T, Stamp, Meta)> = Vec::new();
    let mut picked = Vec::new();
    let mut total = 0usize;
    for &(cell, id) in &head {
        let n = r.count()?;
        let body = r.bytes_ref()?;
        if pick.test(cell, id) {
            let mut sr = StateReader::<T>::new(body, id);
            // The last state with tags of its own.
            let mut own = None;
            for i in 0..n {
                let (flags, from, expires, meta) = sr.head()?;
                // States are sorted by `from`: none of the rest can apply.
                if from > at {
                    break;
                }
                if flags & A_ELEM == 0 {
                    continue;
                }
                if i + 1 == n && expires <= at {
                    // The last state of this record has already ended.
                    break;
                }
                sr.body()?;
                if flags & A_SAME_TAGS == 0 {
                    own = Some(total + i);
                }
                if at < expires {
                    out.push((sr.cur.take().context("attic state without element")?, expires, meta));
                    if with_tags {
                        picked.push(own.unwrap_or(total + i));
                    }
                    break;
                }
            }
        }
        total += n;
    }
    if with_tags {
        // A record contributes at most one result and its tag slots are
        // earlier than those of the next record.
        read_tags(&mut r, total, &picked, |k, t| out[k].0.set_body_tags(t))?;
    }
    Ok(out)
}

/// The meta data of all states and deletions of the picked records.
pub fn decode_attic_metas<T: AtticBody>(value: &[u8], pick: Pick) -> Result<Vec<(Id, Meta)>> {
    let data = payload(value)?;
    let mut r = Reader::new(&data);
    let head = read_head(&mut r)?;
    let mut out = Vec::new();
    for &(cell, id) in &head {
        let n = r.count()?;
        let body = r.bytes_ref()?;
        if pick.test(cell, id) {
            let mut sr = StateReader::<T>::new(body, id);
            for _ in 0..n {
                let (flags, _, _, meta) = sr.head()?;
                out.push((id, meta));
                if flags & A_ELEM != 0 {
                    T::skip_body(&mut sr.b)?;
                }
            }
        }
    }
    Ok(out)
}

/// Attic id index buckets: (id low bits, cell, latest `expires` in that cell),
/// sorted; an id has one entry per cell with attic records. The entries are
/// coded like id buckets, each followed by its time.
pub fn encode_attic_ids(entries: &[(u16, Cell, Stamp)]) -> Vec<u8> {
    let mut w = Writer::new();
    let (mut plo, mut prev) = (0u16, Cell::tile(0));
    for &(lo, cell, last) in entries {
        let t = if cell == prev { 0 } else if cell.level == prev.level { 1 } else { 2 };
        w.varint(((lo - plo) as u64) << 2 | t);
        if t == 2 {
            w.buf.push(cell.level);
        }
        if t != 0 {
            w.varint(cell_step(prev.code, cell.code));
        }
        w.varint(last);
        (plo, prev) = (lo, cell);
    }
    w.buf
}

pub fn decode_attic_ids(value: &[u8]) -> Result<Vec<(u16, Cell, Stamp)>> {
    let mut r = Reader::new(value);
    let mut out = Vec::new();
    let (mut plo, mut prev) = (0u64, Cell::tile(0));
    while !r.at_end() {
        let h = r.varint()?;
        plo += h >> 2;
        match h & 3 {
            0 => {}
            1 => prev.code = apply_step(prev.code, r.varint()?)?,
            2 => {
                prev.level = r.byte()?;
                prev.code = apply_step(prev.code, r.varint()?)?;
            }
            _ => bail!("corrupt attic id bucket"),
        }
        if plo >= 1 << ID_BUCKET_BITS {
            bail!("corrupt attic id bucket");
        }
        out.push((plo as u16, prev, r.varint()?));
    }
    Ok(out)
}

/// A sorted list of ids (changelog entries).
pub fn encode_ids(ids: &[Id]) -> Vec<u8> {
    let mut w = Writer::new();
    let mut p = 0;
    for &id in ids {
        w.varint(id - p);
        p = id;
    }
    w.buf
}

pub fn decode_ids(value: &[u8]) -> Result<Vec<Id>> {
    let mut r = Reader::new(value);
    let mut out = Vec::new();
    let mut p = 0;
    while !r.at_end() {
        p += r.varint()?;
        out.push(p);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Change log buckets: the ids changed at each second of one hour (the key is
// the packed time of the hour). Per second: the second within the hour
// (`stamp & CHANGE_SECONDS`) as delta, the id count, the first id as zigzag
// delta to the first id of the second before, then id deltas.

/// Bits of a packed time below the hour.
pub const CHANGE_SECONDS: u64 = 0xfff;

pub fn encode_change_bucket(groups: &[(u16, Vec<Id>)]) -> Vec<u8> {
    let mut w = Writer::new();
    let (mut ps, mut pfirst) = (0u16, 0u64);
    for (sec, ids) in groups {
        w.varint((sec - ps) as u64);
        ps = *sec;
        w.varint(ids.len() as u64);
        let mut prev = 0;
        for (i, &id) in ids.iter().enumerate() {
            if i == 0 {
                w.zigzag(id.wrapping_sub(pfirst) as i64);
                pfirst = id;
            } else {
                w.varint(id - prev);
            }
            prev = id;
        }
    }
    w.buf
}

pub fn decode_change_bucket(value: &[u8]) -> Result<Vec<(u16, Vec<Id>)>> {
    let mut r = Reader::new(value);
    let mut out = Vec::new();
    let (mut sec, mut pfirst) = (0u64, 0u64);
    while !r.at_end() {
        sec += r.varint()?;
        if sec > CHANGE_SECONDS {
            bail!("corrupt change bucket");
        }
        let n = r.count()?;
        let mut ids = Vec::with_capacity(n);
        let mut prev = 0u64;
        for i in 0..n {
            let id = if i == 0 {
                pfirst = pfirst.wrapping_add(r.zigzag()? as u64);
                pfirst
            } else {
                prev.wrapping_add(r.varint()?)
            };
            ids.push(id);
            prev = id;
        }
        out.push((sec as u16, ids));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Packing sorted elements into chunks.

/// Split `n` sorted items into consecutive chunks whose encoding stays
/// within `layout.max` (single items may exceed it), filling each to at
/// least 95 % of it where possible. `encode` encodes a range of the items
/// with `Writer::finish`, which leaves the chunks raw here when the layout
/// has no lz4.
pub fn pack(layout: Layout, n: usize, encode: impl FnMut(Range<usize>) -> Vec<u8>) -> Vec<(Range<usize>, Vec<u8>)> {
    pack_sized(layout, n, |i| i as u64, encode)
}

/// `pack` with a size estimate per item: `upto(i)` is the summed estimate
/// of the items `..i` (non-decreasing). Each try takes the items whose
/// estimate should give the aimed size, which needs fewer tries than
/// counting items when their sizes differ (tags, way lengths).
pub fn pack_sized(layout: Layout, n: usize, upto: impl Fn(usize) -> u64, mut encode: impl FnMut(Range<usize>) -> Vec<u8>) -> Vec<(Range<usize>, Vec<u8>)> {
    /// Smallest accepted fill; tries aim at the middle of [FILL, 1] x max.
    const FILL: f64 = 0.95;
    const TRIES: usize = 10;
    /// Restores the thread's raw flag, also on a panic in `encode`.
    struct Raw(bool);
    impl Drop for Raw {
        fn drop(&mut self) {
            RAW.with(|r| r.set(self.0));
        }
    }
    let _raw = Raw(RAW.with(|r| r.replace(!layout.lz4)));
    let max = layout.max;
    let aim = max as f64 * (1.0 + FILL) / 2.0;
    let mut out = Vec::new();
    if n == 0 {
        return out;
    }
    // The number of items from `start` whose estimate reaches `want` (at
    // least one, at most all).
    let count_for = |start: usize, want: f64| {
        let base = upto(start);
        let (mut lo, mut hi) = (start + 1, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if (upto(mid) - base) as f64 >= want {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo - start
    };
    // Encoded bytes per unit of the estimate: from a sample, then from the
    // last chunk.
    let sample = n.min(256);
    let mut rate = encode(0..sample).len().max(1) as f64 / (upto(sample) - upto(0)).max(1) as f64;
    let mut start = 0;
    while start < n {
        let rest = n - start;
        let base = upto(start);
        let weight = |cnt: usize| (upto(start + cnt) - base) as f64;
        // The count whose encoding should reach `aim`, from a try (count,
        // bytes): on the line through another try when there is one (the
        // bytes grow slower than the items, as chunk dictionaries fill),
        // else in proportion.
        let next = |(c, len): (usize, f64), other: Option<(usize, f64)>| {
            let prop = weight(c) * aim / len;
            let want = match other {
                Some((oc, olen)) if oc != c && (olen - len).abs() >= 1.0 => weight(c) + (aim - len) * (weight(oc) - weight(c)) / (olen - len),
                _ => prop,
            };
            count_for(start, if want.is_finite() { want } else { prop })
        };
        let mut cnt = count_for(start, aim / rate);
        // The largest count known to fit (with its encoding), the smallest
        // known not to, and the last try below and above `max`.
        let mut fit: Option<(usize, Vec<u8>)> = None;
        let mut too_big = usize::MAX;
        let (mut below, mut above): (Option<(usize, f64)>, Option<(usize, f64)>) = (None, None);
        for _ in 0..TRIES {
            let v = encode(start..start + cnt);
            let len = v.len().max(1) as f64;
            if v.len() > max && cnt > 1 {
                too_big = cnt;
                let lower = fit.as_ref().map_or(1, |(c, _)| c + 1);
                if lower >= cnt {
                    break;
                }
                let c = next((cnt, len), below);
                above = Some((cnt, len));
                cnt = c.clamp(lower, cnt - 1);
                continue;
            }
            fit = Some((cnt, v));
            if cnt == rest || len >= max as f64 * FILL {
                break;
            }
            let c = next((cnt, len), above.or(below));
            below = Some((cnt, len));
            let c = c.max(cnt + 1).min(rest).min(too_big.saturating_sub(1));
            if c <= cnt {
                break;
            }
            cnt = c;
        }
        let (c, v) = match fit {
            Some(f) => f,
            None => {
                // Every try was too big: halve until it fits.
                let mut c = cnt;
                loop {
                    let v = encode(start..start + c);
                    if v.len() <= max || c == 1 {
                        break (c, v);
                    }
                    c /= 2;
                }
            }
        };
        rate = v.len().max(1) as f64 / weight(c).max(1.0);
        out.push((start..start + c, v));
        start += c;
    }
    out
}

// ---------------------------------------------------------------------------
// Id index buckets: the cells of ids `bucket << ID_BUCKET_BITS ..`, as
// (low bits, cell) entries sorted by id. Each entry: varint (low bits delta
// << 2 | t) where t = 0: same cell as the previous entry, 1: a step at the
// same level, 2: a level byte and a step (see `cell_step`).

pub const ID_BUCKET_BITS: u32 = 9;

fn spread32(v: u32) -> u64 {
    let mut x = v as u64;
    x = (x | x << 16) & 0x0000_ffff_0000_ffff;
    x = (x | x << 8) & 0x00ff_00ff_00ff_00ff;
    x = (x | x << 4) & 0x0f0f_0f0f_0f0f_0f0f;
    x = (x | x << 2) & 0x3333_3333_3333_3333;
    (x | x << 1) & 0x5555_5555_5555_5555
}

fn compact32(mut x: u64) -> u32 {
    x &= 0x5555_5555_5555_5555;
    x = (x | x >> 1) & 0x3333_3333_3333_3333;
    x = (x | x >> 2) & 0x0f0f_0f0f_0f0f_0f0f;
    x = (x | x >> 4) & 0x00ff_00ff_00ff_00ff;
    x = (x | x >> 8) & 0x0000_ffff_0000_ffff;
    (x | x >> 16) as u32
}

/// Offset between two cell codes: the zigzag-coded tile deltas in y and x,
/// interleaved, so that nearby cells give small numbers.
fn cell_step(from: u32, to: u32) -> u64 {
    let (fy, fx) = unmorton(from);
    let (ty, tx) = unmorton(to);
    let zz = |d: i64| ((d << 1) ^ (d >> 63)) as u32;
    spread32(zz(ty as i64 - fy as i64)) << 1 | spread32(zz(tx as i64 - fx as i64))
}

fn apply_step(from: u32, step: u64) -> Result<u32> {
    let (fy, fx) = unmorton(from);
    let unzz = |z: u32| ((z >> 1) as i64) ^ -((z & 1) as i64);
    let y = fy as i64 + unzz(compact32(step >> 1));
    let x = fx as i64 + unzz(compact32(step));
    if !(0..=0xffff).contains(&y) || !(0..=0xffff).contains(&x) {
        bail!("corrupt cell step");
    }
    Ok(morton(y as u32, x as u32))
}

pub fn encode_id_bucket(entries: &[(u16, Cell)]) -> Vec<u8> {
    let mut w = Writer::new();
    let (mut plo, mut prev) = (0u16, Cell::tile(0));
    for &(lo, cell) in entries {
        let t = if cell == prev { 0 } else if cell.level == prev.level { 1 } else { 2 };
        w.varint(((lo - plo) as u64) << 2 | t);
        if t == 2 {
            w.buf.push(cell.level);
        }
        if t != 0 {
            w.varint(cell_step(prev.code, cell.code));
        }
        (plo, prev) = (lo, cell);
    }
    w.buf
}

/// The cells of some entries of an id bucket: `wanted` holds low bits in
/// ascending order, and `found` gets the place in `wanted` and the cell of
/// each one the bucket holds. The same cells as `decode_id_bucket`, with
/// the tile coordinates kept apart between the entries and put together
/// only for those found, and the reading stopped after the last one
/// wanted: a lookup of the members of long routes wants about three ids of
/// a bucket of 512.
pub fn pick_id_bucket(value: &[u8], wanted: &[u16], mut found: impl FnMut(usize, Cell)) -> Result<()> {
    let mut r = Reader::new(value);
    let unzz = |z: u32| ((z >> 1) as i64) ^ -((z & 1) as i64);
    // from the cell the entries start at, as in `decode_id_bucket`
    let start = Cell::tile(0);
    let (mut plo, mut level) = (0u64, start.level);
    let (y0, x0) = unmorton(start.code);
    let (mut y, mut x) = (y0 as i64, x0 as i64);
    let mut j = 0;
    while j < wanted.len() && !r.at_end() {
        let h = r.varint()?;
        plo += h >> 2;
        match h & 3 {
            0 => {}
            t @ (1 | 2) => {
                if t == 2 {
                    level = r.byte()?;
                }
                let step = r.varint()?;
                y += unzz(compact32(step >> 1));
                x += unzz(compact32(step));
                if !(0..=0xffff).contains(&y) || !(0..=0xffff).contains(&x) {
                    bail!("corrupt cell step");
                }
            }
            _ => bail!("corrupt id bucket"),
        }
        if plo >= 1 << ID_BUCKET_BITS {
            bail!("corrupt id bucket");
        }
        while j < wanted.len() && (wanted[j] as u64) < plo {
            j += 1;
        }
        if j < wanted.len() && wanted[j] as u64 == plo {
            found(j, Cell { level, code: morton(y as u32, x as u32) });
            j += 1;
        }
    }
    Ok(())
}

pub fn decode_id_bucket(value: &[u8]) -> Result<Vec<(u16, Cell)>> {
    let mut r = Reader::new(value);
    let mut out = Vec::with_capacity(value.len());
    let (mut plo, mut prev) = (0u64, Cell::tile(0));
    while !r.at_end() {
        let h = r.varint()?;
        plo += h >> 2;
        match h & 3 {
            0 => {}
            1 => prev.code = apply_step(prev.code, r.varint()?)?,
            2 => {
                prev.level = r.byte()?;
                prev.code = apply_step(prev.code, r.varint()?)?;
            }
            _ => bail!("corrupt id bucket"),
        }
        if plo >= 1 << ID_BUCKET_BITS {
            bail!("corrupt id bucket");
        }
        out.push((plo as u16, prev));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tag index entries: the ids of one (key, value) in a range of cells,
// starting at the cell of the entry key. Per cell: varint cell delta, varint
// count, the first id as zigzag delta to the previous cell's first id, then
// id deltas.

pub fn encode_tag_entry(base: Cell, groups: &[(Cell, Vec<Id>)]) -> Vec<u8> {
    let mut w = Writer::new();
    let mut pc = cell_value(base);
    let mut pfirst = 0u64;
    for (cell, ids) in groups {
        let v = cell_value(*cell);
        w.varint(v - pc);
        pc = v;
        w.varint(ids.len() as u64);
        let mut prev = 0;
        for (i, &id) in ids.iter().enumerate() {
            if i == 0 {
                w.zigzag(id.wrapping_sub(pfirst) as i64);
                pfirst = id;
            } else {
                w.varint(id - prev);
            }
            prev = id;
        }
    }
    w.buf
}

pub fn decode_tag_entry(base: Cell, value: &[u8]) -> Result<Vec<(Cell, Vec<Id>)>> {
    let mut r = Reader::new(value);
    let mut out = Vec::new();
    let mut pc = cell_value(base);
    let mut pfirst = 0u64;
    while !r.at_end() {
        pc = pc.wrapping_add(r.varint()?);
        let n = r.count()?;
        let mut ids = Vec::with_capacity(n);
        let mut prev = 0u64;
        for i in 0..n {
            let id = if i == 0 {
                pfirst = pfirst.wrapping_add(r.zigzag()? as u64);
                pfirst
            } else {
                prev.wrapping_add(r.varint()?)
            };
            ids.push(id);
            prev = id;
        }
        out.push((cell_from_value(pc), ids));
    }
    Ok(out)
}

/// The groups of a tag index entry in turn, as `decode_tag_entry` gives
/// them, without building the list: `f(cell, ids)` gets the ids of the
/// cells that pass `want` (the ids of the others are stepped over) and
/// returns false to stop. Returns false if `f` stopped.
pub fn visit_tag_entry(base: Cell, value: &[u8], mut want: impl FnMut(Cell) -> bool, mut f: impl FnMut(Cell, &[Id]) -> Result<bool>) -> Result<bool> {
    let mut r = Reader::new(value);
    let mut pc = cell_value(base);
    let mut pfirst = 0u64;
    let mut ids: Vec<Id> = Vec::new();
    while !r.at_end() {
        pc = pc.wrapping_add(r.varint()?);
        let n = r.count()?;
        let cell = cell_from_value(pc);
        if n == 0 {
            if want(cell) && !f(cell, &[])? {
                return Ok(false);
            }
            continue;
        }
        pfirst = pfirst.wrapping_add(r.zigzag()? as u64);
        if !want(cell) {
            r.skip_varints(n - 1)?;
            continue;
        }
        ids.clear();
        ids.reserve(n);
        ids.push(pfirst);
        let mut prev = pfirst;
        for _ in 1..n {
            prev = prev.wrapping_add(r.varint()?);
            ids.push(prev);
        }
        if !f(cell, &ids)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Encoded size of `encode_tag_entry` for one more group, for packing.
pub fn tag_group_size(ids: &[Id]) -> usize {
    let mut s = 6 + varint_len(ids.len() as u64) + 5;
    for w in ids.windows(2) {
        s += varint_len(w[1] - w[0]);
    }
    s
}

fn varint_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

// ---------------------------------------------------------------------------
// Relation member buckets: (member id low byte, relation id) pairs of the
// member ids `bucket << 8 ..`, sorted; varint low byte delta, zigzag
// relation id delta.

pub fn encode_member_bucket(entries: &[(u8, Id)]) -> Vec<u8> {
    let mut w = Writer::new();
    let (mut plo, mut prel) = (0u8, 0u64);
    for &(lo, rel) in entries {
        w.varint((lo - plo) as u64);
        w.zigzag(rel.wrapping_sub(prel) as i64);
        (plo, prel) = (lo, rel);
    }
    w.buf
}

pub fn decode_member_bucket(value: &[u8]) -> Result<Vec<(u8, Id)>> {
    let mut r = Reader::new(value);
    let mut out = Vec::new();
    let (mut plo, mut prel) = (0u64, 0u64);
    while !r.at_end() {
        plo += r.varint()?;
        prel = prel.wrapping_add(r.zigzag()? as u64);
        if plo > 255 {
            bail!("corrupt member bucket");
        }
        out.push((plo as u8, prel));
    }
    Ok(out)
}

/// Morton code helper re-exported for tests.
pub fn tile_code(cy: u32, cx: u32) -> u32 {
    morton(cy, cx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::anchor_cell;

    #[test]
    fn node_positions_match_decode_nodes() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut nodes: Vec<Node> = (0..3000)
            .map(|_| {
                let tile = rnd() % 7;
                let pos = Pt { y: (1000 + tile as u32) << 16 | (rnd() as u32 & 0xffff), x: (2000 + (tile as u32 * 3) % 5) << 16 | (rnd() as u32 & 0xffff) };
                Node { expires: crate::model::NOW, id: rnd() % 20_000, pos, tags: if rnd() % 5 == 0 { Tags::from_pairs([("k", "v")]) } else { Tags::new() } }
            })
            .collect();
        nodes.sort_by_key(|n| n.id);
        nodes.dedup_by_key(|n| n.id);
        nodes.sort_by_key(|n| (n.cell(), n.id));
        let enc = encode_nodes(&nodes.iter().collect::<Vec<_>>());
        for step in [1usize, 2, 3, 17, 400, 5000] {
            for off in [0u64, 1, 7] {
                let mut ids: Vec<Id> = (0..20_000u64).filter(|i| (i + off) % step as u64 == 0).collect();
                ids.push(1 << 40);
                let want: Vec<(Id, Pt)> = decode_nodes(&enc, Pick::Ids(&ids), false).unwrap().into_iter().map(|n| (n.id, n.pos)).collect();
                let all: Vec<(Id, Pt)> = nodes.iter().filter(|n| ids.binary_search(&n.id).is_ok()).map(|n| (n.id, n.pos)).collect();
                assert_eq!(want, all, "step {step} off {off}");
                assert_eq!(decode_node_positions(&enc, &ids).unwrap(), all, "step {step} off {off}");
            }
        }
        assert!(decode_node_positions(&enc, &[]).unwrap().is_empty());
    }

    /// A damaged compressed chunk is an error or some payload, never a
    /// panic: cut at every length, single bytes changed, a wrong size in
    /// front. A fuzz test (AGENTS.md): run it on its own with
    /// `cargo test --release -- --ignored damaged_chunks_do_not_panic`.
    #[test]
    #[ignore]
    fn damaged_chunks_do_not_panic() {
        let mut r = Rnd(0x5eed_1234_abcd_ef01);
        let nodes: Vec<Node> = (0..3000u64).map(|i| Node { expires: crate::model::NOW, id: i * 3 + 1, pos: Pt { y: 0x6000_0000 + r.n(1 << 16) as u32, x: 0x7000_0000 + r.n(1 << 16) as u32 }, tags: some_tags(&mut r) }).collect();
        let mut sorted: Vec<&Node> = nodes.iter().collect();
        sorted.sort_by_key(|n| (n.cell(), n.id));
        let enc = encode_nodes(&sorted);
        assert_eq!(enc[0], 1, "the chunk is compressed");
        let whole = payload(&enc).unwrap().into_owned();
        for cut in 0..enc.len() {
            if let Ok(p) = payload(&enc[..cut]) {
                assert!(p.len() <= whole.len());
            }
        }
        for _ in 0..20_000 {
            let mut bad = enc.clone();
            for _ in 0..1 + r.n(3) {
                let at = 1 + r.n(bad.len() as u64 - 1) as usize;
                bad[at] = r.n(256) as u8;
            }
            if r.n(4) == 0 {
                bad.truncate(1 + r.n(bad.len() as u64) as usize);
            }
            // the size in front (4 bytes) stays small: it is what is allocated
            if u32::from_le_bytes([bad.get(1).copied().unwrap_or(0), bad.get(2).copied().unwrap_or(0), bad.get(3).copied().unwrap_or(0), bad.get(4).copied().unwrap_or(0)]) > 1 << 24 {
                continue;
            }
            if let Ok(p) = payload(&bad) {
                let _ = decode_nodes(&p_as_raw(&p), Pick::All, true);
                let _ = decode_nodes(&p_as_raw(&p), Pick::Ids(&[1, 4501, 8998]), true);
            }
        }
        fn p_as_raw(p: &[u8]) -> Vec<u8> {
            let mut v = vec![0u8];
            v.extend_from_slice(p);
            v
        }
    }

    #[test]
    fn nodes_roundtrip() {
        let p = Pt::from_ll(51.0125, 7.0125);
        let q = Pt::from_ll(-33.5, 151.2);
        let mut nodes = vec![
            Node { id: 5, pos: p, tags: Tags::from_pairs([("a", "b")]), expires: NOW },
            Node { id: 9, pos: Pt { y: p.y + 3, x: p.x + 7 }, tags: Tags::new(), expires: NOW },
            Node { id: 2, pos: q, tags: Tags::from_pairs([("a", "c"), ("x", "b")]), expires: NOW },
        ];
        nodes.sort_by_key(|n| (n.cell(), n.id));
        let refs: Vec<&Node> = nodes.iter().collect();
        let enc = encode_nodes(&refs);
        assert_eq!(decode_nodes(&enc, Pick::All, true).unwrap(), nodes);
        let one = decode_nodes(&enc, Pick::Ids(&[9]), true).unwrap();
        assert_eq!(one, vec![nodes.iter().find(|n| n.id == 9).unwrap().clone()]);
        let c = nodes[0].cell();
        let r = [CodeRange { level: c.level, lo: c.code, hi: c.code }];
        assert!(decode_nodes(&enc, Pick::Cells(&r), true).unwrap().iter().all(|n| n.cell() == c));
    }

    #[test]
    fn ways_and_relations_roundtrip() {
        let mut bbox = Rect::point(Pt::from_ll(51.0, 7.0));
        bbox.extend(Pt::from_ll(51.01, 7.02));
        let way = Way { id: 77, nodes: vec![5, 3, 1_000_000_000_000], tags: Tags::from_pairs([("highway".to_string(), "x".repeat(600))]), bbox, idx: 0x8000_0001, missing: true, expires: NOW };
        let empty = Way { id: 78, nodes: vec![1], tags: Tags::new(), bbox: Rect::EMPTY, idx: 0xfe, missing: true, expires: NOW };
        let enc = encode_ways(&[&way, &empty]);
        assert_eq!(decode_ways(&enc, Pick::All, true).unwrap(), vec![way.clone(), empty.clone()]);
        assert_eq!(decode_ways(&enc, Pick::Ids(&[78]), true).unwrap(), vec![empty]);
        let rel = Relation {
            id: 3,
            members: vec![
                Member { mtype: ElemType::Way, id: 77, role: "outer".into() },
                Member { mtype: ElemType::Node, id: 5, role: "".into() },
                Member { mtype: ElemType::Relation, id: 2, role: "outer".into() },
            ],
            tags: Tags::new(),
            bbox,
            idx: 7,
            spatial: true,
            expires: NOW,
        };
        assert_eq!(anchor_cell(&bbox), rel.cell());
        let enc = encode_relations(&[&rel]);
        assert_eq!(decode_relations(&enc, Pick::All, true).unwrap(), vec![rel]);
    }

    #[test]
    fn meta_keys_where_matches_decode_meta() {
        // two cells, timestamps and uids going up and down (deltas below 0)
        let m: Vec<MetaRec> = (0..300u64)
            .map(|i| MetaRec {
                cell: Cell::tile(if i < 170 { 77 } else { 78 }),
                id: 10 + 3 * i,
                meta: Meta { version: (i % 5) as u32 + 1, timestamp: 1_600_000_000 + ((i * 7919) % 1000) as i64, changeset: 500 + (i * 31) % 97, uid: ((i * 13) % 11) as u32 },
            })
            .collect();
        let refs: Vec<&MetaRec> = m.iter().collect();
        let enc = encode_meta(&refs);
        let ids: Vec<Id> = m.iter().map(|r| r.id).filter(|id| id % 2 == 0).collect();
        let cells = [CodeRange { level: 16, lo: 78, hi: 78 }];
        for pick in [Pick::All, Pick::Ids(&ids), Pick::Cells(&cells)] {
            let all = decode_meta(&enc, pick).unwrap();
            for (uids, t) in [(false, 1_600_000_500i64), (true, 1_600_000_200), (true, i64::MIN)] {
                let keep = |time: i64, uid: u32| time >= t && (!uids || uid % 3 == 1);
                let want: Vec<(Cell, Id)> = all.iter().filter(|r| keep(r.meta.timestamp, r.meta.uid)).map(|r| (r.cell, r.id)).collect();
                assert_eq!(decode_meta_keys_where(&enc, pick, uids, keep).unwrap(), want);
            }
        }
    }

    #[test]
    fn meta_and_indexes_roundtrip() {
        let c = Cell::tile(12345);
        let m = vec![
            MetaRec { cell: c, id: 1, meta: Meta { version: 3, timestamp: 1_700_000_000, changeset: 99, uid: 7 } },
            MetaRec { cell: c, id: 4, meta: Meta::default() },
        ];
        let refs: Vec<&MetaRec> = m.iter().collect();
        assert_eq!(decode_meta(&encode_meta(&refs), Pick::All).unwrap(), m);
        let b = vec![(0u16, Cell::tile(5)), (1, Cell::tile(5)), (2, Cell::tile(0xffff_ffff)), (3, Cell { level: 3, code: 0 }), (511, Cell::NONE)];
        assert_eq!(decode_id_bucket(&encode_id_bucket(&b)).unwrap(), b);
        let g = vec![(Cell::tile(9), vec![4, 7, 100]), (Cell::tile(11), vec![2]), (Cell::NONE, vec![1 << 40])];
        assert_eq!(decode_tag_entry(Cell::tile(8), &encode_tag_entry(Cell::tile(8), &g)).unwrap(), g);
        // visit_tag_entry: the same groups, for every choice of cells and stop
        let g = vec![(Cell::tile(9), vec![4, 7, 100]), (Cell::tile(10), vec![]), (Cell::tile(11), vec![2]), (Cell::tile(500), vec![50, 51, 1 << 33]), (Cell::NONE, vec![1 << 40])];
        let enc = encode_tag_entry(Cell::tile(8), &g);
        assert_eq!(decode_tag_entry(Cell::tile(8), &enc).unwrap(), g);
        for mask in 0u32..32 {
            for stop in 0..=g.len() {
                let wanted: Vec<&(Cell, Vec<Id>)> = g.iter().enumerate().filter(|(i, _)| mask >> i & 1 == 1).map(|(_, x)| x).collect();
                let mut seen: Vec<(Cell, Vec<Id>)> = Vec::new();
                let done = visit_tag_entry(Cell::tile(8), &enc, |c| wanted.iter().any(|w| w.0 == c), |c, ids| {
                    seen.push((c, ids.to_vec()));
                    Ok(seen.len() != stop)
                })
                .unwrap();
                let expect: Vec<(Cell, Vec<Id>)> = wanted.iter().take(if stop == 0 { usize::MAX } else { stop }).map(|x| (*x).clone()).collect();
                assert_eq!(seen, expect, "mask {mask} stop {stop}");
                assert_eq!(done, stop == 0 || wanted.len() < stop, "mask {mask} stop {stop}");
            }
        }
        let mb = vec![(0u8, 9u64), (0, 12), (200, 3)];
        assert_eq!(decode_member_bucket(&encode_member_bucket(&mb)).unwrap(), mb);
    }

    /// rv-scan: `decode_meta` picks the first and the last element of a
    /// chunk, both, and those of a chunk of one element; cells change
    /// between them; a cut chunk is an error whatever is picked.
    #[test]
    fn rv_decode_meta_ends() {
        for n in [1usize, 2, 3, 7, 1000, 4097] {
            let mut recs: Vec<MetaRec> = Vec::new();
            for i in 0..n {
                let cell = Cell::tile(1000 + (i / 3) as u32);
                let meta = Meta { version: 1 + i as u32, timestamp: 1_500_000_000 - (i as i64) * 7_919, changeset: (i as u64) << 33, uid: u32::MAX - i as u32 };
                recs.push(MetaRec { cell, id: (1u64 << 40) + (i as u64) * 3, meta });
            }
            let refs: Vec<&MetaRec> = recs.iter().collect();
            let enc = encode_meta(&refs);
            let (first, last) = (recs[0].id, recs[n - 1].id);
            for want in [vec![first], vec![last], vec![first, last], vec![first - 1, last + 1], vec![]] {
                let mut w = want.clone();
                w.dedup();
                let got = decode_meta(&enc, Pick::Ids(&w)).unwrap();
                let exp: Vec<MetaRec> = recs.iter().filter(|m| w.contains(&m.id)).cloned().collect();
                assert_eq!(got, exp, "n {n} want {w:?}");
            }
            let c = recs[n - 1].cell;
            let ranges = [CodeRange { level: c.level, lo: c.code, hi: c.code }];
            assert_eq!(decode_meta(&enc, Pick::Cells(&ranges)).unwrap(), recs.iter().filter(|m| m.cell == c).cloned().collect::<Vec<_>>());
            for cut in [1, 2, 5] {
                if enc.len() > cut + 1 && enc[0] == 0 {
                    assert!(decode_meta(&enc[..enc.len() - cut], Pick::Ids(&[last])).is_err(), "n {n} cut {cut}");
                }
            }
        }
    }

    /// `decode_meta` gives the records that were encoded, for every kind
    /// of pick: all, ids present, absent and in part, cells in ranges.
    #[test]
    fn decode_meta_picks() {
        let mut r = Rnd(0x1234_5678_9abc_def1);
        for round in 0..300 {
            let n = 1 + r.n(if round % 10 == 0 { 3000 } else { 60 }) as usize;
            let mut recs: Vec<MetaRec> = Vec::new();
            let mut cell = Cell::tile(r.n(1 << 20) as u32);
            let mut id = r.n(1 << 34);
            for _ in 0..n {
                if r.n(6) == 0 {
                    cell = Cell::tile(cell.code + 1 + r.n(5) as u32);
                    id = r.n(1 << 34);
                }
                id += 1 + r.skewed(0, 12);
                let meta = Meta { version: 1 + r.skewed(0, 10) as u32, timestamp: 1_100_000_000 + r.n(700_000_000) as i64, changeset: r.n(1 << 28), uid: r.n(1 << 24) as u32 };
                recs.push(MetaRec { cell, id, meta });
            }
            recs.sort_by_key(|m| (m.cell, m.id));
            recs.dedup_by_key(|m| (m.cell, m.id));
            let refs: Vec<&MetaRec> = recs.iter().collect();
            let enc = encode_meta(&refs);
            assert_eq!(decode_meta(&enc, Pick::All).unwrap(), recs);
            for density in [1u64, 2, 5, 50] {
                let mut ids: Vec<Id> = recs.iter().filter(|_| r.n(density) == 0).map(|m| m.id).collect();
                // ids that are not in the chunk
                for _ in 0..r.n(4) {
                    ids.push(r.n(1 << 35));
                }
                ids.sort_unstable();
                ids.dedup();
                let want: Vec<MetaRec> = recs.iter().filter(|m| ids.binary_search(&m.id).is_ok()).cloned().collect();
                assert_eq!(decode_meta(&enc, Pick::Ids(&ids)).unwrap(), want, "round {round} density {density}");
            }
            let c = recs[r.n(recs.len() as u64) as usize].cell;
            let ranges = [CodeRange { level: c.level, lo: c.code, hi: c.code }];
            let want: Vec<MetaRec> = recs.iter().filter(|m| m.cell == c).cloned().collect();
            assert_eq!(decode_meta(&enc, Pick::Cells(&ranges)).unwrap(), want, "round {round} cells");
            // a cut chunk is an error, not a short answer
            assert!(decode_meta(&enc[..enc.len() - 1], Pick::All).is_err());
        }
    }

    /// `pick_id_bucket` finds the cells `decode_id_bucket` gives, for any
    /// wanted entries: buckets of cells at random levels and steps, with
    /// runs of one cell, and wanted low bits present, absent and past the
    /// last entry.
    #[test]
    fn pick_id_bucket_matches_decode() {
        let mut r = Rnd(0x2545_f491_4f6c_dd1d);
        for _ in 0..2000 {
            let mut entries: Vec<(u16, Cell)> = Vec::new();
            let mut lo = r.n(4) as u16;
            let mut cell = Cell::tile(r.n(1 << 32) as u32);
            while lo < 512 {
                if r.n(3) > 0 {
                    let level = if r.n(4) == 0 || cell.level > 16 { r.n(17) as u8 } else { cell.level };
                    let code = if level == 0 { 0 } else { ((r.n(1 << 32) as u32) >> (32 - 2 * level as u32)) << (32 - 2 * level as u32) };
                    cell = if r.n(50) == 0 { Cell::NONE } else { Cell { level, code } };
                }
                entries.push((lo, cell));
                let gap = if r.n(2) == 0 { 2 } else { 40 };
                lo += 1 + r.n(gap) as u16;
            }
            let enc = encode_id_bucket(&entries);
            let all = decode_id_bucket(&enc).unwrap();
            assert_eq!(all, entries);
            let k = r.n(12);
            let mut wanted: Vec<u16> = (0..k).map(|_| r.n(520) as u16).collect();
            wanted.sort_unstable();
            wanted.dedup();
            let mut got = Vec::new();
            pick_id_bucket(&enc, &wanted, |j, c| got.push((wanted[j], c))).unwrap();
            let expect: Vec<(u16, Cell)> = wanted.iter().filter_map(|w| all.binary_search_by_key(w, |e| e.0).ok().map(|p| (*w, all[p].1))).collect();
            assert_eq!(got, expect);
        }
    }

    /// xorshift numbers.
    struct Rnd(u64);

    impl Rnd {
        /// A number below `n`.
        fn n(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) % n.max(1)
        }

        /// A number below 2^(`lo` + a number below `spread`).
        fn skewed(&mut self, lo: u64, spread: u64) -> u64 {
            let b = self.n(spread);
            self.n(1 << (lo + b))
        }

        /// A length below `small`, one time in `rare` below `big`.
        fn len(&mut self, rare: u64, big: u64, small: u64) -> u64 {
            let m = if self.n(rare) == 0 { big } else { small };
            self.n(m)
        }
    }

    /// `skip_varints` ends where decoding as many varints ends: values of
    /// every length, counts across word borders and up to the end.
    #[test]
    fn skip_varints_as_decoding() {
        let mut r = Rnd(0x9e37_79b9_7f4a_7c15);
        for case in 0..300 {
            let n = 1 + r.n(60) as usize;
            let vals: Vec<u64> = (0..n).map(|_| if r.n(64) == 0 { u64::MAX } else { r.n(u64::MAX) >> r.n(64) }).collect();
            let mut w = Writer::new();
            for v in &vals {
                w.varint(*v);
            }
            for k in 0..=n {
                let mut r = Reader::new(&w.buf);
                r.skip_varints(k).unwrap();
                let rest: Vec<u64> = (k..n).map(|_| r.varint().unwrap()).collect();
                assert_eq!(rest, vals[k..], "case {case} skip {k}");
                assert!(r.at_end());
            }
            assert!(Reader::new(&w.buf).skip_varints(n + 1).is_err(), "case {case}");
        }
    }

    /// `fast_varint`, `sum_varints` and `sum_zigzags` give what decoding
    /// one varint at a time gives and end at the same place: runs of
    /// one-byte values (the word paths) mixed with values of every length,
    /// up to the end of the buffer.
    #[test]
    fn varint_sums_as_decoding() {
        let mut r = Rnd(0x0bad_cafe_1234_5678);
        for case in 0..500 {
            let n = 1 + r.n(80) as usize;
            let small = r.n(4);
            let vals: Vec<u64> = (0..n).map(|_| if r.n(4) <= small { r.n(128) } else if r.n(64) == 0 { u64::MAX } else { r.n(u64::MAX) >> r.n(64) }).collect();
            let mut w = Writer::new();
            for v in &vals {
                w.varint(*v);
            }
            let mut f = Reader::new(&w.buf);
            for (i, v) in vals.iter().enumerate() {
                assert_eq!(f.fast_varint().unwrap(), *v, "case {case} value {i}");
            }
            assert!(f.at_end() && f.fast_varint().is_err());
            for k in 0..=n {
                let mut a = Reader::new(&w.buf);
                let sum = a.sum_varints(k).unwrap();
                assert_eq!(sum, vals[..k].iter().fold(0u64, |s, v| s.wrapping_add(*v)), "case {case} sum {k}");
                let mut b = Reader::new(&w.buf);
                let zsum = b.sum_zigzags(k).unwrap();
                let zz = |v: u64| ((v >> 1) as i64) ^ -((v & 1) as i64);
                assert_eq!(zsum, vals[..k].iter().fold(0i64, |s, v| s.wrapping_add(zz(*v))), "case {case} zigzag sum {k}");
                let mut c = Reader::new(&w.buf);
                c.skip_varints(k).unwrap();
                assert_eq!((a.pos, b.pos), (c.pos, c.pos), "case {case} end {k}");
            }
            assert!(Reader::new(&w.buf).sum_varints(n + 1).is_err() && Reader::new(&w.buf).sum_zigzags(n + 1).is_err());
        }
    }

    /// Picking ids (present, absent, the first and the last element) from
    /// node, way and relation chunks, with and without tags, gives the
    /// picked elements of decoding all of them.
    #[test]
    fn picks_as_decoding_all() {
        let mut r = Rnd(0x7777_1234_dead_beef);
        for round in 0..200 {
            let n = 1 + r.n(if round % 10 == 0 { 2000 } else { 40 }) as usize;
            let mut cell = r.n(1 << 20) as u32;
            let mut id = 1 + r.n(1 << 34);
            let mut keys: Vec<(Cell, Id)> = Vec::new();
            for _ in 0..n {
                if r.n(8) == 0 {
                    cell += 1 + r.n(3) as u32;
                    id = 1 + r.n(1 << 34);
                }
                id += 1 + r.skewed(0, 14);
                keys.push((Cell::tile(cell), id));
            }
            keys.sort_unstable();
            keys.dedup_by_key(|k| k.1);
            keys.sort_unstable();
            let pos = |c: Cell, r: &mut Rnd| {
                let (ty, tx) = unmorton(c.code);
                Pt { y: ty << 16 | r.n(1 << 16) as u32, x: tx << 16 | r.n(1 << 16) as u32 }
            };
            let mut nodes: Vec<Node> = keys.iter().map(|&(c, id)| Node { id, pos: pos(c, &mut r), tags: some_tags(&mut r), expires: NOW }).collect();
            let mut ways: Vec<Way> = keys
                .iter()
                .map(|&(c, id)| {
                    let (a, b) = (pos(c, &mut r), pos(c, &mut r));
                    let mut bbox = Rect::point(a);
                    bbox.extend(b);
                    let len = r.len(20, 300, 12) as usize;
                    let base = r.n(1 << 36);
                    Way { id, nodes: (0..len).map(|_| base + r.skewed(0, 20)).collect(), tags: some_tags(&mut r), bbox, idx: r.n(1 << 20) as u32, missing: r.n(9) == 0, expires: NOW }
                })
                .collect();
            let roles = ["outer", "inner", "", "stop"];
            let mut rels: Vec<Relation> = keys
                .iter()
                .map(|&(c, id)| {
                    let a = pos(c, &mut r);
                    let members = (0..r.len(20, 200, 6)).map(|_| Member { mtype: ElemType::from_code(r.n(3) as u8), id: r.n(1 << 34), role: roles[r.n(4) as usize].into() }).collect();
                    Relation { id, members, tags: some_tags(&mut r), bbox: Rect::point(a), idx: r.n(1 << 20) as u32, spatial: r.n(2) == 0, expires: NOW }
                })
                .collect();
            // in the order of a chunk (the cell of a way or relation is that
            // of its box)
            nodes.sort_by_key(|e| (e.cell(), e.id));
            ways.sort_by_key(|e| (e.cell(), e.id));
            rels.sort_by_key(|e| (e.cell(), e.id));
            let mut ids: Vec<Id> = keys.iter().filter(|_| r.n(1 + round % 7) == 0).map(|k| k.1).collect();
            for first_last in [&nodes.iter().map(|e| e.id).collect::<Vec<_>>(), &ways.iter().map(|e| e.id).collect(), &rels.iter().map(|e| e.id).collect()] {
                ids.push(first_last[0]);
                ids.push(first_last[first_last.len() - 1]);
            }
            ids.push(r.n(1 << 35));
            ids.sort_unstable();
            ids.dedup();
            let picked = |id: Id| ids.binary_search(&id).is_ok();
            let enc = encode_nodes(&nodes.iter().collect::<Vec<_>>());
            let encw = encode_ways(&ways.iter().collect::<Vec<_>>());
            let encr = encode_relations(&rels.iter().collect::<Vec<_>>());
            for with_tags in [false, true] {
                let strip = |t: &Tags| if with_tags { t.clone() } else { Tags::new() };
                let want: Vec<Node> = nodes.iter().filter(|e| picked(e.id)).map(|e| Node { tags: strip(&e.tags), ..e.clone() }).collect();
                assert_eq!(decode_nodes(&enc, Pick::Ids(&ids), with_tags).unwrap(), want, "round {round} nodes");
                let want: Vec<Way> = ways.iter().filter(|e| picked(e.id)).map(|e| Way { tags: strip(&e.tags), ..e.clone() }).collect();
                assert_eq!(decode_ways(&encw, Pick::Ids(&ids), with_tags).unwrap(), want, "round {round} ways");
                let want: Vec<Relation> = rels.iter().filter(|e| picked(e.id)).map(|e| Relation { tags: strip(&e.tags), ..e.clone() }).collect();
                assert_eq!(decode_relations(&encr, Pick::Ids(&ids), with_tags).unwrap(), want, "round {round} relations");
            }
            assert_eq!(decode_ways(&encw, Pick::All, true).unwrap(), ways, "round {round}");
            assert_eq!(decode_relations(&encr, Pick::All, true).unwrap(), rels, "round {round}");
        }
    }

    /// Tags from a small vocabulary, some of them none.
    fn some_tags(r: &mut Rnd) -> Tags {
        let keys = ["name", "highway", "boundary", "building", "x"];
        let vals = ["Zürich", "Bern", "residential", "administrative", "yes", "", "a long value that is not short at all"];
        Tags::from_pairs((0..r.n(4)).map(|_| (keys[r.n(5) as usize], vals[r.n(7) as usize])))
    }

    /// The `decode_*_where` functions give the elements of the plain
    /// decoding that pass `keep`, for every pick, and nothing where the
    /// chunk test fails.
    #[test]
    fn decoding_where_as_decoding_and_filtering() {
        let mut r = Rnd(0x2545_f491_4f6c_dd1d);
        let keeps: [&(dyn Fn(&Tags) -> bool + Sync); 6] = [
            &|_| true,
            &|_| false,
            &|t| crate::model::tag(t, "name") == Some("Zürich"),
            &|t| t.is_empty(),
            &|t| t.iter().any(|(k, v)| k.starts_with('b') && !v.is_empty()),
            &|t| t.iter().any(|(k, _)| k.starts_with('b')) && t.iter().any(|(k, _)| k.len() == 1) && crate::model::tag(t, "highway").is_some(),
        ];
        // tests of keys that the last two need
        let (kb, k1): (&(dyn Fn(&str) -> bool + Sync), &(dyn Fn(&str) -> bool + Sync)) = (&|k| k.starts_with('b'), &|k| k.len() == 1);
        let no_key: &(dyn Fn(&str) -> bool + Sync) = &|k| k == "no such key";
        for case in 0..40 {
            let n = 1 + r.n(400);
            let rect = |r: &mut Rnd| {
                if r.n(10) == 0 {
                    return Rect::EMPTY;
                }
                let (y, x) = (0x6000_0000 + r.n(1 << 24) as u32, 0x7000_0000 + r.n(1 << 24) as u32);
                Rect { y0: y, x0: x, y1: y + r.skewed(4, 20) as u32, x1: x + r.skewed(4, 20) as u32 }
            };
            let mut ways: Vec<Way> = (0..n)
                .map(|i| Way { expires: crate::model::NOW, id: i * 3 + r.n(3), nodes: (0..r.len(20, 2000, 30)).map(|_| r.n(1 << 40)).collect(), tags: some_tags(&mut r), bbox: rect(&mut r), idx: r.n(1 << 32) as u32, missing: r.n(5) == 0 })
                .collect();
            ways.sort_by_key(|w| (w.cell(), w.id));
            let roles = ["", "outer", "inner", "stop"];
            let types = [ElemType::Node, ElemType::Way, ElemType::Relation];
            let mut rels: Vec<Relation> = (0..n)
                .map(|i| Relation { expires: crate::model::NOW,
                    id: i * 2 + r.n(2),
                    members: (0..r.len(20, 1500, 12)).map(|_| Member { mtype: types[r.n(3) as usize], id: r.n(1 << 36), role: roles[r.n(4) as usize].into() }).collect(),
                    tags: some_tags(&mut r),
                    bbox: rect(&mut r),
                    idx: r.n(1 << 32) as u32,
                    spatial: r.n(2) == 0,
                })
                .collect();
            rels.sort_by_key(|r| (r.cell(), r.id));
            let mut areas: Vec<Area> = (0..n)
                .map(|i| {
                    let mut used: Vec<u32> = (0..r.n(40)).map(|_| r.n(1 << 32) as u32).collect();
                    used.sort_unstable();
                    used.dedup();
                    Area { id: i * 2 + r.n(2), tags: some_tags(&mut r), used, idx: r.n(1 << 32) as u32, bbox: rect(&mut r) }
                })
                .collect();
            areas.sort_by_key(|a| (a.cell(), a.id));
            let mut nodes: Vec<Node> = (0..n).map(|i| Node { expires: crate::model::NOW, id: i * 2 + r.n(2), pos: Pt { y: 0x6000_0000 + r.n(1 << 24) as u32, x: 0x7000_0000 + r.n(1 << 24) as u32 }, tags: some_tags(&mut r) }).collect();
            nodes.sort_by_key(|n| (n.cell(), n.id));
            let enc_w = encode_ways(&ways.iter().collect::<Vec<_>>());
            let enc_r = encode_relations(&rels.iter().collect::<Vec<_>>());
            let enc_a = encode_areas(&areas.iter().collect::<Vec<_>>());
            let enc_n = encode_nodes(&nodes.iter().collect::<Vec<_>>());
            let some = |ids: Vec<Id>, r: &mut Rnd| -> Vec<Id> {
                let mut v: Vec<Id> = ids.into_iter().filter(|_| r.n(4) == 0).collect();
                v.push(u64::MAX);
                v.sort_unstable();
                v
            };
            let (iw, ir) = (some(ways.iter().map(|w| w.id).collect(), &mut r), some(rels.iter().map(|r| r.id).collect(), &mut r));
            let (ia, inn) = (some(areas.iter().map(|a| a.id).collect(), &mut r), some(nodes.iter().map(|n| n.id).collect(), &mut r));
            let cell = ways[0].cell();
            let cells = [CodeRange { level: cell.level, lo: cell.code, hi: cell.code }];
            for (k, keep) in keeps.iter().enumerate() {
                // the third test needs the key "name"; a key no element has leaves nothing
                let keys: &[&str] = match k {
                    2 => &["name"],
                    5 => &["highway"],
                    _ => &[],
                };
                let key_tests: &[&(dyn Fn(&str) -> bool + Sync)] = match k {
                    4 => &[kb],
                    5 => &[kb, k1],
                    _ => &[],
                };
                let all = TagTest { chunk: &|_| true, keep: *keep, keys, key_tests, refs: None };
                let no_such = TagTest { chunk: &|_| true, keep: *keep, keys: &[], key_tests: &[no_key], refs: None };
                assert!(decode_ways_where(&enc_w, Pick::All, no_such).unwrap().is_empty() && decode_nodes_where(&enc_n, Pick::All, no_such).unwrap().is_empty() && decode_relations_where(&enc_r, Pick::All, no_such).unwrap().is_empty() && decode_areas_where(&enc_a, Pick::All, no_such).unwrap().is_empty());
                let none = TagTest { chunk: &|_| false, keep: *keep, keys: &[], key_tests: &[], refs: None };
                let absent = TagTest { chunk: &|_| true, keep: *keep, keys: &["no such key"], key_tests: &[], refs: None };
                assert!(decode_ways_where(&enc_w, Pick::All, absent).unwrap().is_empty() && decode_nodes_where(&enc_n, Pick::All, absent).unwrap().is_empty());
                let at = format!("case {case} keep {k}");
                for (pw, pr, pa, pn) in [(Pick::All, Pick::All, Pick::All, Pick::All), (Pick::Ids(&iw), Pick::Ids(&ir), Pick::Ids(&ia), Pick::Ids(&inn)), (Pick::Cells(&cells), Pick::Cells(&cells), Pick::Cells(&cells), Pick::Cells(&cells))] {
                    let mut w = decode_ways(&enc_w, pw, true).unwrap();
                    w.retain(|e| keep(&e.tags));
                    assert_eq!(decode_ways_where(&enc_w, pw, all).unwrap(), w, "{at}");
                    let mut r = decode_relations(&enc_r, pr, true).unwrap();
                    r.retain(|e| keep(&e.tags));
                    assert_eq!(decode_relations_where(&enc_r, pr, all).unwrap(), r, "{at}");
                    let mut a = decode_areas(&enc_a, pa).unwrap();
                    a.retain(|e| keep(&e.tags));
                    assert_eq!(decode_areas_where(&enc_a, pa, all).unwrap(), a, "{at}");
                    let mut nd = decode_nodes(&enc_n, pn, true).unwrap();
                    nd.retain(|e| keep(&e.tags));
                    assert_eq!(decode_nodes_where(&enc_n, pn, all).unwrap(), nd, "{at}");
                    assert!(decode_ways_where(&enc_w, pw, none).unwrap().is_empty());
                    assert!(decode_relations_where(&enc_r, pr, none).unwrap().is_empty());
                    assert!(decode_areas_where(&enc_a, pa, none).unwrap().is_empty());
                    assert!(decode_nodes_where(&enc_n, pn, none).unwrap().is_empty());
                }
            }
        }
    }

    /// A string test for the tests: a prefix.
    struct Prefix(&'static str);

    impl StrTest for Prefix {
        fn test(&self, s: &str) -> bool {
            s.starts_with(self.0)
        }
    }

    /// What a `RefTest` means on the tags of an element.
    fn ref_matches(t: &RefTest, tags: &Tags) -> bool {
        match *t {
            RefTest::Has(k) => tags.values(k).next().is_some(),
            RefTest::Lacks(k) => tags.values(k).next().is_none(),
            RefTest::Value { key, value, neg } => tags.values(key).any(|v| value.test(v)) != neg,
            RefTest::KeyValue { key, value } => tags.iter().any(|(k, v)| key.test(k) && value.test(v)),
        }
    }

    /// With `TagTest::refs`, the `decode_*_where` functions give the
    /// elements whose tags pass every test, also for keys with several
    /// values, negated tests on missing keys and elements without tags.
    #[test]
    fn decoding_where_on_references() {
        let mut r = Rnd(0x1234_5678_9abc_def1);
        let strs: Vec<String> = ["Zürich", "Bern", "residential", "yes", "", "name", "highway", "x"].iter().map(|s| s.to_string()).collect();
        let pre: [Prefix; 4] = [Prefix("b"), Prefix(""), Prefix("Z"), Prefix("re")];
        let keys = ["name", "highway", "boundary", "building", "x", "no such key"];
        for case in 0..300 {
            let n = 1 + r.n(300);
            let mut nodes: Vec<Node> = (0..n).map(|i| Node { expires: crate::model::NOW, id: i * 2 + r.n(2), pos: Pt { y: 0x6000_0000 + r.n(1 << 16) as u32, x: 0x7000_0000 + r.n(1 << 16) as u32 }, tags: some_tags(&mut r) }).collect();
            nodes.sort_by_key(|n| (n.cell(), n.id));
            let mut ways: Vec<Way> = (0..n).map(|i| Way { expires: crate::model::NOW, id: i * 3 + r.n(3), nodes: (0..r.len(2, 50, 5)).map(|_| r.n(1 << 40)).collect(), tags: some_tags(&mut r), bbox: Rect::EMPTY, idx: 0, missing: false }).collect();
            ways.sort_by_key(|w| (w.cell(), w.id));
            let enc_n = encode_nodes(&nodes.iter().collect::<Vec<_>>());
            let enc_w = encode_ways(&ways.iter().collect::<Vec<_>>());
            let tests: Vec<RefTest> = (0..r.n(5))
                .map(|_| {
                    let key = keys[r.n(keys.len() as u64) as usize];
                    let value: &dyn StrTest = if r.n(2) == 0 { &strs[r.n(strs.len() as u64) as usize] } else { &pre[r.n(4) as usize] };
                    match r.n(5) {
                        0 => RefTest::Has(key),
                        1 => RefTest::Lacks(key),
                        2 => RefTest::Value { key, value, neg: false },
                        3 => RefTest::Value { key, value, neg: true },
                        _ => RefTest::KeyValue { key: &pre[r.n(4) as usize], value },
                    }
                })
                .collect();
            let keep = |t: &Tags| tests.iter().all(|f| ref_matches(f, t));
            // key tests given: the key regexes are asked for every key up front
            let any: &(dyn Fn(&str) -> bool + Sync) = &|_| true;
            let lazy = TagTest { chunk: &|_| true, keep: &keep, keys: &[], key_tests: &[], refs: Some(&tests) };
            let eager = TagTest { key_tests: &[any], ..lazy };
            for test in [lazy, eager] {
                let mut want = decode_nodes(&enc_n, Pick::All, true).unwrap();
                want.retain(|e| keep(&e.tags));
                assert_eq!(decode_nodes_where(&enc_n, Pick::All, test).unwrap(), want, "case {case} nodes");
                let mut want = decode_ways(&enc_w, Pick::All, true).unwrap();
                want.retain(|e| keep(&e.tags));
                assert_eq!(decode_ways_where(&enc_w, Pick::All, test).unwrap(), want, "case {case} ways");
            }
        }
    }

    /// `decode_ways_using` gives the ways `decode_ways` gives that pass
    /// both tests.
    #[test]
    fn ways_using_as_decoding_and_filtering() {
        let mut r = Rnd(0x0dd0_1234_5678_9abc);
        for round in 0..200 {
            let mut ways: Vec<Way> = Vec::new();
            for id in 1..=1 + r.n(80) {
                let nodes: Vec<Id> = (0..r.len(8, 300, 12)).map(|_| 1 + r.n(400)).collect();
                let y0 = r.n(1 << 31) as u32;
                let x0 = r.n(1 << 31) as u32;
                let bbox = if r.n(10) == 0 { Rect::EMPTY } else { Rect { y0, x0, y1: y0 + r.skewed(4, 16) as u32, x1: x0 + r.skewed(4, 16) as u32 } };
                ways.push(Way { expires: crate::model::NOW, id, nodes, tags: some_tags(&mut r), bbox, idx: r.n(1 << 32) as u32, missing: r.n(5) == 0 });
            }
            ways.sort_by_key(|w| (w.cell(), w.id));
            let enc = encode_ways(&ways.iter().collect::<Vec<_>>());
            let wanted: Vec<Id> = (0..r.n(40)).map(|_| 1 + r.n(400)).collect();
            let limit = r.n(1 << 31) as u32;
            let boxed = |b: &Rect| !b.is_empty() && b.y0 <= limit;
            let keep = |n: &[Id]| n.iter().any(|x| wanted.contains(x));
            let mut ids: Vec<Id> = ways.iter().filter(|_| r.n(2) == 0).map(|w| w.id).collect();
            ids.sort_unstable();
            for pick in [Pick::All, Pick::Ids(&ids)] {
                let want: Vec<Way> = decode_ways(&enc, pick, true).unwrap().into_iter().filter(|w| boxed(&w.bbox) && keep(&w.nodes)).collect();
                assert_eq!(decode_ways_using(&enc, pick, boxed, keep).unwrap(), want, "round {round}");
            }
        }
    }

    #[test]
    fn pack_fills_chunks() {
        let nodes: Vec<Node> = (0..20000u64).map(|i| Node { id: i, pos: Pt { y: (i * 7919) as u32, x: (i * 104729) as u32 }, tags: Tags::new(), expires: NOW }).collect();
        for (max, lz4) in [(CHUNK_MAX, true), (SMALL_CHUNK_MAX, true), (SMALL_CHUNK_MAX, false)] {
            let parts = pack(Layout { max, lz4 }, nodes.len(), |r| encode_nodes(&nodes[r].iter().collect::<Vec<_>>()));
            assert_eq!(parts.iter().map(|(r, _)| r.len()).sum::<usize>(), nodes.len());
            assert!(parts.iter().all(|(_, v)| v.len() <= max));
            let full = parts[..parts.len() - 1].iter().filter(|(_, v)| v.len() * 10 >= max * 8).count();
            assert_eq!(full, parts.len() - 1);
            let filled = parts[..parts.len() - 1].iter().filter(|(_, v)| v.len() * 100 >= max * 95).count();
            assert!(filled * 10 >= (parts.len() - 1) * 9, "{filled} of {} chunks filled", parts.len() - 1);
            assert!(parts.iter().all(|(_, v)| lz4 || v[0] == 0));
            let back: Vec<Node> = parts.iter().flat_map(|(_, v)| decode_nodes(v, Pick::All, true).unwrap()).collect();
            assert_eq!(back, nodes);
        }
        // The raw flag ends with the pack.
        assert_eq!(encode_nodes(&nodes.iter().collect::<Vec<_>>())[0], 1);
    }

    #[test]
    fn pack_sized_follows_estimates() {
        // Mostly bare nodes, every few a tagged one of varying size.
        let nodes: Vec<Node> = (0..20000u64)
            .map(|i| {
                let n = if i % 7 == 0 { (i % 23) as usize } else { 0 };
                let tags = Tags::from_pairs((0..n).map(|k| (format!("key{k}"), format!("value {i} {}", "x".repeat(k)))));
                Node { id: i, pos: Pt { y: (i * 7919) as u32, x: (i * 104729) as u32 }, tags, expires: NOW }
            })
            .collect();
        let mut upto = vec![0u64];
        for n in &nodes {
            upto.push(upto[upto.len() - 1] + 12 + n.tags.iter().map(|(k, v)| (k.len() + v.len() + 2) as u64).sum::<u64>());
        }
        let layout = layout(Table::Data(Kind::Node));
        let parts = pack_sized(layout, nodes.len(), |i| upto[i], |r| encode_nodes(&nodes[r].iter().collect::<Vec<_>>()));
        assert!(parts.iter().all(|(_, v)| v.len() <= layout.max));
        assert!(parts.windows(2).all(|w| w[0].0.end == w[1].0.start));
        let filled = parts[..parts.len() - 1].iter().filter(|(_, v)| v.len() * 100 >= layout.max * 95).count();
        assert!(filled * 10 >= (parts.len() - 1) * 9, "{filled} of {} chunks filled", parts.len() - 1);
        let back: Vec<Node> = parts.iter().flat_map(|(_, v)| decode_nodes(v, Pick::All, true).unwrap()).collect();
        assert_eq!(back, nodes);
    }

    #[test]
    fn layouts() {
        assert_eq!(layout(Table::Data(Kind::Node)).max, SMALL_CHUNK_MAX);
        assert_eq!(layout(Table::Meta(Kind::Way)).max, SMALL_CHUNK_MAX);
        assert_eq!(layout(Table::Data(Kind::Relation)).max, SMALL_CHUNK_MAX);
        assert_eq!(layout(Table::Meta(Kind::Relation)).max, SMALL_CHUNK_MAX);
        assert_eq!(layout(Table::Data(Kind::Area)).max, CHUNK_MAX);
        assert_eq!(layout(Table::Attic(Kind::Node)).max, CHUNK_MAX);
        assert!(Kind::ALL.iter().all(|&k| layout(Table::Data(k)).lz4 && layout(Table::Meta(k)).lz4));
    }

    #[test]
    fn attic_records_roundtrip() {
        let p = Pt::from_ll(50.0, 7.0);
        let n1 = Node { id: 5, pos: p, tags: Tags::from_pairs([("a", "b")]), expires: NOW };
        let n2 = Node { id: 5, pos: p, tags: Tags::new(), expires: NOW };
        let meta = |version, timestamp| Meta { version, timestamp, changeset: 7, uid: 3 };
        let a = AtticRec {
            cell: n1.cell(),
            id: 5,
            states: vec![
                AtticState { from: 10, expires: 20, meta: meta(1, 100), elem: Some(n1.clone()), shape_ended: true },
                AtticState { from: 20, expires: 30, meta: meta(2, 200), elem: Some(n2.clone()), shape_ended: false },
                AtticState { from: 30, expires: 30, meta: meta(3, 300), elem: None, shape_ended: false },
            ],
        };
        let b = AtticRec { cell: n1.cell(), id: 9, states: vec![AtticState { from: 1, expires: 2, meta: meta(1, 10), elem: Some(Node { id: 9, ..n1.clone() }), shape_ended: false }] };
        let enc = encode_attic(&[&a, &b]);
        assert_eq!(decode_attic::<Node>(&enc, Pick::All).unwrap(), vec![a.clone(), b.clone()]);
        assert_eq!(decode_attic::<Node>(&enc, Pick::Ids(&[9])).unwrap(), vec![b]);
        assert_eq!(a.state_at(15).unwrap().meta.version, 1);
        assert_eq!(a.state_at(20).unwrap().meta.version, 2);
        assert!(a.state_at(9).is_none());
        assert!(a.state_at(30).is_none());

        let bbox = Rect { y0: 1, x0: 2, y1: 3, x1: 4 };
        let w = Way { id: 77, nodes: vec![5, 3, 1_000_000_000_000], tags: Tags::from_pairs([("k", "v")]), bbox, idx: 0x8000_0001, missing: true, expires: NOW };
        let r = AtticRec { cell: Cell::tile(3), id: 77, states: vec![AtticState { from: 1, expires: 2, meta: meta(1, 10), elem: Some(w), shape_ended: false }] };
        assert_eq!(decode_attic::<Way>(&encode_attic(&[&r]), Pick::All).unwrap(), vec![r]);
        let rel = Relation {
            id: 3,
            members: vec![Member { mtype: ElemType::Way, id: 77, role: "outer".into() }, Member { mtype: ElemType::Node, id: 5, role: "".into() }],
            tags: Tags::new(),
            bbox,
            idx: 7,
            spatial: true,
            expires: NOW,
        };
        let r = AtticRec { cell: Cell::tile(3), id: 3, states: vec![AtticState { from: 1, expires: 2, meta: meta(1, 10), elem: Some(rel), shape_ended: false }] };
        assert_eq!(decode_attic::<Relation>(&encode_attic(&[&r]), Pick::All).unwrap(), vec![r]);
    }

    #[test]
    fn change_buckets_round_trip() {
        let g = vec![(0u16, vec![5u64, 9, 300]), (64, vec![2]), (CHANGE_SECONDS as u16, vec![u64::MAX >> 1, (u64::MAX >> 1) + 3])];
        assert_eq!(decode_change_bucket(&encode_change_bucket(&g)).unwrap(), g);
        assert!(decode_change_bucket(&encode_change_bucket(&[])).unwrap().is_empty());
    }

    #[test]
    fn attic_ids_roundtrip() {
        let a = Cell::tile(70);
        let b = Cell { level: 3, code: 9 };
        let v = vec![(1, a, 100), (1, b, 90), (7, a, u64::MAX), (500, b, 1)];
        assert_eq!(decode_attic_ids(&encode_attic_ids(&v)).unwrap(), v);
        assert_eq!(decode_ids(&encode_ids(&[1, 5, 5_000_000_000])).unwrap(), vec![1, 5, 5_000_000_000]);
    }

    /// Meta chunks of format 2 carry their latest timestamp in a header in
    /// front of the (raw or lz4) payload; those of format 1 decode as well.
    #[test]
    fn meta_headers() {
        let c = Cell::tile(77);
        for n in [1usize, 5, 3000] {
            let recs: Vec<MetaRec> = (0..n as u64).map(|i| MetaRec { cell: c, id: i * 2 + 1, meta: Meta { version: 1, timestamp: 1_500_000_000 + (i as i64 * 7919 % 1000) * 77, changeset: i, uid: 3 } }).collect();
            let refs: Vec<&MetaRec> = recs.iter().collect();
            let (v2, v1) = (encode_meta(&refs), encode_meta_v1(&refs));
            assert!(v2[0] == META_RAW || v2[0] == META_LZ4);
            assert_eq!(v2[0] == META_LZ4, v1[0] == 1, "n {n}");
            assert_eq!(meta_max_time(&v2).unwrap(), recs.iter().map(|m| m.meta.timestamp).max());
            assert_eq!(meta_max_time(&v1).unwrap(), None);
            assert_eq!(decode_meta(&v2, Pick::All).unwrap(), recs);
            assert_eq!(decode_meta(&v1, Pick::All).unwrap(), recs);
            let times: Vec<(Id, i64)> = recs.iter().map(|m| (m.id, m.meta.timestamp)).collect();
            assert_eq!(decode_meta_times(&v2, Pick::All).unwrap(), times);
            assert!(meta_max_time(&[9, 1]).is_err());
        }
    }
}

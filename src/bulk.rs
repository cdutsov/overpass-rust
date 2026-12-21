//! Bulk import into an empty database, for extracts up to the whole planet.
//!
//! The input is read once (nodes, then ways, then relations, as in sorted
//! OSM files). Node positions and way bounding boxes go to lookup files
//! sorted by id, so ways and relations get their geometry without database
//! lookups. Ways and relations are collected in batches whose lookups run in
//! id order, so a node table larger than memory is read forward, not at
//! random. Every table is fed through an external sorter and then written in key order
//! with LMDB appends, so memory stays within the configured budget whatever
//! the input size, and pages are filled completely. (The id indexes of
//! input sorted by id are appended as the elements come, see `IdLane`.)
//! The commits do not sync until the end; a marker file and `import_running`
//! keep an unfinished import from being used.

#[cfg(target_os = "linux")]
#[path = "bulk_mem.rs"]
pub mod mem;

use crate::geo::{Cell, Pt, Rect};
use crate::model::*;
use crate::sorter::{Merged, Sorter};
use crate::store::codec::{self, MetaRec, Reader, Writer};
use crate::store::{Db, IMPORT_RUNNING, Kind, Raw, Table, WriteTxn, chunk_key, index_part};
use crate::update::pbf::{self, PbfHeader};
use crate::update::{Change, Chunked, Elem, relation_geometry, way_geometry};
use anyhow::{Context, Result, bail};
use memmap2::Mmap;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// What the allocator of the binary does for the import (`set_allocator`).
/// Freed memory is not given back at once (mimalloc: after a second), and
/// where a kind hands over to the next one, GBs are freed and new ones
/// taken within that time.
#[derive(Clone, Copy)]
pub struct Allocator {
    /// Give back now the memory that holds no live blocks.
    pub release: fn(),
    /// Give back freed memory soon (true) or as usual (false).
    pub quick: fn(bool),
    /// Give back no freed memory any more (the in-memory import: what a
    /// pass frees, the next one takes again; planet: given back and taken
    /// again, it came in page faults that kept 70 of 96 threads waiting).
    pub keep: fn(),
}

static ALLOCATOR: std::sync::OnceLock<Allocator> = std::sync::OnceLock::new();

/// Set by the binary, which picks the allocator; without it the hooks do nothing.
pub fn set_allocator(a: Allocator) {
    let _ = ALLOCATOR.set(a);
}

fn allocator() -> Option<&'static Allocator> {
    ALLOCATOR.get()
}

/// Bytes appended before a transaction is committed and a new one begun.
const CHECKPOINT_BYTES: usize = 1 << 30;

fn checkpoint_bytes() -> usize {
    #[cfg(test)]
    if let Some(n) = CHECKPOINT_BYTES_TEST.get() {
        return n;
    }
    CHECKPOINT_BYTES
}

#[cfg(test)]
thread_local! {
    /// `CHECKPOINT_BYTES` of the appenders of this thread, for tests.
    pub static CHECKPOINT_BYTES_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Raw record bytes collected before chunks are packed.
const WINDOW_BYTES: usize = 4 << 20;

#[derive(Clone, Debug)]
pub struct BulkOptions {
    /// Directory for sort runs and lookup files.
    pub tmp: PathBuf,
    /// Memory budget of the sorters in bytes.
    pub memory: usize,
    /// Store meta data (version, timestamp, changeset, user).
    pub meta: bool,
    /// Keep attic data from now on: this load fills the changelog.
    pub attic: bool,
    /// Build the areas as well where the import can do so from the data it
    /// holds (the in-memory import, `mem::import_pbf`).
    pub areas: bool,
}

// ---------------------------------------------------------------------------
// Database writes in key order, with periodic commits.

pub struct Appender<'d> {
    txn: Option<WriteTxn<'d>>,
    written: usize,
    /// Commit every `every` bytes (the bulk import, whose database is
    /// marked as incomplete meanwhile).
    checkpoints: bool,
    every: usize,
}

impl<'d> Appender<'d> {
    pub fn new(txn: WriteTxn<'d>) -> Self {
        Appender { txn: Some(txn), written: 0, checkpoints: true, every: checkpoint_bytes() }
    }

    /// An appender that writes everything in the transaction it got: readers
    /// see the tables as they were until `commit`, then all of the new ones
    /// (a rebuild of tables that queries read). LMDB writes the pages of a
    /// large transaction to the file as it goes.
    pub fn one_transaction(txn: WriteTxn<'d>) -> Self {
        Appender { txn: Some(txn), written: 0, checkpoints: false, every: usize::MAX }
    }

    /// Commit every `bytes` at most: what is appended stays in memory until
    /// the commit, so an import with a small memory budget commits more often.
    fn checkpoint_every(mut self, bytes: usize) -> Self {
        self.every = self.every.min(bytes);
        self
    }

    pub fn txn(&mut self) -> &mut WriteTxn<'d> {
        self.txn.as_mut().unwrap()
    }

    pub fn append(&mut self, t: Raw, key: &[u8], value: &[u8]) -> Result<()> {
        self.txn().append(t, key, value)?;
        self.written += key.len() + value.len();
        if self.checkpoints && self.written >= self.every {
            self.checkpoint()?;
        }
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        let t = self.txn.take().unwrap();
        self.txn = Some(t.checkpoint()?);
        self.written = 0;
        Ok(())
    }

    pub fn commit(mut self) -> Result<()> {
        self.txn.take().unwrap().commit()
    }

    /// Commit and hold no transaction until `resume`: another thread
    /// writes meanwhile (`Jobs`).
    fn suspend(&mut self) -> Result<()> {
        self.txn.take().unwrap().commit()
    }

    fn resume(&mut self, db: &'d Db) -> Result<()> {
        self.txn = Some(db.write()?);
        self.written = 0;
        Ok(())
    }
}

impl Append for Appender<'_> {
    fn append(&mut self, t: Raw, key: &[u8], value: &[u8]) -> Result<()> {
        Appender::append(self, t, key, value)
    }
}

/// Where the table writers below put their records: the database, or the
/// queue to the thread that writes to it (`Jobs`).
pub trait Append {
    fn append(&mut self, t: Raw, key: &[u8], value: &[u8]) -> Result<()>;
}

// ---------------------------------------------------------------------------
// Tables built on threads of their own, written by one thread that holds the
// write transaction.

/// Bytes of records a table writer collects before it queues them.
const BATCH_BYTES: usize = 256 << 10;
/// Batches waiting for the database, at least; the table writers wait when
/// the queue is full. It holds the record bytes of half a commit
/// (`Jobs::checkpoint`), 16 MiB at least: while a commit syncs (Germany:
/// 128 MB, 0.4 s) the writers go on, and the writing thread, which has the
/// time, catches up after it. (With 16 MiB, every job stood still for each
/// commit, a third of the time of the node tables. A whole commit deep was
/// no faster on Germany than half, and took 270 MB more anon.) A full queue
/// takes up to about 1.5 times its record bytes: the batches of short
/// records (ids) carry 8 bytes of offsets per record besides.
const QUEUE_BATCHES: usize = 64;

/// `Jobs::state`: no error so far; an error (the writers stop, except those
/// that still may find the error to report); everything stops.
const RUNNING: u8 = 0;
const FAILED: u8 = 1;
const STOP: u8 = 2;

/// Records of one table, in key order: key and value lengths into `data`.
struct Batch {
    job: usize,
    table: Raw,
    data: Vec<u8>,
    recs: Vec<(u32, u32)>,
}

enum Msg {
    Batch(Batch),
    /// The job ended, with its result; true if it only stopped because of
    /// an error elsewhere.
    Done(usize, Result<()>, bool),
}

/// The `Append` of a table built on its own thread: batches of records go
/// through a bounded queue to the thread that holds the write transaction.
pub(crate) struct Sink {
    job: usize,
    tx: std::sync::mpsc::SyncSender<Msg>,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// Go on after an error elsewhere, without output: this job checks
    /// what the error message has to name first (duplicate elements).
    checks: bool,
    stopped: bool,
    table: Option<Raw>,
    data: Vec<u8>,
    recs: Vec<(u32, u32)>,
}

impl Sink {
    fn flush(&mut self) -> Result<()> {
        let Some(table) = self.table else { return Ok(()) };
        let state = self.state.load(std::sync::atomic::Ordering::Relaxed);
        if state != RUNNING {
            self.data.clear();
            self.recs.clear();
            if self.checks && state == FAILED {
                return Ok(());
            }
            self.stopped = true;
            bail!("import stopped");
        }
        if self.recs.is_empty() {
            return Ok(());
        }
        let batch = Batch { job: self.job, table, data: std::mem::replace(&mut self.data, Vec::with_capacity(BATCH_BYTES + (BATCH_BYTES >> 3))), recs: std::mem::take(&mut self.recs) };
        if self.tx.send(Msg::Batch(batch)).is_err() {
            self.stopped = true;
            bail!("import stopped");
        }
        Ok(())
    }
}

impl Append for Sink {
    fn append(&mut self, t: Raw, key: &[u8], value: &[u8]) -> Result<()> {
        if self.table != Some(t) {
            self.flush()?;
            self.table = Some(t);
        }
        self.data.extend_from_slice(key);
        self.data.extend_from_slice(value);
        self.recs.push((key.len() as u32, value.len() as u32));
        if self.data.len() >= BATCH_BYTES {
            self.flush()?;
        }
        Ok(())
    }
}

/// Table writers running on threads of their own (merging sort runs,
/// packing chunks), and the thread that appends their records: LMDB has one
/// writer, which takes the batches as they come, the tables interleaved,
/// each in key order. The reading of the next element kind goes on
/// meanwhile; the transaction of the loader is closed for that time
/// (`Appender::suspend`).
struct Jobs {
    /// A handle of its own for the writing thread.
    db: Db,
    /// The queue to the writing thread, while there is one.
    tx: Option<std::sync::mpsc::SyncSender<Msg>>,
    writer: Option<std::thread::JoinHandle<Result<()>>>,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    started: usize,
    threads: Vec<std::thread::JoinHandle<()>>,
    /// Bytes between the commits of the writing thread.
    checkpoint: usize,
}

impl Jobs {
    fn new(db: &Db, checkpoint: usize) -> Jobs {
        Jobs { db: db.clone(), tx: None, writer: None, state: Default::default(), started: 0, threads: Vec::new(), checkpoint }
    }

    /// The thread appending what the jobs queue, in a transaction of its
    /// own (with the checkpoints of `Appender`), until all of them are done.
    /// Of several errors it returns the one of the job started first: the id
    /// index of a kind starts first, so a duplicate element is named before
    /// what it breaks in the other tables.
    fn start_writer(&mut self) -> Result<std::sync::mpsc::SyncSender<Msg>> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Msg>((self.checkpoint / 2 / BATCH_BYTES).max(QUEUE_BATCHES));
        let (db, state, checkpoint) = (self.db.clone(), self.state.clone(), self.checkpoint);
        let writer = std::thread::Builder::new().name("import writer".into()).spawn(move || -> Result<()> {
            let mut errors: Vec<(usize, anyhow::Error)> = Vec::new();
            let mut fail = |job: usize, e: anyhow::Error| {
                errors.push((job, e));
                let _ = state.compare_exchange(RUNNING, FAILED, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed);
            };
            let mut app = match db.write() {
                Ok(txn) => Some(Appender::new(txn).checkpoint_every(checkpoint)),
                Err(e) => {
                    fail(0, e);
                    None
                }
            };
            let mut failed = app.is_none();
            // Ends when the loader and all jobs have dropped their senders.
            for msg in rx {
                match msg {
                    Msg::Batch(b) => {
                        let Some(app) = app.as_mut().filter(|_| !failed) else { continue };
                        let mut at = 0;
                        for &(kl, vl) in &b.recs {
                            let (k, v) = (at + kl as usize, at + kl as usize + vl as usize);
                            if let Err(e) = app.append(b.table, &b.data[at..k], &b.data[k..v]) {
                                fail(b.job, e);
                                failed = true;
                                break;
                            }
                            at = v;
                        }
                    }
                    Msg::Done(job, Err(e), false) => {
                        fail(job, e);
                        failed = true;
                    }
                    Msg::Done(..) => {}
                }
            }
            match (errors.into_iter().min_by_key(|e| e.0), app) {
                (Some((_, e)), _) => Err(e),
                (None, Some(app)) => app.commit(),
                (None, None) => Ok(()),
            }
        })?;
        self.writer = Some(writer);
        self.tx = Some(tx.clone());
        Ok(tx)
    }

    /// Start `work` on a thread of its own; what it appends is written by
    /// the writing thread, which is started if there is none: `app` holds
    /// no transaction from then until `wait`.
    fn spawn(&mut self, app: &mut Appender, name: String, checks: bool, work: impl FnOnce(&mut Sink) -> Result<()> + Send + 'static) -> Result<()> {
        let mut sink = self.sink(app, checks)?;
        let job = sink.job;
        let t = std::thread::Builder::new().name(format!("import {name}")).spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(&mut sink)?;
                sink.flush()
            }));
            let r = r.unwrap_or_else(|_| Err(anyhow::anyhow!("writing the {name} table failed (panic)")));
            let _ = sink.tx.send(Msg::Done(job, r, sink.stopped));
        })?;
        self.threads.push(t);
        Ok(())
    }

    /// The queue of a new job, which the caller runs (`spawn`, or an id
    /// lane); the writing thread is started if there is none: `app` holds
    /// no transaction from then until `wait`, which waits for the sink to
    /// be dropped.
    fn sink(&mut self, app: &mut Appender, checks: bool) -> Result<Sink> {
        let tx = match &self.tx {
            Some(tx) => tx.clone(),
            None => {
                app.suspend()?;
                self.state.store(RUNNING, std::sync::atomic::Ordering::Relaxed);
                self.start_writer()?
            }
        };
        let job = self.started;
        self.started += 1;
        Ok(Sink { job, tx, state: self.state.clone(), checks, stopped: false, table: None, data: Vec::new(), recs: Vec::new() })
    }

    /// Whether a job or the writing failed: `wait` returns the error.
    fn failed(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Relaxed) != RUNNING
    }

    /// Wait until all jobs are done and their output is committed; `app`
    /// has a transaction again afterwards.
    fn wait<'d>(&mut self, app: &mut Appender<'d>, db: &'d Db) -> Result<()> {
        let Some(writer) = self.writer.take() else { return Ok(()) };
        self.tx = None;
        let r = writer.join().unwrap_or_else(|_| Err(anyhow::anyhow!("writing the tables failed (panic)")));
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        let resumed = app.resume(db);
        r.and(resumed)
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.state.store(STOP, std::sync::atomic::Ordering::Relaxed);
        self.tx = None;
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Sorted records: a `Merged`, or what stands in for one (`Part`).
pub trait Records {
    /// The next record; the slices stay valid until the next call.
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>>;
}

impl Records for Merged {
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        Merged::next(self)
    }
}

/// Records in a row: their bytes, and the key and value length of each.
#[derive(Default)]
struct Part {
    data: Vec<u8>,
    recs: Vec<(u32, u32)>,
    /// The next record to read, and where its bytes start.
    pos: usize,
    at: usize,
}

impl Part {
    fn push(&mut self, key: &[u8], value: &[u8]) {
        self.data.extend_from_slice(key);
        self.data.extend_from_slice(value);
        self.recs.push((key.len() as u32, value.len() as u32));
    }

    /// Empty, with the buffers it has.
    fn clear(&mut self) {
        self.data.clear();
        self.recs.clear();
        (self.pos, self.at) = (0, 0);
    }
}

impl Records for Part {
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        let Some(&(kl, vl)) = self.recs.get(self.pos) else { return Ok(None) };
        let (k, v) = (self.at + kl as usize, self.at + kl as usize + vl as usize);
        let rec = (&self.data[self.at..k], &self.data[k..v]);
        self.pos += 1;
        self.at = v;
        Ok(Some(rec))
    }
}

impl Append for Part {
    fn append(&mut self, _: Raw, key: &[u8], value: &[u8]) -> Result<()> {
        self.push(key, value);
        Ok(())
    }
}

/// Read `merged` to its end in parts of about `bytes`, each handed to
/// `emit`, until that returns false. A part comes from `spare` (empty)
/// if it has one.
fn read_parts(merged: &mut Merged, bytes: usize, mut spare: impl FnMut() -> Option<Part>, mut emit: impl FnMut(Part) -> bool) -> Result<()> {
    let mut fresh = || spare().unwrap_or_else(|| Part { data: Vec::with_capacity(bytes + (bytes >> 3)), ..Part::default() });
    let mut part = fresh();
    while let Some((k, v)) = merged.next()? {
        part.push(k, v);
        if part.data.len() >= bytes {
            // The next part is taken once this one is handed over.
            if !emit(std::mem::take(&mut part)) {
                return Ok(());
            }
            part = fresh();
        }
    }
    if !part.recs.is_empty() {
        emit(part);
    }
    Ok(())
}

/// Pack sorted records into chunks of `table` (keys strictly increasing).
pub fn write_chunks<T: Chunked>(app: &mut impl Append, table: Table, merged: &mut impl Records, decode: impl Fn(&[u8], &[u8]) -> Result<T>) -> Result<()> {
    let mut chunks = Chunker::new(table);
    while let Some((k, v)) = merged.next()? {
        chunks.push(app, decode(k, v)?, k.len() + v.len())?;
    }
    chunks.finish(app)
}

/// Items of one table in key order, packed into chunks a window at a time.
struct Chunker<T> {
    table: Table,
    items: Vec<T>,
    /// Record bytes of the items.
    raw: usize,
    /// Record bytes of `items[..i]` at `i`, offset by the bytes of items
    /// already packed: the size estimate `pack_sized` goes by.
    upto: Vec<u64>,
}

impl<T: Chunked> Chunker<T> {
    fn new(table: Table) -> Self {
        Chunker { table, items: Vec::new(), raw: 0, upto: vec![0] }
    }

    /// Add an item of `raw` record bytes (also its size estimate for
    /// packing); chunks that are full go to `app`.
    fn push(&mut self, app: &mut impl Append, item: T, raw: usize) -> Result<()> {
        self.items.push(item);
        self.raw += raw;
        self.upto.push(self.upto[self.upto.len() - 1] + raw as u64);
        if self.raw >= WINDOW_BYTES {
            let before = self.items.len();
            flush_chunks(app, self.table, &mut self.items, &mut self.upto, false)?;
            self.raw = self.raw * self.items.len() / before.max(1);
        }
        Ok(())
    }

    /// Pack what is left; the chunker is empty afterwards.
    fn finish(&mut self, app: &mut impl Append) -> Result<()> {
        self.raw = 0;
        flush_chunks(app, self.table, &mut self.items, &mut self.upto, true)
    }
}

/// Elements of a kind in key order with their meta data, packed into the
/// chunks of the element table a window at a time as `Chunker` packs them;
/// each element chunk goes with the chunk of the meta table holding the
/// meta data of its elements, under the same key (none when no element of
/// it has meta data).
struct ElemChunker<T> {
    kind: Kind,
    items: Vec<T>,
    metas: Vec<Option<MetaRec>>,
    raw: usize,
    upto: Vec<u64>,
}

impl<T: Chunked> ElemChunker<T> {
    fn new(kind: Kind) -> Self {
        ElemChunker { kind, items: Vec::new(), metas: Vec::new(), raw: 0, upto: vec![0] }
    }

    /// Add an element of `raw` record bytes with its meta data; chunks that
    /// are full go to `app` (elements) and `meta_app` (meta data).
    fn push(&mut self, app: &mut impl Append, meta_app: &mut impl Append, item: T, meta: Option<MetaRec>, raw: usize) -> Result<()> {
        self.items.push(item);
        self.metas.push(meta);
        self.raw += raw;
        self.upto.push(self.upto[self.upto.len() - 1] + raw as u64);
        if self.raw >= WINDOW_BYTES {
            let before = self.items.len();
            self.flush(app, meta_app, false)?;
            self.raw = self.raw * self.items.len() / before.max(1);
        }
        Ok(())
    }

    /// Pack what is left; the chunker is empty afterwards.
    fn finish(&mut self, app: &mut impl Append, meta_app: &mut impl Append) -> Result<()> {
        self.raw = 0;
        self.flush(app, meta_app, true)
    }

    fn flush(&mut self, app: &mut impl Append, meta_app: &mut impl Append, last: bool) -> Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        let (data, meta) = (Table::Data(self.kind), Table::Meta(self.kind));
        let refs: Vec<&T> = self.items.iter().collect();
        let upto = &self.upto;
        let parts = codec::pack_sized(codec::layout(data), refs.len(), |i| upto[i], |r| T::encode(&refs[r]));
        // Keep the last, partly filled chunk for the following records.
        let n = if last { parts.len() } else { parts.len() - 1 };
        let mut consumed = 0;
        for (r, v) in &parts[..n] {
            let (c, id) = self.items[r.start].key();
            let key = chunk_key(c, id);
            app.append(Raw::Chunks(data), &key, v)?;
            let recs: Vec<&MetaRec> = self.metas[r.clone()].iter().flatten().collect();
            if !recs.is_empty() {
                meta_app.append(Raw::Chunks(meta), &key, &codec::encode_meta(&recs))?;
            }
            consumed = r.end;
        }
        drop(refs);
        self.items.drain(..consumed);
        self.metas.drain(..consumed);
        self.upto.drain(..consumed);
        Ok(())
    }
}

fn flush_chunks<T: Chunked>(app: &mut impl Append, table: Table, items: &mut Vec<T>, upto: &mut Vec<u64>, last: bool) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let refs: Vec<&T> = items.iter().collect();
    let parts = codec::pack_sized(codec::layout(table), refs.len(), |i| upto[i], |r| T::encode(&refs[r]));
    // Keep the last, partly filled chunk for the following records.
    let n = if last { parts.len() } else { parts.len() - 1 };
    let mut consumed = 0;
    for (r, v) in &parts[..n] {
        let (c, id) = items[r.start].key();
        app.append(Raw::Chunks(table), &chunk_key(c, id), v)?;
        consumed = r.end;
    }
    drop(refs);
    items.drain(..consumed);
    upto.drain(..consumed);
    Ok(())
}

/// The chunks of the element table and of the meta table of a kind from
/// records whose value holds the element and, behind it, its meta data if
/// it has any (`Loader::add_common`): `decode` gives both. The two tables
/// have the same keys, so one sort and one merge serve both, and each meta
/// chunk holds the meta data of the element chunk with its key
/// (`ElemChunker`). The records
/// are decoded and packed by `workers` threads, each a stretch of about
/// `stretch` bytes of records at a time, the stretches dealt out in turn
/// and their chunks appended in that order (by the calling thread; one
/// more thread reads the merge, which runs on threads of the sorter).
/// Every stretch ends with a chunk of each table that is not full, which
/// is why they are long: half a chunk of space per stretch and table.
/// The buffers go round instead of being freed: the records of a stretch
/// back to the merging thread, its chunks back to the workers. (Freed on
/// other threads than the ones that allocated them, in GB per second,
/// mimalloc held them as if in use for up to a second.)
fn write_chunks_par<T: Chunked>(app: &mut impl Append, kind: Kind, mut merged: Merged, decode: impl Fn(&[u8], &[u8]) -> Result<(T, Option<MetaRec>)> + Sync, workers: usize, stretch: usize) -> Result<()> {
    use std::sync::mpsc::sync_channel;
    let decode = &decode;
    let (data, meta) = (Table::Data(kind), Table::Meta(kind));
    // A stretch packed: the chunks of the elements, then those of the meta
    // data, and the number of the former.
    // The chunker and the meta chunks are those of the worker, `out` an
    // empty part.
    let pack = |records: &mut Part, (elems, meta_out): &mut (ElemChunker<T>, Part), mut out: Part| -> Result<(Part, usize)> {
        meta_out.clear();
        while let Some((k, v)) = records.next()? {
            let (e, m) = decode(k, v)?;
            elems.push(&mut out, meta_out, e, m, k.len() + v.len())?;
        }
        elems.finish(&mut out, meta_out)?;
        let n = out.recs.len();
        out.data.extend_from_slice(&meta_out.data);
        out.recs.extend_from_slice(&meta_out.recs);
        Ok((out, n))
    };
    let pack = &pack;
    // A thread whose receiver is gone stops quietly: the error is the receiver's.
    // Emptied parts on their way back (never waited for: a full queue drops
    // the part, an empty one makes a new part).
    // A part per two workers on each way back: with one or two for many
    // workers, most parts were freed and new ones allocated.
    let (spare_tx, spare_rx) = sync_channel::<Part>(workers.div_ceil(2));
    let (chunks_tx, chunks_rx) = sync_channel::<Part>(workers.div_ceil(2).max(2));
    let chunks_rx = &Mutex::new(chunks_rx);
    std::thread::scope(|s| {
        let (mut ins, mut outs) = (Vec::new(), Vec::new());
        for _ in 0..workers {
            let (in_tx, in_rx) = sync_channel::<Part>(0);
            let (out_tx, out_rx) = sync_channel::<Result<(Part, usize)>>(1);
            let spare_tx = spare_tx.clone();
            // Named apart from the job thread, for thread profiles (as
            // `Scope::spawn`, a thread that cannot be started is a panic).
            std::thread::Builder::new().name("import pack".into()).spawn_scoped(s, move || {
                let mut own = (ElemChunker::new(kind), Part::default());
                for mut records in in_rx {
                    let out = chunks_rx.lock().unwrap_or_else(|e| e.into_inner()).try_recv().unwrap_or_default();
                    let r = pack(&mut records, &mut own, out);
                    // The records are packed: only the chunks wait for their turn.
                    records.clear();
                    let _ = spare_tx.try_send(records);
                    let failed = r.is_err();
                    if out_tx.send(r).is_err() || failed {
                        break;
                    }
                }
            })
            .expect("starting a thread");
            ins.push(in_tx);
            outs.push(out_rx);
        }
        let merging = std::thread::Builder::new()
            .name("import parts".into())
            .spawn_scoped(s, move || {
                let mut n = 0;
                read_parts(&mut merged, stretch, || spare_rx.try_recv().ok(), |p| {
                    n += 1;
                    ins[(n - 1) % workers].send(p).is_ok()
                })
            })
            .expect("starting a thread");
        // The chunks of the stretches in turn. The worker after the last
        // stretch gets no more and hangs up, as all do when the merging fails.
        let mut written = Ok(());
        for n in 0.. {
            let (mut chunks, elems) = match outs[n % workers].recv() {
                Ok(Ok(chunks)) => chunks,
                Ok(Err(e)) => {
                    written = Err(e);
                    break;
                }
                Err(_) => break,
            };
            let mut i = 0;
            while let Some((k, v)) = chunks.next()? {
                i += 1;
                let table = if i <= elems { data } else { meta };
                if let Err(e) = app.append(Raw::Chunks(table), k, v) {
                    written = Err(e);
                    break;
                }
            }
            if written.is_err() {
                break;
            }
            chunks.clear();
            let _ = chunks_tx.try_send(chunks);
        }
        drop(outs);
        // A panic of a worker ends the scope with a panic.
        merging.join().unwrap_or_else(|p| std::panic::resume_unwind(p))?;
        written
    })
}

/// Id index from records `id(8)` -> `cell(5)`.
pub fn write_ids(app: &mut impl Append, kind: Kind, merged: &mut impl Records) -> Result<()> {
    let mut bucket = u64::MAX;
    let mut entries: Vec<(u16, Cell)> = Vec::new();
    let mut last: Option<Id> = None;
    let mask = (1u64 << codec::ID_BUCKET_BITS) - 1;
    while let Some((k, v)) = merged.next()? {
        let id = u64::from_be_bytes(k.try_into()?);
        if last == Some(id) {
            return Err(twice(kind, id));
        }
        last = Some(id);
        let b = id >> codec::ID_BUCKET_BITS;
        if b != bucket {
            if !entries.is_empty() {
                app.append(Raw::Ids(kind), &bucket.to_be_bytes(), &codec::encode_id_bucket(&entries))?;
                entries.clear();
            }
            bucket = b;
        }
        entries.push(((id & mask) as u16, Cell::from_bytes(v)));
    }
    if !entries.is_empty() {
        app.append(Raw::Ids(kind), &bucket.to_be_bytes(), &codec::encode_id_bucket(&entries))?;
    }
    Ok(())
}


/// The error of an element that occurs twice.
fn twice(kind: Kind, id: Id) -> anyhow::Error {
    anyhow::anyhow!("{} {id} occurs twice; the import needs a file with one version per element, or --history for a file with several", kind.elem_type().name())
}

/// The id index of the kind being read. The ids of a sorted file come in
/// id order, and the lane makes the buckets of `write_ids` itself, for the
/// writing thread, which has the time while the kind is read (`stream`):
/// no sorter writes them to a run, to read them back and merge them at the
/// end (Germany: a node ids job of 33 s among the node tables). From the
/// first id out of order on, the records go to the sorter, which writes
/// the table at the end, with the ids streamed before
/// (`Loader::reload_ids`). Without a stream, everything goes to the sorter.
struct IdLane {
    kind: Kind,
    /// The queue to the writing thread while the ids come in order.
    sink: Option<Sink>,
    /// Buckets went to the writing thread.
    streamed: bool,
    /// The bucket being collected, its entries, and the last id.
    bucket: u64,
    entries: Vec<(u16, Cell)>,
    last: Option<Id>,
    sorter: Sorter,
}

impl IdLane {
    fn new(kind: Kind, sorter: Sorter) -> IdLane {
        IdLane { kind, sink: None, streamed: false, bucket: 0, entries: Vec::new(), last: None, sorter }
    }

    /// Before the first id only: whether `stream` may start.
    fn fresh(&self) -> bool {
        self.sink.is_none() && self.last.is_none() && self.sorter.is_empty()
    }

    /// Hand the ids to `sink` from now on, as long as they come in order.
    fn stream(&mut self, sink: Sink) {
        if self.fresh() {
            self.sink = Some(sink);
        }
    }

    fn push(&mut self, id: Id, cell: &[u8]) -> Result<()> {
        if self.sink.is_some() {
            match self.last {
                Some(l) if id == l => return Err(twice(self.kind, id)),
                Some(l) if id < l => self.end_stream()?,
                _ => {
                    self.last = Some(id);
                    let b = id >> codec::ID_BUCKET_BITS;
                    if b != self.bucket {
                        self.emit()?;
                        self.bucket = b;
                    }
                    self.entries.push(((id & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16, Cell::from_bytes(cell)));
                    return Ok(());
                }
            }
        }
        self.sorter.push(&id.to_be_bytes(), cell)
    }

    /// The records of a block (`RecordBuf`), as `push` takes them.
    fn feed(&mut self, records: &RecordBuf) -> Result<()> {
        let b = &records.0;
        let mut pos = 0;
        while pos < b.len() {
            if self.sink.is_none() {
                return self.sorter.push_block(&b[pos..]);
            }
            let (k, v) = record_at(b, &mut pos).context("corrupt id record")?;
            self.push(u64::from_be_bytes(k.try_into()?), v)?;
        }
        Ok(())
    }

    /// Hand the bucket collected to the writing thread.
    fn emit(&mut self) -> Result<()> {
        if let (Some(sink), false) = (&mut self.sink, self.entries.is_empty()) {
            sink.append(Raw::Ids(self.kind), &self.bucket.to_be_bytes(), &codec::encode_id_bucket(&self.entries))?;
            self.entries.clear();
            self.streamed = true;
        }
        Ok(())
    }

    /// Stream no more: what is collected goes to the writing thread, and
    /// its queue is let go.
    fn end_stream(&mut self) -> Result<()> {
        self.emit()?;
        match self.sink.take() {
            Some(mut sink) => sink.flush(),
            None => Ok(()),
        }
    }

    /// At the end of the kind: the sorter that has to write the table (none
    /// if the stream wrote it), and whether ids were streamed before.
    fn finish(mut self) -> Result<Option<(Sorter, bool)>> {
        if self.sink.is_some() {
            self.end_stream()?;
            return Ok(None);
        }
        Ok(Some((self.sorter, self.streamed)))
    }
}

/// The key and value of the record at `*pos` of a `RecordBuf`
/// (`sorter::put_record`); None if it is cut off.
fn record_at<'a>(b: &'a [u8], pos: &mut usize) -> Option<(&'a [u8], &'a [u8])> {
    let mut varint = || {
        let (mut v, mut shift) = (0usize, 0);
        loop {
            let byte = *b.get(*pos)?;
            *pos += 1;
            v |= ((byte & 0x7f) as usize) << shift;
            if byte < 0x80 {
                return Some(v);
            }
            shift += 7;
        }
    };
    let (kl, vl) = (varint()?, varint()?);
    let k = *pos;
    *pos = k.checked_add(kl + vl).filter(|&e| e <= b.len())?;
    Some((&b[k..k + kl], &b[k + kl..*pos]))
}

/// Tag index (`Raw::Tags` or `Raw::AtticTags`) from records `key 0 value 0 cell(5) id(8)`.
pub fn write_tags<A: Append>(app: &mut A, table: Raw, merged: &mut impl Records) -> Result<()> {
    struct Part {
        p: Vec<u8>,
        groups: Vec<(Cell, Vec<Id>)>,
        size: usize,
    }
    fn emit<A: Append>(app: &mut A, table: Raw, part: &mut Part) -> Result<()> {
        if let Some((first, _)) = part.groups.first() {
            let mut key = part.p.clone();
            key.extend_from_slice(&first.to_bytes());
            app.append(table, &key, &codec::encode_tag_entry(*first, &part.groups))?;
        }
        part.groups.clear();
        part.size = 0;
        Ok(())
    }
    let mut part = Part { p: Vec::new(), groups: Vec::new(), size: 0 };
    // Group being collected: (cell, ids).
    let mut cur: Option<(Cell, Vec<Id>)> = None;
    let close = |app: &mut A, part: &mut Part, cur: &mut Option<(Cell, Vec<Id>)>| -> Result<()> {
        if let Some((cell, mut ids)) = cur.take() {
            ids.dedup();
            let g = codec::tag_group_size(&ids);
            if !part.groups.is_empty() && part.size + g > codec::ENTRY_MAX {
                emit(app, table, part)?;
            }
            part.size += g;
            part.groups.push((cell, ids));
        }
        Ok(())
    };
    while let Some((k, _)) = merged.next()? {
        if k.len() < 15 {
            bail!("corrupt tag record");
        }
        let (p, rest) = k.split_at(k.len() - 13);
        let cell = Cell::from_bytes(&rest[..5]);
        let id = u64::from_be_bytes(rest[5..].try_into()?);
        if p != part.p.as_slice() {
            close(app, &mut part, &mut cur)?;
            emit(app, table, &mut part)?;
            part.p = p.to_vec();
        }
        match &mut cur {
            Some((c, ids)) if *c == cell => ids.push(id),
            _ => {
                close(app, &mut part, &mut cur)?;
                cur = Some((cell, vec![id]));
            }
        }
    }
    close(app, &mut part, &mut cur)?;
    emit(app, table, &mut part)
}

/// Relation member index (`Raw::RelMembers` or `Raw::AtticRelMembers`)
/// from records `mtype(1) bucket(8) low(1) rel(8)`.
pub fn write_members(app: &mut impl Append, table: Raw, merged: &mut impl Records) -> Result<()> {
    let mut key: Vec<u8> = Vec::new();
    let mut entries: Vec<(u8, Id)> = Vec::new();
    while let Some((k, _)) = merged.next()? {
        if k.len() != 18 {
            bail!("corrupt member record");
        }
        if k[..9] != key[..] {
            if !entries.is_empty() {
                app.append(table, &key, &codec::encode_member_bucket(&entries))?;
                entries.clear();
            }
            key = k[..9].to_vec();
        }
        let e = (k[9], u64::from_be_bytes(k[10..18].try_into()?));
        if entries.last() != Some(&e) {
            entries.push(e);
        }
    }
    if !entries.is_empty() {
        app.append(table, &key, &codec::encode_member_bucket(&entries))?;
    }
    Ok(())
}

/// Keys without values, deduplicated.
fn write_keys(app: &mut impl Append, t: Raw, merged: &mut impl Records) -> Result<()> {
    let mut last: Vec<u8> = Vec::new();
    let mut first = true;
    while let Some((k, _)) = merged.next()? {
        if first || k != last.as_slice() {
            app.append(t, k, &[])?;
            last = k.to_vec();
            first = false;
        }
    }
    Ok(())
}

/// Write the changelog from sorted records: kind(1) stamp(8) id(8), in
/// buckets of one hour (`codec::encode_change_bucket`).
pub(crate) fn write_changes<A: Append>(app: &mut A, merged: &mut impl Records) -> Result<()> {
    // (kind, hour) of the bucket being collected, and its seconds.
    let mut bucket: Option<(u8, Stamp)> = None;
    let mut groups: Vec<(u16, Vec<Id>)> = Vec::new();
    let flush = |app: &mut A, bucket: Option<(u8, Stamp)>, groups: &mut Vec<(u16, Vec<Id>)>| -> Result<()> {
        if let (Some((kind, hour)), false) = (bucket, groups.is_empty()) {
            app.append(Raw::Changes(Kind::ALL[kind as usize]), &hour.to_be_bytes(), &codec::encode_change_bucket(groups))?;
            groups.clear();
        }
        Ok(())
    };
    while let Some((k, _)) = merged.next()? {
        let kind = k[0];
        let at = u64::from_be_bytes(k[1..9].try_into()?);
        let id = u64::from_be_bytes(k[9..17].try_into()?);
        let b = (kind, at & !codec::CHANGE_SECONDS);
        if bucket != Some(b) {
            flush(app, bucket, &mut groups)?;
            bucket = Some(b);
        }
        let sec = (at & codec::CHANGE_SECONDS) as u16;
        match groups.last_mut() {
            Some((s, ids)) if *s == sec => {
                if ids.last() != Some(&id) {
                    ids.push(id);
                }
            }
            _ => groups.push((sec, vec![id])),
        }
    }
    flush(app, bucket, &mut groups)
}

// ---------------------------------------------------------------------------
// Record encodings for the sorters (key: chunk key; value below).

pub(crate) fn put_tags(w: &mut Writer, t: &Tags) {
    w.varint(t.len() as u64);
    for (k, v) in t.iter() {
        w.str(k);
        w.str(v);
    }
}

pub(crate) fn get_tags(r: &mut Reader) -> Result<Tags> {
    let n = r.varint()? as usize;
    let mut t = Tags::with_capacity(n.min(r.remaining()), 0);
    for _ in 0..n {
        let k = r.str_ref()?;
        let v = r.str_ref()?;
        t.push(k, v);
    }
    Ok(t)
}

/// A rectangle in a record of a sorter: the lower corner and the extents,
/// which are short for most elements.
fn put_rect(w: &mut Writer, r: &Rect) {
    for v in [r.y0, r.x0] {
        w.buf.extend_from_slice(&v.to_le_bytes());
    }
    w.varint(r.y1.wrapping_sub(r.y0) as u64);
    w.varint(r.x1.wrapping_sub(r.x0) as u64);
}

fn get_u32(r: &mut Reader) -> Result<u32> {
    Ok(u32::from_le_bytes(r.take(4)?.try_into()?))
}

fn get_rect(r: &mut Reader) -> Result<Rect> {
    let (y0, x0) = (get_u32(r)?, get_u32(r)?);
    Ok(Rect { y0, x0, y1: y0.wrapping_add(r.varint()? as u32), x1: x0.wrapping_add(r.varint()? as u32) })
}

pub(crate) fn split_key(k: &[u8]) -> Result<(Cell, Id)> {
    if k.len() != 13 {
        bail!("corrupt chunk record key");
    }
    Ok((Cell::from_bytes(&k[..5]), u64::from_be_bytes(k[5..].try_into()?)))
}

pub(crate) fn node_record(n: &Node) -> Vec<u8> {
    let mut w = Writer::new();
    w.buf.extend_from_slice(&n.pos.y.to_le_bytes());
    w.buf.extend_from_slice(&n.pos.x.to_le_bytes());
    put_tags(&mut w, &n.tags);
    w.buf
}

/// `node_record` from the parts of a node; `tags` sorted as in `Tags`.
fn put_node_record(w: &mut Writer, pos: Pt, tags: &[(&str, &str)]) {
    w.buf.extend_from_slice(&pos.y.to_le_bytes());
    w.buf.extend_from_slice(&pos.x.to_le_bytes());
    w.varint(tags.len() as u64);
    for (k, v) in tags {
        w.str(k);
        w.str(v);
    }
}

/// A node and its meta data from a record of the data sorter (see `meta_behind`).
fn node_from(k: &[u8], v: &[u8]) -> Result<(Node, Option<MetaRec>)> {
    let (cell, id) = split_key(k)?;
    let mut r = Reader::new(v);
    let y = get_u32(&mut r)?;
    let x = get_u32(&mut r)?;
    let node = Node { id, pos: Pt { y, x }, tags: get_tags(&mut r)?, expires: NOW };
    Ok((node, meta_behind(cell, id, &mut r)?))
}

pub(crate) fn way_record(w: &Way) -> Vec<u8> {
    let mut o = Writer::new();
    put_way(&mut o, w);
    o.buf
}

fn put_way(o: &mut Writer, w: &Way) {
    o.varint(w.idx as u64);
    o.varint(w.missing as u64 | (w.bbox.is_empty() as u64) << 1);
    if !w.bbox.is_empty() {
        put_rect(o, &w.bbox);
    }
    o.varint(w.nodes.len() as u64);
    let mut p = 0i64;
    for &n in &w.nodes {
        o.zigzag((n as i64).wrapping_sub(p));
        p = n as i64;
    }
    put_tags(o, &w.tags);
}

fn way_from(k: &[u8], v: &[u8]) -> Result<(Way, Option<MetaRec>)> {
    let (cell, id) = split_key(k)?;
    let mut r = Reader::new(v);
    let idx = r.varint()? as u32;
    let flags = r.varint()?;
    let bbox = if flags & 2 != 0 { Rect::EMPTY } else { get_rect(&mut r)? };
    let n = r.varint()? as usize;
    let mut nodes = Vec::with_capacity(n.min(r.remaining()));
    let mut p = 0i64;
    for _ in 0..n {
        p = p.wrapping_add(r.zigzag()?);
        nodes.push(p as Id);
    }
    let way = Way { id, nodes, tags: get_tags(&mut r)?, bbox, idx, missing: flags & 1 != 0, expires: NOW };
    Ok((way, meta_behind(cell, id, &mut r)?))
}

pub(crate) fn rel_record(rel: &Relation) -> Vec<u8> {
    let mut o = Writer::new();
    put_rel(&mut o, rel);
    o.buf
}

fn put_rel(o: &mut Writer, rel: &Relation) {
    o.varint(rel.idx as u64);
    o.varint(rel.spatial as u64 | (rel.bbox.is_empty() as u64) << 1);
    if !rel.bbox.is_empty() {
        put_rect(o, &rel.bbox);
    }
    o.varint(rel.members.len() as u64);
    for m in &rel.members {
        o.varint(m.mtype.code() as u64);
        o.varint(m.id);
        o.str(&m.role);
    }
    put_tags(o, &rel.tags);
}

fn rel_from(k: &[u8], v: &[u8]) -> Result<(Relation, Option<MetaRec>)> {
    let (cell, id) = split_key(k)?;
    let mut r = Reader::new(v);
    let idx = r.varint()? as u32;
    let flags = r.varint()?;
    let bbox = if flags & 2 != 0 { Rect::EMPTY } else { get_rect(&mut r)? };
    let n = r.varint()? as usize;
    let mut members = Vec::with_capacity(n.min(r.remaining()));
    for _ in 0..n {
        let t = r.varint()?;
        if t > 2 {
            bail!("corrupt relation record");
        }
        let mid = r.varint()?;
        members.push(Member { mtype: ElemType::from_code(t as u8), id: mid, role: r.str_ref()?.into() });
    }
    let rel = Relation { id, members, tags: get_tags(&mut r)?, bbox, idx, spatial: flags & 1 != 0, expires: NOW };
    Ok((rel, meta_behind(cell, id, &mut r)?))
}

pub fn area_record(a: &Area) -> Vec<u8> {
    let mut o = Writer::new();
    o.varint(a.idx as u64);
    o.varint(a.bbox.is_empty() as u64);
    if !a.bbox.is_empty() {
        put_rect(&mut o, &a.bbox);
    }
    o.varint(a.used.len() as u64);
    for &u in &a.used {
        o.varint(u as u64);
    }
    put_tags(&mut o, &a.tags);
    o.buf
}

pub fn area_from(k: &[u8], v: &[u8]) -> Result<Area> {
    let (_, id) = split_key(k)?;
    let mut r = Reader::new(v);
    let idx = r.varint()? as u32;
    let bbox = if r.varint()? != 0 { Rect::EMPTY } else { get_rect(&mut r)? };
    let n = r.varint()? as usize;
    let mut used = Vec::with_capacity(n.min(r.remaining()));
    for _ in 0..n {
        used.push(r.varint()? as u32);
    }
    Ok(Area { id, tags: get_tags(&mut r)?, used, idx, bbox })
}

fn put_meta_record(o: &mut Writer, m: &Meta) {
    o.varint(m.version as u64);
    o.zigzag(m.timestamp);
    o.varint(m.changeset);
    o.varint(m.uid as u64);
}

/// Changelog record key: kind(1) stamp(8) id(8).
fn change_record(kind: Kind, timestamp: i64, id: Id) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = kind as u8;
    k[1..9].copy_from_slice(&stamp_of(timestamp).to_be_bytes());
    k[9..].copy_from_slice(&id.to_be_bytes());
    k
}

/// The meta data that follows the element in the value of a record of the
/// data sorter (`put_meta_record`, at least four bytes), if it has any.
fn meta_behind(cell: Cell, id: Id, r: &mut Reader) -> Result<Option<MetaRec>> {
    if r.at_end() {
        return Ok(None);
    }
    let meta = Meta { version: r.varint()? as u32, timestamp: r.zigzag()?, changeset: r.varint()?, uid: r.varint()? as u32 };
    if !r.at_end() {
        bail!("corrupt data record");
    }
    Ok(Some(MetaRec { cell, id, meta }))
}

/// Tag index record key of one tag of an element.
pub fn tag_record(k: &str, v: &str, cell: Cell, id: Id) -> Vec<u8> {
    let mut key = Vec::with_capacity(k.len() + v.len() + 15);
    put_tag_record(&mut key, k, v, cell, id);
    key
}

/// `tag_record` in place of the content of `key`: the prefix of the tag
/// (as `store::tag_prefix`), the cell and the id.
fn put_tag_record(key: &mut Vec<u8>, k: &str, v: &str, cell: Cell, id: Id) {
    key.clear();
    extend_tag_record(key, k, v, cell, id);
}

/// `tag_record` appended to `key`.
fn extend_tag_record(key: &mut Vec<u8>, k: &str, v: &str, cell: Cell, id: Id) {
    index_part(k, key);
    key.push(0);
    index_part(v, key);
    key.push(0);
    key.extend_from_slice(&cell.to_bytes());
    key.extend_from_slice(&id.to_be_bytes());
}

// ---------------------------------------------------------------------------
// Numbers by element id.

/// Records per block of an id table: a lookup reads half a block on average.
const ID_BLOCK: usize = 16;
/// Blocks per group, the unit of the in-memory index.
const ID_GROUP: usize = 256;

/// Threads for batched lookups in the id tables (see `IdTable::get_many`),
/// at least; up to twice as many with a larger budget (`set_batch_threads`).
pub(crate) const LOOKUP_THREADS: usize = 8;

/// Threads of the batch pool, as set before it is first used.
static BATCH_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(LOOKUP_THREADS);

/// Size the batch pool for a memory budget, if it is not running yet. The
/// encoding of the ways is bound by the node lookups, each a few cache
/// misses in a row, and scales with the threads (Germany: ways read in 18
/// instead of 25 s with 16 threads), but every thread costs memory (~20-40
/// MB measured per thread, ~300 MB at m128 where that is a large part of
/// the peak): one per 64 MB, 8 threads up to a budget of 512 MB, 16 from 1
/// GB on. The pool is process-wide: the first `Loader` (or the first lookup
/// before any) fixes its size.
fn set_batch_threads(memory: usize) {
    BATCH_THREADS.store((memory / (64 << 20)).clamp(LOOKUP_THREADS, 2 * LOOKUP_THREADS), std::sync::atomic::Ordering::Relaxed);
}

/// The pool of the steps taken once per batch of ways or relations. The
/// lookups mostly wait for memory or the disk: more threads than a small
/// default pool has keep more reads in flight. And a large default pool is
/// no place for the many short parallel steps of the batches: on 96
/// threads, waking the pool for each of them took a quarter more CPU time
/// and made the lookups slower.
fn batch_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| rayon::ThreadPoolBuilder::new().num_threads(BATCH_THREADS.load(std::sync::atomic::Ordering::Relaxed)).build().ok()).as_ref()
}

/// Run `f` in the batch pool.
fn in_batch_pool<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    match batch_pool() {
        Some(p) => p.install(f),
        None => f(),
    }
}

/// Runs of a batch encoded at once (`Loader::flush_ways`,
/// `Loader::flush_relations`): two per thread of the batch pool, so that
/// the slowest run of a group does not leave the others idle for long.
fn runs_at_once() -> usize {
    2 * batch_pool().map_or(1, |p| p.current_num_threads())
}

/// `N` numbers by element id, in a file of records sorted by id, with an
/// in-memory index of groups (first id, place in the file). Space follows
/// the number of ids, not the largest id (OSM ids of a region are spread
/// over the whole id range), and the records are packed: a group is the
/// number of its blocks (4 bytes), per block the offset of its first id to
/// that of the group and where the block starts behind these heads (4 bytes
/// each), and the blocks. A block holds up to `ID_BLOCK` records as
/// varints: the numbers of the first one, then per record the id as the
/// difference to the id before less one, and each number as it is or, for
/// the columns in `delta`, as the difference to the record before (elements
/// with ids in a row tend to lie side by side). Ids are expected in
/// ascending order, as in sorted OSM files; otherwise they are sorted on
/// disk when the table is frozen.
pub(crate) struct IdTable<const N: usize> {
    path: PathBuf,
    tmp: PathBuf,
    /// Bit per column stored as a difference.
    delta: u32,
    out: Option<BufWriter<File>>,
    records: u64,
    /// Bytes of the groups written.
    written: u64,
    index: Vec<(u64, u64)>,
    /// The group being filled: the heads of its blocks and the blocks.
    heads: Vec<(u32, u32)>,
    blocks: Writer,
    block_len: usize,
    last: Option<u64>,
    prev: [u64; N],
    unsorted: Option<Sorter>,
    map: Option<Mmap>,
}

/// A varint of an id table at `*pos`.
#[inline]
fn id_varint(buf: &[u8], pos: &mut usize) -> u64 {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = buf[*pos];
        *pos += 1;
        v |= ((b & 0x7f) as u64) << (shift & 63);
        if b < 0x80 {
            return v;
        }
        shift += 7;
    }
}

impl<const N: usize> IdTable<N> {
    pub(crate) fn create(tmp: &Path, name: &str, delta: u32) -> Result<Self> {
        let path = tmp.join(format!("{name}.bin"));
        let f = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(IdTable { path, tmp: tmp.to_path_buf(), delta, out: Some(BufWriter::with_capacity(1 << 20, f)), records: 0, written: 0, index: Vec::new(), heads: Vec::new(), blocks: Writer::new(), block_len: 0, last: None, prev: [0; N], unsorted: None, map: None })
    }

    /// The numbers of a record as the value of a sorter record.
    fn value(v: &[u64; N]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    pub(crate) fn push(&mut self, id: Id, v: &[u64; N]) -> Result<()> {
        // Records are only written out when a group ends, so a push after
        // `freeze` would otherwise be lost without an error.
        if self.out.is_none() {
            bail!("id table is frozen");
        }
        if let Some(s) = &mut self.unsorted {
            return s.push(&id.to_be_bytes(), &Self::value(v));
        }
        if self.last.is_some_and(|l| id <= l) {
            let mut s = Sorter::new(&self.tmp, "ids-unsorted", 64 << 20);
            s.push(&id.to_be_bytes(), &Self::value(v))?;
            self.unsorted = Some(s);
            return Ok(());
        }
        self.append(id, v)
    }

    fn append(&mut self, id: Id, v: &[u64; N]) -> Result<()> {
        let full = self.block_len >= ID_BLOCK;
        let new_group = match self.index.last() {
            None => true,
            Some(&(base, _)) => (full && self.heads.len() >= ID_GROUP) || id - base > u32::MAX as u64,
        };
        if new_group {
            self.end_group()?;
            self.index.push((id, self.written));
        }
        if new_group || full {
            let base = self.index.last().unwrap().0;
            self.heads.push(((id - base) as u32, self.blocks.buf.len() as u32));
            v.iter().for_each(|&x| self.blocks.varint(x));
            self.block_len = 0;
        } else {
            self.blocks.varint(id - self.last.map_or(id, |l| l + 1));
            for (c, (&x, &p)) in v.iter().zip(&self.prev).enumerate() {
                if self.delta >> c & 1 != 0 { self.blocks.zigzag(x.wrapping_sub(p) as i64) } else { self.blocks.varint(x) }
            }
        }
        self.records += 1;
        self.block_len += 1;
        self.last = Some(id);
        self.prev = *v;
        Ok(())
    }

    /// Write the group being filled.
    fn end_group(&mut self) -> Result<()> {
        if self.heads.is_empty() {
            return Ok(());
        }
        let out = self.out.as_mut().context("id table is frozen")?;
        out.write_all(&(self.heads.len() as u32).to_le_bytes())?;
        for (id, at) in self.heads.drain(..) {
            out.write_all(&id.to_le_bytes())?;
            out.write_all(&at.to_le_bytes())?;
            self.written += 8;
        }
        out.write_all(&self.blocks.buf)?;
        self.written += 4 + self.blocks.buf.len() as u64;
        self.blocks.buf.clear();
        Ok(())
    }

    /// Finish writing; lookups work from now on.
    pub(crate) fn freeze(&mut self) -> Result<()> {
        if self.out.is_none() {
            return Ok(());
        }
        self.end_group()?;
        let file = self.out.take().unwrap().into_inner().map_err(|e| e.into_error())?;
        // Not synced: the file does not outlive the process that needs it,
        // and what of it is not yet on disk when it is removed need not be
        // written at all.
        drop(file);
        if let Some(mut s) = self.unsorted.take() {
            // Feed the records written so far to the sorter, then rewrite.
            let data = std::fs::read(&self.path)?;
            let view = IdView::<N> { map: &data, index: &self.index, delta: self.delta };
            for g in 0..self.index.len() {
                for b in 0..view.group(g).0.len() / 8 {
                    let mut c = view.block(g, b);
                    loop {
                        s.push(&c.id.to_be_bytes(), &Self::value(&c.v))?;
                        if !c.step(self.delta) {
                            break;
                        }
                    }
                }
            }
            drop(data);
            self.out = Some(BufWriter::with_capacity(1 << 20, File::create(&self.path)?));
            (self.records, self.written, self.last) = (0, 0, None);
            self.index.clear();
            let mut m = s.finish()?;
            while let Some((k, v)) = m.next()? {
                let id = u64::from_be_bytes(k.try_into()?);
                if self.last != Some(id) {
                    let mut numbers = [0u64; N];
                    for (x, b) in numbers.iter_mut().zip(v.chunks_exact(8)) {
                        *x = u64::from_le_bytes(b.try_into()?);
                    }
                    self.append(id, &numbers)?;
                }
            }
            return self.freeze();
        }
        let f = File::open(&self.path)?;
        if self.records > 0 {
            self.map = Some(unsafe { Mmap::map(&f)? });
        }
        Ok(())
    }

    fn view(&self) -> Option<IdView<'_, N>> {
        Some(IdView { map: self.map.as_ref()?, index: &self.index, delta: self.delta })
    }

    /// Values of many ids at once, in the order of `ids`. The ids are looked
    /// up in sorted order, in parallel ranges, so the reads go forward through
    /// the file: one at a time, each lookup in a table larger than memory is
    /// a random read (the planet node table is some 60 GB).
    pub(crate) fn get_many<T: Copy + Send>(&self, ids: Vec<Id>, decode: impl Fn(&[u64; N]) -> T + Sync) -> Vec<Option<T>> {
        let decode = &decode;
        in_batch_pool(|| self.get_many_in(ids, decode))
    }

    fn get_many_in<T: Copy + Send>(&self, ids: Vec<Id>, decode: impl Fn(&[u64; N]) -> T + Sync) -> Vec<Option<T>> {
        use rayon::prelude::*;
        let mut out = vec![None; ids.len()];
        let Some(view) = self.view() else { return out };
        assert!(ids.len() <= u32::MAX as usize, "too many lookups at once");
        // (id, place in `ids` and `out`), sorted by id.
        let mut refs: Vec<(Id, u32)> = ids.iter().enumerate().map(|(slot, &id)| (id, slot as u32)).collect();
        drop(ids);
        refs.par_sort_unstable();
        let decode = &decode;
        let found: Vec<Option<T>> = refs
            .par_chunks(1 << 14)
            .flat_map_iter(|part| {
                let mut values = Vec::with_capacity(part.len());
                view.find(part.iter().map(|r| r.0), |v| values.push(v.map(decode)));
                values
            })
            .collect();
        for (&(_, slot), v) in refs.iter().zip(found) {
            out[slot as usize] = v;
        }
        out
    }
}

impl<const N: usize> IdTable<N> {
    /// `get_many` for the few ids of a run of elements, on the calling
    /// thread: the values of `ids` go to `out`, in their order. `refs` is a
    /// buffer for the ids sorted, so that the lookups of the run go forward
    /// through the file. Each id is sorted with its place in the run in
    /// its low bits: one word instead of an (id, place) pair, half the
    /// memory to sort and a plain integer compare (the sort took a third of
    /// the lookup time before, now a sixth).
    fn get_into<T>(&self, ids: impl Iterator<Item = Id>, refs: &mut Vec<u64>, out: &mut Vec<Option<T>>, decode: impl Fn(&[u64; N]) -> T) {
        refs.clear();
        refs.extend(ids);
        out.clear();
        out.resize_with(refs.len(), || None);
        let Some(view) = self.view() else { return };
        let bits = usize::BITS - refs.len().saturating_sub(1).leading_zeros();
        if bits > 0 && refs.iter().any(|&id| id >> (64 - bits) != 0) {
            // Ids too large to share a word with their place (none in OSM
            // data: node ids are below 2^34, a run has far fewer than 2^30
            // references).
            let mut pairs: Vec<(Id, u32)> = refs.iter().enumerate().map(|(slot, &id)| (id, slot as u32)).collect();
            pairs.sort_unstable();
            let mut at = 0;
            view.find(pairs.iter().map(|p| p.0), |v| {
                out[pairs[at].1 as usize] = v.map(&decode);
                at += 1;
            });
            return;
        }
        for (slot, id) in refs.iter_mut().enumerate() {
            *id = *id << bits | slot as u64;
        }
        refs.sort_unstable();
        let (mut at, mask) = (0, (1u64 << bits) - 1);
        view.find(refs.iter().map(|&r| r >> bits), |v| {
            out[(refs[at] & mask) as usize] = v.map(&decode);
            at += 1;
        });
    }
}

/// The lookup side of a frozen `IdTable`, shareable between threads.
#[derive(Clone, Copy)]
struct IdView<'a, const N: usize> {
    map: &'a [u8],
    index: &'a [(u64, u64)],
    delta: u32,
}

/// The records of a block of an id table, one after the other.
struct IdCursor<'a, const N: usize> {
    block: &'a [u8],
    pos: usize,
    id: Id,
    v: [u64; N],
    /// The ids of the block are below this one.
    end: Id,
}

impl<const N: usize> IdCursor<'_, N> {
    /// Go to the next record; false at the end of the block.
    #[inline]
    fn step(&mut self, delta: u32) -> bool {
        if self.pos >= self.block.len() {
            return false;
        }
        self.id += id_varint(self.block, &mut self.pos) + 1;
        for (c, x) in self.v.iter_mut().enumerate() {
            let n = id_varint(self.block, &mut self.pos);
            *x = if delta >> c & 1 != 0 { x.wrapping_add(((n >> 1) as i64 ^ -((n & 1) as i64)) as u64) } else { n };
        }
        true
    }
}

impl<'a, const N: usize> IdView<'a, N> {
    /// The heads of the blocks of group `g` and its blocks.
    fn group(&self, g: usize) -> (&'a [u8], &'a [u8]) {
        let at = self.index[g].1 as usize;
        let end = self.index.get(g + 1).map_or(self.map.len(), |n| n.1 as usize);
        let heads = u32::from_le_bytes(self.map[at..at + 4].try_into().unwrap()) as usize * 8;
        self.map[at + 4..end].split_at(heads)
    }

    /// Block `b` of group `g`, at its first record.
    fn block(&self, g: usize, b: usize) -> IdCursor<'a, N> {
        let (heads, blocks) = self.group(g);
        let head = |b: usize| heads.get(b * 8..b * 8 + 8).map(|h| (u32::from_le_bytes(h[..4].try_into().unwrap()), u32::from_le_bytes(h[4..].try_into().unwrap()) as usize));
        let (base, (id, start)) = (self.index[g].0, head(b).expect("block of an id table"));
        let (end, stop) = match head(b + 1) {
            Some((id, start)) => (base + id as u64, start),
            None => (self.index.get(g + 1).map_or(u64::MAX, |n| n.0), blocks.len()),
        };
        let mut c = IdCursor { block: &blocks[start..stop], pos: 0, id: base + id as u64, v: [0; N], end };
        for x in &mut c.v {
            *x = id_varint(c.block, &mut c.pos);
        }
        c
    }

    /// Look up `ids` (best sorted) and call `found` with the numbers of
    /// each, in their order. The block of an id is found in the index and
    /// in the heads of its group, which ids in a row share, and then read
    /// up to the id; an id of the block read before goes on from where that
    /// stopped.
    fn find(&self, ids: impl IntoIterator<Item = Id>, mut found: impl FnMut(Option<&[u64; N]>)) {
        let mut cur: Option<IdCursor<'a, N>> = None;
        let mut g = 0;
        for id in ids {
            if !cur.as_ref().is_some_and(|c| c.id <= id && id < c.end) {
                let within = |g: usize| self.index[g].0 <= id && self.index.get(g + 1).is_none_or(|n| id < n.0);
                if g >= self.index.len() || !within(g) {
                    match self.index.partition_point(|n| n.0 <= id) {
                        0 => {
                            found(None);
                            continue;
                        }
                        p => g = p - 1,
                    }
                }
                let off = id - self.index[g].0;
                if off > u32::MAX as u64 {
                    found(None);
                    continue;
                }
                // The last block that starts at or before the id.
                let heads = self.group(g).0;
                let (mut b, mut n) = (0, heads.len() / 8);
                while n > 1 {
                    let half = n / 2;
                    let first = u32::from_le_bytes(heads[(b + half) * 8..(b + half) * 8 + 4].try_into().unwrap());
                    b = if first as u64 <= off { b + half } else { b };
                    n -= half;
                }
                cur = Some(self.block(g, b));
            }
            let c = cur.as_mut().unwrap();
            while c.id < id && c.step(self.delta) {}
            found((c.id == id).then_some(&c.v));
        }
    }
}

impl<const N: usize> IdTable<N> {
    /// Remove the file; no lookups from now on.
    fn release(&mut self) {
        self.map = None;
        self.out = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

impl<const N: usize> Drop for IdTable<N> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Node positions (y, x).
struct Locations(IdTable<2>);

impl Locations {
    fn set(&mut self, id: Id, p: Pt) -> Result<()> {
        self.0.push(id, &[p.y as u64, p.x as u64])
    }

    /// `set` for the positions of a block of nodes: id(8) y(4) x(4), little
    /// endian.
    fn set_all(&mut self, records: &[u8]) -> Result<()> {
        for r in records.chunks_exact(16) {
            let u = |i: usize| u32::from_le_bytes(r[i..i + 4].try_into().unwrap()) as u64;
            self.0.push(u64::from_le_bytes(r[..8].try_into().unwrap()), &[u(8), u(12)])?;
        }
        Ok(())
    }

    fn decode(v: &[u64; 2]) -> Pt {
        Pt { y: v[0] as u32, x: v[1] as u32 }
    }

    fn get_many(&self, ids: Vec<Id>) -> Vec<Option<Pt>> {
        self.0.get_many(ids, Self::decode)
    }
}

/// Way bounding boxes, C++ indexes and completeness: the lower corner, the
/// extent in y with the completeness as its lowest bit, the extent in x,
/// and the index.
struct WayBoxes(IdTable<5>);

impl WayBoxes {
    /// The columns that follow those of the way before: corner and index.
    const DELTA: u32 = 0b10011;

    fn set(&mut self, id: Id, bbox: &Rect, idx: u32, complete: bool) -> Result<()> {
        let (h, w) = (bbox.y1.wrapping_sub(bbox.y0), bbox.x1.wrapping_sub(bbox.x0));
        self.0.push(id, &[bbox.y0 as u64, bbox.x0 as u64, (h as u64) << 1 | complete as u64, w as u64, idx as u64])
    }

    fn decode(v: &[u64; 5]) -> (Rect, u32, bool) {
        let (y0, x0) = (v[0] as u32, v[1] as u32);
        (Rect { y0, x0, y1: y0.wrapping_add((v[2] >> 1) as u32), x1: x0.wrapping_add(v[3] as u32) }, v[4] as u32, v[2] & 1 != 0)
    }

    fn get_many(&self, ids: Vec<Id>) -> Vec<Option<(Rect, u32, bool)>> {
        self.0.get_many(ids, Self::decode)
    }
}

// ---------------------------------------------------------------------------
// Records made ahead of their pushes.

/// What a run of ways or relations of a batch gives to the sorters and to
/// the way boxes. The runs are encoded in parallel (`Loader::flush_ways`,
/// `Loader::flush_relations`); the sorters of the phase then take their
/// records (`Stores::store`).
#[derive(Default)]
struct Encoded {
    data: RecordBuf,
    ids: RecordBuf,
    tags: RecordBuf,
    pending: RecordBuf,
    members: RecordBuf,
    changes: RecordBuf,
    boxes: Vec<(Id, Rect, u32, bool)>,
    /// The newest timestamp, and the users with the name each had last.
    max_timestamp: i64,
    users: Vec<(u32, Option<String>)>,
    /// Where in the run a user was seen last.
    seen: rustc_hash::FxHashMap<u32, usize>,
    /// Buffers for a value and a key.
    scratch: Writer,
    key: Vec<u8>,
    /// Lookups of the run (`IdTable::get_into`) and the node positions found.
    lookups: Vec<u64>,
    pos: Vec<Option<Pt>>,
}

impl Encoded {
    /// Empty, with the buffers it has.
    fn clear(&mut self) {
        for r in [&mut self.data, &mut self.ids, &mut self.tags, &mut self.pending, &mut self.members, &mut self.changes] {
            r.0.clear();
        }
        self.boxes.clear();
        self.max_timestamp = 0;
        self.users.clear();
        self.seen.clear();
    }

    /// The records of sorter `part`: ids, data, tags (as in `Stores::store`).
    fn part(&self, part: usize) -> &RecordBuf {
        [&self.ids, &self.data, &self.tags][part]
    }

    /// The records of `Loader::add_common` for the element at `at` in its
    /// run; `value` writes the value of its data record.
    #[allow(clippy::too_many_arguments)]
    fn element(&mut self, opts: &BulkOptions, kind: Kind, at: usize, cell: Cell, id: Id, tags: &Tags, meta: Option<&Meta>, value: impl FnOnce(&mut Writer)) {
        self.scratch.buf.clear();
        value(&mut self.scratch);
        self.ids.push(&id.to_be_bytes(), &cell.to_bytes());
        for (k, v) in tags.iter() {
            put_tag_record(&mut self.key, k, v, cell, id);
            self.tags.push(&self.key, &[]);
        }
        if let Some(m) = meta {
            self.max_timestamp = self.max_timestamp.max(m.timestamp);
            if opts.attic {
                self.changes.push(&change_record(kind, m.timestamp, id), &[]);
            }
            if opts.meta {
                put_meta_record(&mut self.scratch, m);
                self.seen.insert(m.uid, at);
            }
        }
        self.data.push(&chunk_key(cell, id), &self.scratch.buf);
    }

    /// Note the users of a finished run. The last name seen wins, so one
    /// name per user and run is enough; the other names are freed.
    fn users_of<T>(&mut self, run: &mut [(T, Option<Meta>, Option<String>)]) {
        for (&uid, &at) in &self.seen {
            self.users.push((uid, run[at].2.take()));
        }
        run.iter_mut().for_each(|(.., user)| *user = None);
    }
}

/// Ways encoded by one thread at a time (`Loader::flush_ways`).
const WAYS_AT_ONCE: usize = 1024;
/// Relations encoded by one thread at a time (`Loader::flush_relations`).
const RELATIONS_AT_ONCE: usize = 64;
/// Node references of a batch of ways at most: about what the decoders
/// read ahead (`pbf::read_blocks`, 16 blobs of ~67 K references on
/// Germany) while a batch is encoded, so that they are not idle half the
/// time. The lookups are made per run, so a larger batch does not read
/// faster.
const WAY_BATCH_MAX: usize = 1 << 20;

// ---------------------------------------------------------------------------
// Node blocks of a PBF file: the records of the sorters are made on the
// threads that decode the blocks.

/// Records for one sorter, back to back, in the form of its buffer
/// (`sorter::put_record`): the sorter takes them as they are.
#[derive(Default)]
struct RecordBuf(Vec<u8>);

/// Spare buffers of node blocks. A buffer is filled on a decoding thread and
/// emptied on another one; handed back and used again, it is memory that
/// stays in use, where a buffer freed by another thread than its own would
/// wait in the allocator for that thread, and a new one be allocated.
#[derive(Default)]
struct Buffers(Mutex<Vec<Vec<u8>>>);

impl Buffers {
    /// Spare buffers kept: about what the blocks in flight take.
    const KEEP: usize = 64;

    fn get(&self) -> Vec<u8> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default()
    }

    fn put(&self, mut b: Vec<u8>) {
        b.clear();
        let mut spare = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < Self::KEEP && b.capacity() > 0 {
            spare.push(b);
        }
    }

    /// Free the spare buffers: the sorter threads are through (`stop_feed`).
    fn release(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
    }
}

impl RecordBuf {
    fn push(&mut self, key: &[u8], value: &[u8]) {
        crate::sorter::put_record(&mut self.0, key, value);
    }

    fn feed(&self, sorter: &mut Sorter) -> Result<()> {
        sorter.push_block(&self.0)
    }
}

/// The nodes of one block, encoded as `Loader::add` stores a node.
#[derive(Default)]
struct NodeBlock {
    count: usize,
    /// The first node, for error messages.
    first: Id,
    max_timestamp: i64,
    /// Positions in file order: id(8) y(4) x(4), as `Locations::set_all`
    /// takes them.
    locations: Vec<u8>,
    /// Data records with the meta data behind the node (`Loader::add_common`).
    data: RecordBuf,
    ids: RecordBuf,
    tags: RecordBuf,
    changes: RecordBuf,
    /// The last name of every uid of the block.
    users: Vec<(u32, String)>,
}

/// A decoded block of a PBF file on its way to the loader.
enum PbfBlock {
    Nodes(NodeBlock),
    /// A block with ways or relations.
    Changes(Vec<Change>),
}

/// Decode a block for `Loader::read_pbf` (on a decoding thread).
fn pbf_block(block: &osmpbf::PrimitiveBlock, with_meta: bool, attic: bool, buffers: &Buffers) -> Result<PbfBlock> {
    let mut b = NodeBlock::default();
    let mut w = Writer::new();
    let mut key = Vec::new();
    let mut users: rustc_hash::FxHashMap<u32, String> = Default::default();
    // Uid and name (address in the string table) of the node before: mappers
    // upload many nodes in a row.
    let mut last_user: (u32, *const u8, usize) = (u32::MAX, std::ptr::null(), 0);
    let only_nodes = pbf::for_each_node(block, |id, pos, tags, meta, user| {
        if b.count == 0 {
            // Spare buffers for a block of nodes only: the other blocks would take them for nothing.
            b = NodeBlock { first: id, locations: buffers.get(), data: RecordBuf(buffers.get()), ids: RecordBuf(buffers.get()), tags: RecordBuf(buffers.get()), ..Default::default() };
        }
        b.count += 1;
        b.locations.extend_from_slice(&id.to_le_bytes());
        b.locations.extend_from_slice(&pos.y.to_le_bytes());
        b.locations.extend_from_slice(&pos.x.to_le_bytes());
        let cell = Cell::tile(crate::geo::tile_of(pos));
        w.buf.clear();
        put_node_record(&mut w, pos, tags);
        b.ids.push(&id.to_be_bytes(), &cell.to_bytes());
        for (k, v) in tags {
            put_tag_record(&mut key, k, v, cell, id);
            b.tags.push(&key, &[]);
        }
        if let Some(m) = meta {
            b.max_timestamp = b.max_timestamp.max(m.timestamp);
            if attic {
                b.changes.push(&change_record(Kind::Node, m.timestamp, id), &[]);
            }
            if with_meta {
                put_meta_record(&mut w, &m);
                let name = user.unwrap_or("");
                if last_user != (m.uid, name.as_ptr(), name.len()) {
                    last_user = (m.uid, name.as_ptr(), name.len());
                    match users.get_mut(&m.uid) {
                        Some(n) if n != name => *n = name.to_string(),
                        Some(_) => {}
                        None => {
                            users.insert(m.uid, name.to_string());
                        }
                    }
                }
            }
        }
        b.data.push(&chunk_key(cell, id), &w.buf);
        Ok(())
    })?;
    if !only_nodes {
        return Ok(PbfBlock::Changes(pbf::block_changes(block, false)?));
    }
    b.users = users.into_iter().collect();
    Ok(PbfBlock::Nodes(b))
}

/// The sorters of the node or way phase while its elements arrive, each on
/// a thread of its own that pushes the records of the blocks: with one
/// thread for everything, the pushes and the runs written in between (the
/// thread waits for each) limited the reading of the nodes and the ways.
struct Feed {
    queue: Arc<FeedQueue>,
    /// Data, ids, tags.
    threads: Vec<JoinHandle<(Sorter, Result<()>)>>,
    ids: Option<JoinHandle<(IdLane, Result<()>)>>,
}

/// A loader given up with an error in the middle of a phase: the sorter
/// threads end instead of waiting for records for ever, and have let go of
/// their run files (and the id lane of its queue to the writing thread)
/// when the caller goes on.
impl Drop for Feed {
    fn drop(&mut self) {
        self.queue.end(true);
        if let Some(thread) = self.ids.take() {
            let _ = thread.join();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// The thread of a lane of the feed: `feed` gives the records queued for
/// `lane` to `sink` (a sorter or the id lane), which it returns at the end.
fn spawn_lane<S: Send + 'static>(queue: &Arc<FeedQueue>, buffers: &Arc<Buffers>, lane: usize, mut sink: S, feed: fn(&mut S, &RecordBuf) -> Result<()>) -> std::io::Result<JoinHandle<(S, Result<()>)>> {
    let (lanes, buffers) = (queue.clone(), buffers.clone());
    std::thread::Builder::new().name("import-sorter".into()).spawn(move || {
        let mut guard = LaneGuard(&lanes, false);
        while let Some(records) = lanes.pop(lane) {
            if let Err(e) = feed(&mut sink, &records) {
                return (sink, Err(e));
            }
            buffers.put(records.0);
        }
        guard.1 = true;
        (sink, Ok(()))
    })
}

/// Records waiting for the sorter threads, a queue per thread. The limit is
/// on the bytes of all queues together: while a sorter writes a run, its
/// queue takes the whole allowance and the other sorters go on, to write
/// their runs at the same time; with a limit per queue they would run dry
/// behind the one that is busy.
struct FeedQueue {
    state: Mutex<FeedState>,
    /// Records arrived, or the feed ended.
    filled: Condvar,
    /// Records were taken, or a thread failed.
    drained: Condvar,
    limit: usize,
}

#[derive(Default)]
struct FeedState {
    queues: [VecDeque<RecordBuf>; 3],
    bytes: usize,
    /// No more records come.
    done: bool,
    /// A sorter thread ended with an error: nothing is taken any more.
    failed: bool,
}

impl FeedQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, FeedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue the records of a block, waiting while the queues are full;
    /// false if a sorter thread failed.
    fn push(&self, records: [RecordBuf; 3], spare: &Buffers) -> bool {
        let mut st = self.lock();
        while st.bytes >= self.limit && !st.failed {
            st = self.drained.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.failed {
            return false;
        }
        for (lane, r) in records.into_iter().enumerate() {
            if r.0.is_empty() {
                spare.put(r.0);
            } else {
                st.bytes += r.0.len();
                st.queues[lane].push_back(r);
            }
        }
        drop(st);
        self.filled.notify_all();
        true
    }

    /// The next records of a lane; `None` at the end of the feed, or once
    /// it failed (what is queued then is of no use any more).
    fn pop(&self, lane: usize) -> Option<RecordBuf> {
        let mut st = self.lock();
        loop {
            if st.failed {
                return None;
            }
            if let Some(r) = st.queues[lane].pop_front() {
                st.bytes -= r.0.len();
                drop(st);
                self.drained.notify_one();
                return Some(r);
            }
            if st.done {
                return None;
            }
            st = self.filled.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn end(&self, failed: bool) {
        let mut st = self.lock();
        st.done = true;
        st.failed |= failed;
        drop(st);
        self.filled.notify_all();
        self.drained.notify_all();
    }
}

/// Tells the feed that a sorter thread ended early (error or panic), so the
/// reading thread does not wait for room in the queues for ever.
struct LaneGuard<'a>(&'a FeedQueue, bool);

impl Drop for LaneGuard<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0.end(true);
        }
    }
}

/// What `Loader::store` fills, borrowed apart from the lookup files: the
/// encoding of the next group of ways reads them meanwhile (`flush_ways`).
struct Stores<'a> {
    phase: &'a mut Phase,
    ways: &'a mut WayBoxes,
    pending: &'a mut Sorter,
    members: &'a mut Sorter,
    changes: &'a mut Sorter,
    /// The sorter threads of the phase, while they run.
    feed: Option<&'a FeedQueue>,
    buffers: &'a Buffers,
    users: &'a mut rustc_hash::FxHashMap<u32, String>,
    max_timestamp: &'a mut i64,
}

impl Stores<'_> {
    /// Take what encoded elements give to the lookup file and the sorters.
    /// The pushes are copies of whole blocks: a full sorter writes its run
    /// on a thread of its own. While the sorters of the phase run on threads
    /// of their own (the ways), their records are queued for them.
    fn store(&mut self, parts: &mut [Encoded]) -> Result<()> {
        for e in parts.iter_mut() {
            for (id, bbox, idx, complete) in &e.boxes {
                self.ways.set(*id, bbox, *idx, *complete)?;
            }
            *self.max_timestamp = (*self.max_timestamp).max(e.max_timestamp);
            for (uid, name) in e.users.drain(..) {
                note_user(self.users, uid, name.as_deref().unwrap_or(""));
            }
        }
        for e in parts.iter() {
            e.pending.feed(self.pending)?;
            e.members.feed(self.members)?;
            e.changes.feed(self.changes)?;
        }
        if let Some(queue) = self.feed {
            for e in parts.iter_mut() {
                let fresh = || RecordBuf(self.buffers.get());
                let records = [std::mem::replace(&mut e.data, fresh()), std::mem::replace(&mut e.ids, fresh()), std::mem::replace(&mut e.tags, fresh())];
                if !queue.push(records, self.buffers) {
                    bail!("a sorter thread of the import ended early");
                }
            }
            return Ok(());
        }
        let ph = &mut *self.phase;
        parts.iter().try_for_each(|e| ph.ids.feed(e.part(0)))?;
        let sorters = [(1, &mut ph.data), (2, &mut ph.tags)];
        sorters.into_iter().try_for_each(|(part, sorter)| parts.iter().try_for_each(|e| e.part(part).feed(sorter)))
    }
}

/// Note the user name of a uid; the last name seen wins.
fn note_user(users: &mut rustc_hash::FxHashMap<u32, String>, uid: u32, name: &str) {
    match users.get_mut(&uid) {
        Some(n) if n != name => *n = name.to_string(),
        Some(_) => {}
        None => {
            users.insert(uid, name.to_string());
        }
    }
}

// ---------------------------------------------------------------------------
// The loader.

/// Sorters of one element kind.
struct Phase {
    kind: Kind,
    /// Element records with the meta data behind each element (`add_common`):
    /// the element and the meta table have the same keys.
    data: Sorter,
    ids: IdLane,
    tags: Sorter,
}

impl Phase {
    /// Write what the sorters hold to runs, all at once, and wait for it:
    /// they take no memory until their tables are written.
    fn park(&mut self) -> Result<()> {
        for s in [&mut self.data, &mut self.ids.sorter, &mut self.tags] {
            s.park()?;
        }
        for s in [&mut self.data, &mut self.ids.sorter, &mut self.tags] {
            s.parked()?;
        }
        Ok(())
    }
}

pub struct Loader<'d> {
    db: &'d Db,
    pub(crate) app: Appender<'d>,
    opts: BulkOptions,
    /// 0 nodes, 1 ways, 2 relations.
    stage: usize,
    phase: Phase,
    locations: Locations,
    ways: WayBoxes,
    pub(crate) pending: Sorter,
    pub(crate) members: Sorter,
    /// Changelog records: kind(1) stamp(8) id(8).
    pub(crate) changes: Sorter,
    /// Ways and relations waiting for their geometry, which is looked up for a
    /// whole batch at once (see `IdTable::get_many`).
    ways_batch: Vec<(Way, Option<Meta>, Option<String>)>,
    rels_batch: Vec<(Relation, Option<Meta>, Option<String>)>,
    /// Lookups the batch needs, and the limit that starts them.
    batch_refs: usize,
    batch_limit: usize,
    /// User names by uid; the last name seen wins, as in the C++ updater.
    users: rustc_hash::FxHashMap<u32, String>,
    /// The threads that fill the sorters of `phase` with node blocks; while
    /// they run, `phase` holds placeholders (see `stop_feed`).
    feed: Option<Feed>,
    buffers: Arc<Buffers>,
    /// Buffer for record keys and values.
    scratch: Writer,
    /// Buffers of encoded elements, for the next group of runs.
    spare: Vec<Encoded>,
    /// Stream the id index of each kind while it is read (`IdLane`): the
    /// loader's transaction is closed from the first element on.
    pub(crate) stream_ids: bool,
    pub elements: usize,
    pub max_timestamp: i64,
    start: std::time::Instant,
    /// The table writers of the kinds read so far (its threads end when it
    /// is dropped, after the transaction is gone).
    jobs: Jobs,
    /// Disconnected once the node data job is done (`write_phase`).
    node_data: Option<std::sync::mpsc::Receiver<()>>,
    /// Commits that do not sync until `finish` (after `jobs`: a loader given
    /// up syncs again once its writing thread is gone).
    unsynced: crate::store::Unsynced,
}

const STAGES: [Kind; 3] = [Kind::Node, Kind::Way, Kind::Relation];

/// Record bytes of the stretches a data job packs at once, at most
/// (`write_chunks_par`: a stretch is in memory a few times per worker).
const STRETCHES_MAX: usize = 128 << 20;
/// Packing workers of the node and relation data jobs at most; the way data
/// job gets twice as many (ways take the longest to pack).
const PACK_WORKERS_MAX: usize = 8;
/// Cores per packing worker of the node data job: the node and way data
/// jobs run beside the reading of the next kinds.
const PACK_CORES: usize = 12;

/// How the data jobs of `Loader::write_phase` pack their chunks.
struct Packing {
    workers: usize,
    stretch: usize,
    way_workers: usize,
    way_stretch: usize,
    /// The way data job waits for the node data job (`Loader::node_data`).
    gate: bool,
}

impl Packing {
    /// The data jobs were bound by their packing workers, at most 4 and 8
    /// (Germany m1024: each worker 90-100 % busy for the whole job, the
    /// merge, the writer and the machine far from busy; planet m16384:
    /// node data took 1017 s at half the cores). More workers with a larger
    /// budget and more cores, each with a share of the same stretch bytes,
    /// so the stretches in memory stay as they were. A small budget keeps
    /// its two workers.
    fn new(memory: usize) -> Packing {
        // As before: up to 4 workers with a stretch of a sixteenth of the
        // budget each, within these bounds.
        let stretches = (memory / 16).clamp(WINDOW_BYTES, STRETCHES_MAX / 4) * (memory / (64 << 20)).clamp(2, 4);
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        let cap = (cores / PACK_CORES).clamp(4, PACK_WORKERS_MAX);
        let workers = (memory / (64 << 20)).clamp(2, cap);
        let way_workers = 2 * workers;
        // A stretch below the packing window would end mostly in partly
        // filled chunks: fewer workers then.
        let fit = |w: usize| w.min((stretches / WINDOW_BYTES).max(1));
        let (workers, way_workers) = (fit(workers), fit(way_workers));
        // What the way data job holds: its stretches a few times over, the
        // decoded items of the windows and the segments of its runs (Germany
        // m1024: ~1 GB at 128 MB of stretches). It waits for node data when
        // that is more than an eighth of the budget.
        let gate = 6 * stretches > memory / 8;
        Packing { workers, stretch: stretches / workers, way_workers, way_stretch: stretches / way_workers, gate }
    }
}

/// The part of the memory budget that records waiting for the sorter
/// threads of a phase may take (`FeedQueue`), and the most they take
/// with a large budget: the queues sit beside the budgets of the sorters,
/// and a run of a large sorter takes longer to write than any queue lasts.
const FEED_SHARE: usize = 8;
const FEED_MAX: usize = 256 << 20;

impl<'d> Loader<'d> {
    pub fn new(db: &'d Db, opts: BulkOptions) -> Result<Loader<'d>> {
        if !db.is_empty()? {
            bail!("the bulk import needs an empty database");
        }
        std::fs::create_dir_all(&opts.tmp).with_context(|| format!("creating {}", opts.tmp.display()))?;
        // A crash from here on leaves a database marked as incomplete: by the
        // marker file, and by `import_running` once that is committed (synced,
        // for readers of older versions, and after a crash of the process).
        db.begin_import()?;
        let mut txn = db.write()?;
        txn.set_info(IMPORT_RUNNING, "1")?;
        if !opts.meta {
            txn.set_info("meta", "no")?;
        }
        if opts.attic {
            txn.enable_attic()?;
        }
        let mut app = Appender::new(txn);
        app.checkpoint()?;
        let unsynced = db.unsynced()?;
        set_batch_threads(opts.memory);
        let small = opts.memory / 20;
        Ok(Loader {
            db,
            app,
            stage: 0,
            phase: Self::new_phase(&opts, Kind::Node),
            locations: Locations(IdTable::create(&opts.tmp, "node-locations", 0b11)?),
            ways: WayBoxes(IdTable::create(&opts.tmp, "way-boxes", WayBoxes::DELTA)?),
            pending: Sorter::new(&opts.tmp, "pending", small),
            members: Sorter::new(&opts.tmp, "members", small),
            changes: Sorter::new(&opts.tmp, "changes", small),
            ways_batch: Vec::new(),
            rels_batch: Vec::new(),
            batch_refs: 0,
            // About 100 bytes per reference with the lookup state and the
            // elements (Germany: 4 M references held 350-430 MB): 32 M
            // references, about 3 GB, for a 16 GB budget. It sits beside the
            // full budgets of the sorters, and a larger batch does not read
            // faster.
            batch_limit: (opts.memory / 512).max(1 << 16),
            users: Default::default(),
            feed: None,
            buffers: Default::default(),
            scratch: Writer::new(),
            spare: Vec::new(),
            stream_ids: true,
            elements: 0,
            max_timestamp: 0,
            start: std::time::Instant::now(),
            // The dirty pages of a transaction are held by LMDB (malloc) until
            // it commits, beside the sorter budgets, and take more than the
            // bytes appended; and while it commits the queue is empty within a
            // moment and every table writer waits. Short, frequent commits
            // (each costs a few tens of ms) keep both small at every budget
            // (Germany --memory 1024: 300 MB instead of 1.1 GB, same speed).
            // An eighth of the budget, not a fixed cap: 64 MB was no faster
            // and no smaller there, and a large import would sync far more.
            jobs: Jobs::new(db, (opts.memory / 8).max(16 << 20)),
            node_data: None,
            unsynced,
            opts,
        })
    }

    fn new_phase(opts: &BulkOptions, kind: Kind) -> Phase {
        let m = opts.memory;
        let tmp = &opts.tmp;
        let p = kind.elem_type().name();
        Phase {
            kind,
            data: Sorter::new(tmp, &format!("{p}-data"), if opts.meta { m * 60 / 100 } else { m * 45 / 100 }),
            ids: IdLane::new(kind, Sorter::new(tmp, &format!("{p}-ids"), m / 10)),
            tags: Sorter::new(tmp, &format!("{p}-tags"), m * 2 / 10),
        }
    }

    /// Write the tables of the current kind and start the next one. The
    /// tables are complete when this returns (the history import reads them).
    pub(crate) fn next_stage(&mut self) -> Result<()> {
        self.advance()?;
        self.jobs.wait(&mut self.app, self.db)
    }

    /// Start the next kind. The tables of the kind read so far are written
    /// while the next kind is read: their writers run on threads of their
    /// own, and a thread of its own appends what they have ready. The way
    /// tables start as soon as the ways are read, while the node tables may
    /// still be written: the two share the writing thread, which waits for
    /// the merges of one kind alone much of the time, and the way tables
    /// need nothing of the relations.
    fn advance(&mut self) -> Result<()> {
        if self.stage > 0 {
            self.flush_ways()?;
        }
        self.stop_feed()?;
        // Positions are complete once the ways start, way boxes once the relations start.
        match self.stage {
            0 => self.locations.0.freeze()?,
            _ => self.ways.0.freeze()?,
        }
        let next = Self::new_phase(&self.opts, STAGES[(self.stage + 1).min(2)]);
        let phase = std::mem::replace(&mut self.phase, next);
        self.write_phase(phase)?;
        self.stage += 1;
        Ok(())
    }

    /// Start the writers of the tables of a kind on three threads (the
    /// merge of the runs included): the id index (unless it was streamed,
    /// `IdLane`), the elements with their meta data, and the tag index,
    /// which takes the longest for its size.
    /// Every table built at once has its runs open, a segment each, and on
    /// disk beside what is written of it until it is done, while the next
    /// kind is read.
    fn write_phase(&mut self, ph: Phase) -> Result<()> {
        let kind = ph.kind;
        crate::say!("import: {} elements read, writing {} tables ({:.0?})", self.elements, kind.elem_type().name(), self.start.elapsed());
        let mut ph = ph;
        // What the sorters still hold goes to runs before the next kind is
        // read: its sorters have the whole budget, as when the tables were
        // written before the reading went on.
        ph.park()?;
        // The parked buffers go back to the system before the jobs and the
        // next kind take memory, and what is freed from now on until the
        // first job of the kind is done (or of the next kind, which comes
        // first for the ways) goes back soon: the sorters of the next kind
        // fill and the jobs start meanwhile, and the memory freed in that
        // time no longer adds to theirs (Germany: up to 1.6 GB at the way ->
        // relation handover, ~0.5 GB when the node tables start). The rest of
        // the way reading is left alone: giving memory back soon all the
        // time made it a tenth slower.
        if let Some(a) = allocator() {
            (a.release)();
            (a.quick)(true);
        }
        let Phase { data, ids, tags, .. } = ph;
        let name = kind.elem_type().name();
        let pack = Packing::new(self.opts.memory);
        let (workers, stretch) = (pack.workers, pack.stretch);
        let (way_workers, way_stretch) = (pack.way_workers, pack.way_stretch);
        // The id index is written by now if its ids came in order.
        let ids = match ids.finish()? {
            Some((mut sorter, true)) => {
                self.reload_ids(kind, &mut sorter)?;
                Some(sorter)
            }
            Some((sorter, false)) => Some(sorter),
            None => None,
        };
        // The first of the threads to be done ends the quick release, the
        // last one reports it.
        let jobs = 2 + ids.is_some() as usize;
        let (left, start) = (std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(jobs)), self.start);
        let done = move |r: Result<()>| {
            let n = left.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if let (true, Some(a)) = (n == jobs, allocator()) {
                (a.quick)(false);
            }
            if n == 1 && r.is_ok() {
                crate::say!("import: {name} tables built ({:.0?})", start.elapsed());
            }
            r
        };
        // Ids first: they reveal duplicate elements, and their error is the one
        // reported.
        if let Some(ids) = ids {
            let d = done.clone();
            self.jobs.spawn(&mut self.app, format!("{name} ids"), true, move |out| d(ids.finish().and_then(|mut ids| write_ids(out, kind, &mut ids))))?;
        }
        // The way data job starts its merge and packing threads once the
        // node data job is done: with the ways read fast, both ran at once
        // while the relation sorters filled (Germany: ~1 GB more live memory
        // at the way -> relation handover, for the last 1-2 s of node data).
        // Only where that memory is a large part of the budget: with a large
        // one the wait only idles the machine (planet, --memory 16384: way
        // data waited up to ~160 s for node data, which ran alone at a sixth
        // of the budget).
        let (gate, gated) = std::sync::mpsc::sync_channel::<()>(0);
        let after = match kind {
            Kind::Node => {
                self.node_data = Some(gated);
                None
            }
            Kind::Way if pack.gate => self.node_data.take(),
            _ => {
                self.node_data = None;
                None
            }
        };
        let d = done.clone();
        self.jobs.spawn(&mut self.app, format!("{name} data"), false, move |out| {
            // Disconnects `node_data` when this job ends, also by an error or a panic.
            let _gate = gate;
            if let Some(after) = after {
                let _ = after.recv();
            }
            let data = data.finish();
            d(data.and_then(|data| match kind {
                Kind::Node => write_chunks_par(out, kind, data, node_from, workers, stretch),
                Kind::Way => write_chunks_par(out, kind, data, way_from, way_workers, way_stretch),
                _ => write_chunks_par(out, kind, data, rel_from, workers, stretch),
            }))
        })?;
        self.jobs.spawn(&mut self.app, format!("{name} tags"), false, move |out| done(tags.finish().and_then(|mut tags| write_tags(out, Raw::Tags(kind), &mut tags))))
    }

    /// Stream the ids of the kind being read to the writing thread (see
    /// `IdLane`), if nothing has reached the lane yet.
    fn start_ids(&mut self) -> Result<()> {
        if self.stream_ids && self.phase.ids.fresh() {
            let sink = self.jobs.sink(&mut self.app, true)?;
            self.phase.ids.stream(sink);
        }
        Ok(())
    }

    /// Ids came out of order after some were streamed to the table: those
    /// go to the sorter with the others, and the table is written again from
    /// it. Once everything written so far is committed, the transaction of
    /// the loader reads them back and empties the table. (The tables of the
    /// kind before are waited for: sorted input never comes here.)
    fn reload_ids(&mut self, kind: Kind, sorter: &mut Sorter) -> Result<()> {
        self.jobs.wait(&mut self.app, self.db)?;
        let txn = self.app.txn();
        txn.visit(Raw::Ids(kind), |k, v| {
            let bucket = u64::from_be_bytes(k.try_into()?);
            for (lo, cell) in codec::decode_id_bucket(v)? {
                sorter.push(&(bucket << codec::ID_BUCKET_BITS | lo as u64).to_be_bytes(), &cell.to_bytes())?;
            }
            Ok(())
        })?;
        txn.clear(Raw::Ids(kind))
    }

    pub(crate) fn add_common(&mut self, cell: Cell, id: Id, tags: &Tags, meta: Option<Meta>, user: Option<String>, record: Vec<u8>) -> Result<()> {
        // The meta data goes behind the element (`Phase::data`).
        let mut record = record;
        self.start_ids()?;
        self.phase.ids.push(id, &cell.to_bytes())?;
        for (k, v) in tags.iter() {
            put_tag_record(&mut self.scratch.buf, k, v, cell, id);
            self.phase.tags.push(&self.scratch.buf, &[])?;
        }
        if let Some(m) = meta {
            self.max_timestamp = self.max_timestamp.max(m.timestamp);
            if self.opts.attic {
                self.changes.push(&change_record(self.phase.kind, m.timestamp, id), &[])?;
            }
            if self.opts.meta {
                self.scratch.buf.clear();
                put_meta_record(&mut self.scratch, &m);
                record.extend_from_slice(&self.scratch.buf);
                self.note_user(m.uid, user.as_deref().unwrap_or(""));
            }
        }
        self.phase.data.push(&chunk_key(cell, id), &record)
    }

    /// Load a PBF file. Blocks of nodes arrive as the records of the sorters,
    /// made on the decoding threads (`pbf_block`), and are pushed by a thread
    /// per sorter; the other elements go through `add`.
    pub fn read_pbf(&mut self, path: &Path) -> Result<PbfHeader> {
        let (with_meta, attic) = (self.opts.meta, self.opts.attic);
        let buffers = self.buffers.clone();
        pbf::read_blocks(
            path,
            |block| pbf_block(block, with_meta, attic, &buffers),
            |b| match b {
                PbfBlock::Nodes(b) => self.add_nodes(b),
                PbfBlock::Changes(changes) => changes.into_iter().try_for_each(|c| self.add(c)),
            },
        )
    }

    /// `add` for every node of a block.
    fn add_nodes(&mut self, b: NodeBlock) -> Result<()> {
        if b.count == 0 {
            return Ok(());
        }
        if self.stage > 0 {
            bail!("node {} follows elements of a later type: the import needs nodes, then ways, then relations (sort the file with `osmium sort`)", b.first);
        }
        // The writing thread takes the streamed node ids meanwhile: its error
        // ends the reading, not only the ways after the last node.
        if self.jobs.failed() {
            return self.jobs_failed();
        }
        const STEP: usize = 50_000_000;
        if (self.elements + b.count) / STEP > self.elements / STEP {
            crate::say!("import: {} elements read ({:.0?})", (self.elements + b.count) / STEP * STEP, self.start.elapsed());
        }
        self.elements += b.count;
        self.max_timestamp = self.max_timestamp.max(b.max_timestamp);
        self.locations.set_all(&b.locations)?;
        self.buffers.put(b.locations);
        for (uid, name) in &b.users {
            self.note_user(*uid, name);
        }
        b.changes.feed(&mut self.changes)?;
        if self.feed.is_none() {
            self.start_feed()?;
        }
        let alive = self.feed.as_ref().expect("feed started").queue.push([b.data, b.ids, b.tags], &self.buffers);
        if !alive {
            // A thread ends early with an error only.
            self.stop_feed()?;
            bail!("a sorter thread of the import ended early");
        }
        Ok(())
    }

    /// Hand the sorters of the phase (nodes or ways) and its id lane to
    /// threads of their own.
    fn start_feed(&mut self) -> Result<()> {
        self.start_ids()?;
        let ph = &mut self.phase;
        // Records waiting: a part of the budget that lets the other sorters
        // go on while the largest one writes a run.
        let queue = Arc::new(FeedQueue { state: Default::default(), filled: Condvar::new(), drained: Condvar::new(), limit: (self.opts.memory / FEED_SHARE).clamp(4 << 20, FEED_MAX) });
        let mut threads = Vec::with_capacity(2);
        for (lane, slot) in [(0, &mut ph.data), (2, &mut ph.tags)] {
            let sorter = std::mem::replace(slot, Sorter::new(&self.opts.tmp, "x", 0));
            match spawn_lane(&queue, &self.buffers, lane, sorter, |s, r| r.feed(s)) {
                Ok(t) => threads.push(t),
                Err(e) => {
                    queue.end(true);
                    return Err(e).context("starting a sorter thread");
                }
            }
        }
        let ids = std::mem::replace(&mut ph.ids, IdLane::new(ph.kind, Sorter::new(&self.opts.tmp, "x", 0)));
        let ids = match spawn_lane(&queue, &self.buffers, 1, ids, IdLane::feed) {
            Ok(t) => Some(t),
            Err(e) => {
                queue.end(true);
                return Err(e).context("starting a sorter thread");
            }
        };
        self.feed = Some(Feed { queue, threads, ids });
        Ok(())
    }

    /// Wait for the sorter threads and take the sorters back; the error of
    /// a thread, if one failed (that of the id lane first).
    fn stop_feed(&mut self) -> Result<()> {
        let Some(mut feed) = self.feed.take() else { return Ok(()) };
        let ph = &mut self.phase;
        let mut result = Ok(());
        feed.queue.end(false);
        if let Some(thread) = feed.ids.take() {
            result = match thread.join() {
                Ok((lane, r)) => {
                    ph.ids = lane;
                    r
                }
                Err(_) => Err(anyhow::anyhow!("a sorter thread of the import panicked")),
            };
        }
        for (thread, slot) in std::mem::take(&mut feed.threads).into_iter().zip([&mut ph.data, &mut ph.tags]) {
            let r = match thread.join() {
                Ok((sorter, r)) => {
                    *slot = sorter;
                    r
                }
                Err(_) => Err(anyhow::anyhow!("a sorter thread of the import panicked")),
            };
            if result.is_ok() {
                result = r;
            }
        }
        self.buffers.release();
        result
    }

    /// The error of a table writer or of the writing thread (`Jobs::failed`).
    /// The writing thread ends once every queue to it is gone, that of the
    /// id lane too.
    fn jobs_failed(&mut self) -> Result<()> {
        self.stop_feed()?;
        self.phase.ids.sink = None;
        self.jobs.wait(&mut self.app, self.db)?;
        bail!("writing the tables failed")
    }

    pub fn add(&mut self, c: Change) -> Result<()> {
        // A node outside a block of nodes goes to the sorters directly; the
        // sorter threads of the ways stay (`flush_ways`).
        if self.feed.is_some() && matches!(c.elem, Elem::Node(_)) {
            self.stop_feed()?;
        }
        if c.delete {
            bail!("{} {} is deleted: the import needs a plain OSM file, not a change file", elem_name(&c.elem), c.elem.id());
        }
        let stage = match &c.elem {
            Elem::Node(_) => 0,
            Elem::Way(_) => 1,
            Elem::Relation(_) => 2,
        };
        if stage < self.stage {
            bail!("{} {} follows elements of a later type: the import needs nodes, then ways, then relations (sort the file with `osmium sort`)", elem_name(&c.elem), c.elem.id());
        }
        while self.stage < stage {
            self.advance()?;
        }
        self.elements += 1;
        if self.elements % 256 == 0 && self.jobs.failed() {
            return self.jobs_failed();
        }
        if self.elements % 50_000_000 == 0 {
            crate::say!("import: {} elements read ({:.0?})", self.elements, self.start.elapsed());
        }
        match c.elem {
            Elem::Node(n) => {
                self.locations.set(n.id, n.pos)?;
                self.add_common(n.cell(), n.id, &n.tags, c.meta, c.user, node_record(&n))?;
            }
            Elem::Way(w) => {
                self.batch_refs += w.nodes.len();
                self.ways_batch.push((w, c.meta, c.user));
                if self.batch_refs >= self.batch_limit.min(WAY_BATCH_MAX) {
                    self.flush_ways()?;
                }
            }
            Elem::Relation(r) => {
                self.batch_refs += r.members.len();
                self.rels_batch.push((r, c.meta, c.user));
                if self.batch_refs >= self.batch_limit {
                    self.flush_relations()?;
                }
            }
        }
        Ok(())
    }

    /// Give the collected ways their geometry and store them. Runs of ways
    /// look up their node positions, get their geometry and their records
    /// in parallel, `runs_at_once()` at a time, and the sorters take the
    /// records (`store`; the order of its records does not matter to a
    /// sorter), on threads of their own (`start_feed`): with everything on
    /// this thread, it limited the reading of the ways (Germany: 45 s for
    /// 71 M ways, now about 29 s). A lookup per run costs no more than one
    /// sorted for the whole batch: either way nearly every position is a
    /// cache miss, and the batch-wide sort and its scatter back took longer
    /// than the lookups.
    fn flush_ways(&mut self) -> Result<()> {
        use rayon::prelude::*;
        if self.ways_batch.is_empty() {
            return Ok(());
        }
        if self.feed.is_none() && self.stage == 1 {
            self.start_feed()?;
        }
        let mut batch = std::mem::take(&mut self.ways_batch);
        self.batch_refs = 0;
        let opts = self.opts.clone();
        let encode = |locations: &Locations, (run, e): (&mut [(Way, Option<Meta>, Option<String>)], &mut Encoded)| {
            locations.0.get_into(run.iter().flat_map(|(w, ..)| w.nodes.iter().copied()), &mut e.lookups, &mut e.pos, Locations::decode);
            let pos = std::mem::take(&mut e.pos);
            let mut at = 0;
            for (i, (w, meta, _)) in run.iter_mut().enumerate() {
                let p = &pos[at..at + w.nodes.len()];
                at += w.nodes.len();
                let mut it = p.iter();
                (w.bbox, w.idx, w.missing) = way_geometry(w, |_| it.next().copied().flatten());
                debug_assert!(it.next().is_none());
                e.boxes.push((w.id, w.bbox, w.idx, !w.missing));
                if w.missing {
                    for (&n, q) in w.nodes.iter().zip(p) {
                        if q.is_none() {
                            let mut k = [0u8; 16];
                            k[..8].copy_from_slice(&n.to_be_bytes());
                            k[8..].copy_from_slice(&w.id.to_be_bytes());
                            e.pending.push(&k, &[]);
                        }
                    }
                }
                e.element(&opts, Kind::Way, i, w.cell(), w.id, &w.tags, meta.as_ref(), |o| put_way(o, w));
                // The way has done its work; its memory goes back from here,
                // beside the other runs.
                (w.nodes, w.tags) = (Vec::new(), Tags::new());
            }
            e.pos = pos;
            e.users_of(run);
        };
        // Each group is stored on a thread of its own while the next one is
        // encoded: `waiting` holds the group encoded last, `spare` the
        // buffers of the groups stored.
        let mut spare = std::mem::take(&mut self.spare);
        let mut waiting: Vec<Encoded> = Vec::new();
        let mut groups = batch.chunks_mut(WAYS_AT_ONCE * runs_at_once());
        let mut result = Ok(());
        loop {
            let group = groups.next();
            if group.is_none() && waiting.is_empty() {
                break;
            }
            let n = group.as_ref().map_or(0, |g| g.len().div_ceil(WAYS_AT_ONCE));
            let mut parts: Vec<Encoded> = spare.drain(spare.len().saturating_sub(n)..).collect();
            parts.iter_mut().for_each(Encoded::clear);
            parts.resize_with(n, Encoded::default);
            let (locations, mut stores) = self.split();
            let r = std::thread::scope(|s| {
                let store = (!waiting.is_empty()).then(|| std::thread::Builder::new().name("import-store".into()).spawn_scoped(s, || stores.store(&mut waiting)));
                if let Some(group) = group {
                    in_batch_pool(|| group.par_chunks_mut(WAYS_AT_ONCE).zip(parts.par_iter_mut()).for_each(|x| encode(locations, x)));
                }
                match store {
                    None => Ok(()),
                    Some(Err(e)) => Err(anyhow::Error::from(e).context("starting a thread")),
                    Some(Ok(t)) => t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("storing the ways failed (panic)"))),
                }
            });
            spare.append(&mut waiting);
            waiting = parts;
            if r.is_err() {
                result = r;
                break;
            }
        }
        spare.append(&mut waiting);
        self.spare = spare;
        self.stored(result)?;
        // The emptied batch is filled again.
        batch.clear();
        self.ways_batch = batch;
        Ok(())
    }

    /// Encoded elements for `n` runs, with the buffers of the group before.
    fn spare_parts(&mut self, n: usize) -> Vec<Encoded> {
        let mut parts = std::mem::take(&mut self.spare);
        parts.iter_mut().for_each(Encoded::clear);
        parts.resize_with(n, Encoded::default);
        parts
    }

    /// Take what encoded elements give to the lookup file and the sorters
    /// (`Stores::store`).
    fn store(&mut self, mut parts: Vec<Encoded>) -> Result<()> {
        let r = self.split().1.store(&mut parts);
        self.spare = parts;
        self.stored(r)
    }

    /// The result of a store; if it failed while sorter threads take the
    /// records, the error of a thread that failed comes first.
    fn stored(&mut self, r: Result<()>) -> Result<()> {
        if r.is_err() {
            self.stop_feed()?;
        }
        r
    }

    /// The lookup files, and the parts of the loader that a store fills.
    fn split(&mut self) -> (&Locations, Stores<'_>) {
        let stores = Stores {
            phase: &mut self.phase,
            ways: &mut self.ways,
            pending: &mut self.pending,
            members: &mut self.members,
            changes: &mut self.changes,
            feed: self.feed.as_ref().map(|f| &*f.queue),
            buffers: &self.buffers,
            users: &mut self.users,
            max_timestamp: &mut self.max_timestamp,
        };
        (&self.locations, stores)
    }

    /// Give the collected relations their geometry and store them, as `flush_ways` does.
    fn flush_relations(&mut self) -> Result<()> {
        use rayon::prelude::*;
        if self.rels_batch.is_empty() {
            return Ok(());
        }
        self.start_ids()?;
        let mut batch = std::mem::take(&mut self.rels_batch);
        self.batch_refs = 0;
        // The node and way members of all relations, and where those of each run start.
        let (mut nrefs, mut wrefs): (Vec<Id>, Vec<Id>) = (Vec::new(), Vec::new());
        let mut starts = Vec::with_capacity(batch.len() / RELATIONS_AT_ONCE + 1);
        for run in batch.chunks(RELATIONS_AT_ONCE) {
            starts.push((nrefs.len(), wrefs.len()));
            for (r, ..) in run {
                for m in &r.members {
                    match m.mtype {
                        ElemType::Node => nrefs.push(m.id),
                        ElemType::Way => wrefs.push(m.id),
                        _ => {}
                    }
                }
            }
        }
        let npos = self.locations.get_many(nrefs);
        let wbox = self.ways.get_many(wrefs);
        let opts = self.opts.clone();
        let encode = |((run, &(n, w)), e): ((&mut [(Relation, Option<Meta>, Option<String>)], &(usize, usize)), &mut Encoded)| {
            let (mut ni, mut wi) = (npos[n..].iter(), wbox[w..].iter());
            for (i, (r, meta, _)) in run.iter_mut().enumerate() {
                (r.bbox, r.idx, r.spatial) = relation_geometry(r, |_| ni.next().copied().flatten(), |_| wi.next().copied().flatten());
                for m in &r.members {
                    let mut k = [0u8; 18];
                    k[0] = m.mtype.code();
                    k[1..9].copy_from_slice(&(m.id >> 8).to_be_bytes());
                    k[9] = (m.id & 255) as u8;
                    k[10..].copy_from_slice(&r.id.to_be_bytes());
                    e.members.push(&k, &[]);
                }
                e.element(&opts, Kind::Relation, i, r.cell(), r.id, &r.tags, meta.as_ref(), |o| put_rel(o, r));
                (r.members, r.tags) = (Vec::new(), Tags::new());
            }
            e.users_of(run);
        };
        let mut starts = &starts[..];
        for group in batch.chunks_mut(RELATIONS_AT_ONCE * runs_at_once()) {
            let (now, later) = starts.split_at(group.len().div_ceil(RELATIONS_AT_ONCE));
            starts = later;
            let mut parts = self.spare_parts(now.len());
            in_batch_pool(|| group.par_chunks_mut(RELATIONS_AT_ONCE).zip(now).zip(parts.par_iter_mut()).for_each(&encode));
            self.store(parts)?;
        }
        drop((npos, wbox));
        batch.clear();
        self.rels_batch = batch;
        Ok(())
    }

    /// Note the user name of a uid; the last name seen wins.
    pub(crate) fn note_user(&mut self, uid: u32, name: &str) {
        note_user(&mut self.users, uid, name)
    }

    /// Write the remaining tables and mark the import complete.
    pub fn finish(self) -> Result<()> {
        self.finish_with(|_| Ok(()))
    }

    /// `finish`, with more tables written by `extra` before the commit.
    pub(crate) fn finish_with(mut self, extra: impl FnOnce(&mut Appender) -> Result<()>) -> Result<()> {
        while self.stage < 2 {
            self.advance()?;
        }
        self.flush_relations()?;
        // The lookup files are done with: their space is free for the tables still to write.
        self.locations.0.release();
        self.ways.0.release();
        let last = Self::new_phase(&self.opts, Kind::Relation);
        let phase = std::mem::replace(&mut self.phase, last);
        self.write_phase(phase)?;
        let pending = std::mem::replace(&mut self.pending, Sorter::new(&self.opts.tmp, "x", 0));
        let members = std::mem::replace(&mut self.members, Sorter::new(&self.opts.tmp, "x", 0));
        let changes = std::mem::replace(&mut self.changes, Sorter::new(&self.opts.tmp, "x", 0));
        self.jobs.spawn(&mut self.app, "relation members".into(), false, move |out| {
            write_keys(out, Raw::Pending, &mut pending.finish()?)?;
            write_members(out, Raw::RelMembers, &mut members.finish()?)?;
            write_changes(out, &mut changes.finish()?)
        })?;
        self.jobs.wait(&mut self.app, self.db)?;
        extra(&mut self.app)?;
        let mut users: Vec<(u32, String)> = std::mem::take(&mut self.users).into_iter().collect();
        users.sort_unstable();
        for (uid, name) in users {
            self.app.txn().set_user(uid, &name)?;
        }
        self.app.txn().delete_info(IMPORT_RUNNING)?;
        let Loader { app, unsynced, db, .. } = self;
        // All that was committed unsynced is on the disk before the commit
        // that marks the import complete, which syncs again.
        unsynced.sync()?;
        app.commit()?;
        db.end_import()
    }
}

fn elem_name(e: &Elem) -> &'static str {
    match e {
        Elem::Node(_) => "node",
        Elem::Way(_) => "way",
        Elem::Relation(_) => "relation",
    }
}

/// Default directory for temporary import files: next to the database.
pub fn default_tmp(db_path: &Path) -> PathBuf {
    db_path.join("import-tmp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::codec::Pick;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("overpass-bulk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn node(i: u64) -> Node {
        let tags = if i % 7 == 0 { Tags::from_pairs([("k", format!("v{}", i % 100))]) } else { Tags::new() };
        Node { id: i * 3 + 1, pos: Pt { y: (i * 7919 % 1_000_000) as u32 * 1000, x: (i * 104_729) as u32 }, tags, expires: NOW }
    }

    /// An id table of ids with small and large gaps, pushed in their order
    /// or not: every id is found with its numbers, and no other one.
    fn id_table_check(dir: &Path, shuffled: bool) {
        let mut ids = Vec::new();
        let (mut id, mut x) = (5u64, 1u64);
        for i in 0..100_000u64 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            id += 1 + (x >> 60) + if i % 30_000 == 29_999 { 5 << 32 } else { 0 };
            ids.push(id);
        }
        let value = |id: u64| [id.wrapping_mul(0x9e37_79b9_7f4a_7c15), u64::MAX - id, id % 7];
        let mut order = ids.clone();
        if shuffled {
            order.reverse();
            order.push(ids[10]);
        }
        let mut t = IdTable::<3>::create(dir, "check", 0b101).unwrap();
        for &id in &order {
            t.push(id, &value(id)).unwrap();
        }
        t.freeze().unwrap();
        // Asked for against their order, and ids before, between and behind them.
        let mut asked: Vec<u64> = ids.iter().rev().copied().collect();
        asked.extend([0, 5, ids[29_999] - 1, ids[29_998] + (1 << 33), ids[99_999] + 1, u64::MAX]);
        let got = t.get_many(asked.clone(), |v| *v);
        assert_eq!(got.len(), asked.len());
        for (i, (id, v)) in asked.iter().zip(&got).enumerate() {
            assert_eq!(*v, (i < ids.len()).then(|| value(*id)), "id {id}");
        }
        // The same on the calling thread, with buffers used before.
        let (mut refs, mut into) = (vec![7], vec![None; 3]);
        t.get_into(asked.iter().copied(), &mut refs, &mut into, |v| *v);
        assert_eq!(into, got);
        // Without u64::MAX the ids share a word with their places in the
        // sort; and a single id (no bits for its place).
        for small in [&asked[..asked.len() - 1], &asked[..1]] {
            t.get_into(small.iter().copied(), &mut refs, &mut into, |v| *v);
            assert_eq!(into, got[..small.len()]);
        }
    }

    #[test]
    fn id_table_finds_what_was_pushed() {
        let dir = test_dir("idtable");
        id_table_check(&dir, false);
        id_table_check(&dir, true);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An element twice in the file, in id order (the id lane streams) or
    /// not (the sorter): the import fails and names it, whatever the
    /// writers of the other tables make of it, and the database stays
    /// marked as incomplete, for readers and writers.
    #[test]
    fn duplicate_element_fails_the_import() {
        for (n, order) in [[1, 2, 2, 3], [2, 1, 2, 3]].into_iter().enumerate() {
            let dir = test_dir(&format!("duplicate{n}"));
            let db = Db::open(&dir.join("db")).unwrap();
            let mut l = Loader::new(&db, BulkOptions { tmp: dir.join("tmp"), memory: 1 << 20, meta: true, attic: false, areas: false }).unwrap();
            let added = order.into_iter().try_for_each(|i| l.add(Change { elem: Elem::Node(node(i)), delete: false, meta: None, user: None }));
            let e = match added {
                Err(e) => {
                    drop(l);
                    e
                }
                Ok(()) => l.finish().unwrap_err(),
            };
            assert!(e.to_string().contains("node 7 occurs twice"), "{e}");
            drop(db);
            let e = Db::open_read(&dir.join("db"), 1).err().expect("an incomplete database");
            assert!(e.to_string().contains("did not finish"), "{e}");
            let e = Db::open(&dir.join("db")).err().expect("an incomplete database");
            assert!(e.to_string().contains("did not finish"), "{e}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The logical content of a database loaded from `changes` (without the
    /// number of commits), and the files left beside the tables.
    fn load(dir: &Path, changes: &[Change]) -> (Vec<String>, Vec<String>) {
        let db = Db::open(&dir.join("db")).unwrap();
        let mut l = Loader::new(&db, BulkOptions { tmp: dir.join("tmp"), memory: 1 << 20, meta: true, attic: false, areas: false }).unwrap();
        for c in changes {
            l.add(c.clone()).unwrap();
        }
        l.finish().unwrap();
        let mut out = Vec::new();
        db.dump_lines(&mut |l| out.push(l)).unwrap();
        out.retain(|l| !l.starts_with("info commits "));
        out.sort_unstable();
        drop(db);
        let mut files: Vec<String> = std::fs::read_dir(dir.join("db")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        files.sort();
        (out, files)
    }

    /// Elements out of id order (an unsorted file) give the database that
    /// the same elements in order give: the id lanes fall back to their
    /// sorters at the first id out of order, with what they streamed before.
    /// Ways go through the lanes of the feed, relations and nodes are added
    /// directly.
    #[test]
    fn unsorted_input_loads_as_sorted() {
        let nodes: Vec<Change> = (0..20_000).map(|i| Change { elem: Elem::Node(node(i)), delete: false, meta: None, user: None }).collect();
        let way = |i: u64| {
            let nodes = (0..5).map(|k| ((i * 7 + k * 13) % 20_000) * 3 + 1).collect();
            let tags = Tags::from_pairs([("highway", format!("v{}", i % 9))]);
            Change { elem: Elem::Way(Way { id: i * 2 + 1, nodes, tags, bbox: Rect::EMPTY, idx: 0, missing: false, expires: NOW }), delete: false, meta: None, user: None }
        };
        let ways: Vec<Change> = (0..3000).map(way).collect();
        let rel = |i: u64| {
            let members = vec![Member { mtype: ElemType::Way, id: i * 2 + 1, role: "outer".into() }, Member { mtype: ElemType::Node, id: i * 3 + 1, role: "".into() }];
            Change { elem: Elem::Relation(Relation { id: i + 5, members, tags: Tags::from_pairs([("type", "multipolygon".to_string())]), bbox: Rect::EMPTY, idx: 0, spatial: false, expires: NOW }), delete: false, meta: None, user: None }
        };
        let rels: Vec<Change> = (0..500).map(rel).collect();
        let sorted: Vec<Change> = nodes.iter().chain(&ways).chain(&rels).cloned().collect();
        // Each kind starts in order and leaves it later: some ids streamed
        // before, the rest shuffled.
        let shuffle = |v: &[Change]| {
            let mut v = v.to_vec();
            let n = v.len();
            let mut x = 7u64;
            for i in (n / 3 + 1..n).rev() {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                v.swap(i, n / 3 + (x >> 33) as usize % (i - n / 3));
            }
            v
        };
        let unsorted: Vec<Change> = shuffle(&nodes).into_iter().chain(shuffle(&ways)).chain(shuffle(&rels)).collect();
        let dir = test_dir("unsorted");
        let (a, files) = load(&dir.join("a"), &sorted);
        let (b, _) = load(&dir.join("b"), &unsorted);
        assert!(a.len() > 20_000 + 3000 + 500);
        assert!(a == b, "unsorted input gives other tables");
        assert!(!files.iter().any(|f| f == "import-running"), "{files:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tables of a kind are complete when `next_stage` returns, and the
    /// loader writes in its own transaction again.
    #[test]
    fn next_stage_writes_the_tables() {
        let dir = test_dir("stage");
        let db = Db::open(&dir.join("db")).unwrap();
        let mut l = Loader::new(&db, BulkOptions { tmp: dir.join("tmp"), memory: 1 << 20, meta: true, attic: false, areas: false }).unwrap();
        for i in 0..1000 {
            l.add(Change { elem: Elem::Node(node(i)), delete: false, meta: None, user: None }).unwrap();
        }
        l.next_stage().unwrap();
        assert!(l.app.txn().info(IMPORT_RUNNING).unwrap().is_some());
        l.finish().unwrap();
        let snap = db.snapshot().unwrap();
        let mut stored = 0;
        for v in snap.all_chunks(Kind::Node).unwrap() {
            stored += codec::decode_nodes(v, Pick::All, true).unwrap().len();
        }
        assert_eq!(stored, 1000);
        drop(snap);
        drop(db);
        Db::open_read(&dir.join("db"), 1).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a table writer appends, by table.
    #[derive(Default)]
    struct Tables(Vec<(Raw, Vec<u8>, Vec<u8>)>);

    impl Append for Tables {
        fn append(&mut self, t: Raw, key: &[u8], value: &[u8]) -> Result<()> {
            self.0.push((t, key.to_vec(), value.to_vec()));
            Ok(())
        }
    }

    /// `write_chunks_par` stores the elements and the meta data of the
    /// records, each table in key order, as `write_chunks` does (also for
    /// elements without meta data), however long the stretches and however
    /// many threads, and fails with the error of a record.
    #[test]
    fn parallel_chunks_hold_all_records() {
        let dir = test_dir("par");
        let meta = |i: u64| Meta { version: (i % 5) as u32 + 1, timestamp: 1_500_000_000 + i as i64, changeset: i * 11, uid: (i % 300) as u32 };
        let sorted = |name: &str, with_meta: bool| {
            let mut s = Sorter::new(&dir, name, 1 << 20);
            for i in 0..200_000 {
                let n = node(i);
                let mut record = node_record(&n);
                if with_meta && i % 3 != 0 {
                    let mut w = Writer::new();
                    put_meta_record(&mut w, &meta(i));
                    record.extend_from_slice(&w.buf);
                }
                s.push(&chunk_key(n.cell(), n.id), &record).unwrap();
            }
            s.finish().unwrap()
        };
        // The nodes and the meta data stored, each table in key order; a
        // meta chunk holds meta data of the nodes of the node chunk with its
        // key only.
        let read = |out: &Tables| {
            let (mut nodes, mut metas) = (Vec::new(), Vec::new());
            let mut held: std::collections::HashMap<Vec<u8>, std::collections::HashSet<Id>> = std::collections::HashMap::new();
            for t in [Table::Data(Kind::Node), Table::Meta(Kind::Node)] {
                let mut last = Vec::new();
                for (_, k, v) in out.0.iter().filter(|(r, ..)| *r == Raw::Chunks(t)) {
                    assert!(last.as_slice() < k.as_slice());
                    last = k.clone();
                    if t == Table::Data(Kind::Node) {
                        let part = codec::decode_nodes(v, Pick::All, true).unwrap();
                        assert_eq!(chunk_key(part[0].cell(), part[0].id).as_slice(), k);
                        held.insert(k.clone(), part.iter().map(|n| n.id).collect());
                        nodes.extend(part);
                    } else {
                        let part = codec::decode_meta(v, Pick::All).unwrap();
                        assert!(!part.is_empty());
                        let ids = &held[k];
                        assert!(part.iter().all(|m| ids.contains(&m.id)));
                        assert_eq!(codec::meta_max_time(v).unwrap(), part.iter().map(|m| m.meta.timestamp).max());
                        metas.extend(part.into_iter().map(|m| (m.id, m.meta)));
                    }
                }
            }
            (nodes, metas)
        };
        let mut serial = Tables::default();
        write_chunks(&mut serial, Table::Data(Kind::Node), &mut sorted("a", false), |k, v| node_from(k, v).map(|(n, _)| n)).unwrap();
        let (all, none) = read(&serial);
        assert_eq!((all.len(), none.len()), (200_000, 0));
        let mut want: Vec<(Id, Meta)> = (0..200_000).filter(|i| i % 3 != 0).map(|i| (node(i).id, meta(i))).collect();
        // In the order of the nodes, which is that of their keys.
        let place: std::collections::HashMap<Id, usize> = all.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
        want.sort_by_key(|(id, _)| place[id]);
        for (workers, stretch, with_meta) in [(2, 64 << 10, true), (3, 1 << 20, false), (4, 100 << 20, true)] {
            let mut par = Tables::default();
            write_chunks_par(&mut par, Kind::Node, sorted("b", with_meta), node_from, workers, stretch).unwrap();
            let (nodes, metas) = read(&par);
            assert!(nodes == all, "{workers} threads, stretches of {stretch}");
            assert!(if with_meta { metas == want } else { metas.is_empty() }, "{workers} threads, stretches of {stretch}");
        }
        let failing = |k: &[u8], v: &[u8]| if k[12] == 77 { bail!("bad record") } else { node_from(k, v) };
        let e = write_chunks_par(&mut Tables::default(), Kind::Node, sorted("c", true), failing, 2, 64 << 10).unwrap_err();
        assert!(e.to_string().contains("bad record"), "{e}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "run files left");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

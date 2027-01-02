//! Query execution engine.
//!
//! Semantics follow docs/spec/query-semantics.md: sets live in a stack of
//! frames, block statements push frames and leak their sets back out.

pub mod accents;
pub mod area;
pub mod areageom;
pub mod attic;
pub mod diff;
pub mod eval;
pub mod fetch;
pub mod filter;
pub mod geom;
pub mod print;
pub mod query;
pub mod recurse;
pub mod set;

use crate::output::Printer;
use crate::ql::ast::*;
use crate::store::{Db, Snapshot};
use anyhow::Result;
use fetch::Fetch;
use set::Set;
use std::collections::HashMap;
use std::io::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// A stored set. Names, frames and unions can share it.
#[derive(Clone)]
struct Slot {
    value: StoredSet,
    /// The result of `compare`: the name does not hold a set then.
    diff: Option<Rc<diff::DiffSet>>,
}

/// Only a deferred union needs the list and the cache.
#[derive(Clone)]
enum StoredSet {
    Single(Part),
    Union(Rc<Parts>),
}

/// Sets whose union is the stored set. A union that adds little to a large
/// set leaves them apart, and the first statement that reads the elements
/// merges them: `foreach { (._; .all;)->.all; }` would copy all elements
/// collected so far in each round.
struct Parts {
    /// Empty once `whole` is there.
    list: std::cell::RefCell<Vec<Part>>,
    whole: std::cell::OnceCell<Part>,
}

const MANY_PARTS: usize = 64;

#[derive(Clone)]
struct Part {
    set: Rc<Set>,
    held: Rc<Held>,
}

impl Slot {
    fn whole(&self) -> &Part {
        match &self.value {
            StoredSet::Single(p) => p,
            StoredSet::Union(u) => u.whole.get_or_init(|| Part::merged(u.list.take(), false)),
        }
    }

    fn same_set(&self, other: &Slot) -> bool {
        match (&self.value, &other.value) {
            (StoredSet::Single(a), StoredSet::Single(b)) => Rc::ptr_eq(&a.set, &b.set),
            (StoredSet::Union(a), StoredSet::Union(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn append_to(&self, parts: &mut Vec<Part>) {
        match &self.value {
            StoredSet::Single(p) => parts.push(p.clone()),
            StoredSet::Union(u) => match u.whole.get() {
                Some(p) => parts.push(p.clone()),
                None => parts.extend_from_slice(&u.list.borrow()),
            },
        }
    }
}

impl Part {
    fn new(set: Rc<Set>, bytes: u64, mem: Option<std::sync::Arc<fetch::MemBudget>>) -> Part {
        Part {
            set,
            held: Rc::new(Held::new(bytes, mem)),
        }
    }

    /// The union of `parts`, in one pass.
    fn merged(mut parts: Vec<Part>, historical: bool) -> Part {
        if parts.len() == 1 {
            return parts.pop().unwrap();
        }
        let (len, bytes) = size(&parts);
        #[cfg(test)]
        MERGED.set(MERGED.get() + len);
        let mem = parts.first().and_then(|p| p.held.mem.clone());
        let mut set = Set::union_all(parts.into_iter().map(|p| p.set).collect(), historical);
        if !set.derived.is_sorted_by_key(|d| d.id) {
            set.derived.sort_by_key(|d| d.id);
        }
        // Without a double element it is the sum of the parts: a loop that
        // adds one element per round would count all of them each round.
        let bytes = if set.len() == len {
            bytes
        } else {
            set.approx_bytes()
        };
        #[cfg(test)]
        assert_eq!(bytes, set.approx_bytes());
        Part::new(Rc::new(set), bytes, mem)
    }
}

/// Elements and bytes of the parts.
fn size(parts: &[Part]) -> (usize, u64) {
    #[cfg(test)]
    SIZED.set(SIZED.get() + parts.len());
    parts.iter().fold((0, 0), |(len, bytes), p| {
        (len + p.set.len(), bytes + p.held.bytes)
    })
}

/// Merges small parts of a set until each part is more than twice as large as
/// the next smaller one. So few parts are left, and an element is copied a few
/// times, not in each round of a loop. The largest part stays as it is.
fn join_small(parts: &mut Vec<Part>) {
    loop {
        parts.sort_by_key(|p| std::cmp::Reverse(p.set.len()));
        let Some(i) =
            (1..parts.len().max(2) - 1).find(|&i| parts[i].set.len() <= 2 * parts[i + 1].set.len())
        else {
            return;
        };
        let pair = parts.drain(i..i + 2).collect();
        parts.push(Part::merged(pair, false));
    }
}

/// The bytes of a stored set, counted against the memory limit until the
/// last slot of the set goes.
struct Held {
    bytes: u64,
    mem: Option<std::sync::Arc<fetch::MemBudget>>,
}

impl Held {
    fn new(bytes: u64, mem: Option<std::sync::Arc<fetch::MemBudget>>) -> Held {
        if let Some(m) = &mem {
            m.sets
                .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        }
        Held { bytes, mem }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(m) = &self.mem {
            m.sets
                .fetch_sub(self.bytes, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Error that aborts query execution.
#[derive(Debug)]
pub enum RunError {
    /// Parse or static error: nothing was written.
    Rejected(String),
    /// Runtime error after output started (already embedded in the output).
    Runtime(String),
    Io(std::io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Rejected(m) | RunError::Runtime(m) => f.write_str(m),
            RunError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Fatal runtime condition raised during execution.
#[derive(Debug)]
pub struct Abort(pub String);

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Abort {}

#[derive(Default)]
pub struct RunOptions {
    /// Maximum timeout a query may request.
    pub max_timeout: Option<u32>,
    /// Maximum `[maxsize:]` a query may request.
    pub max_maxsize: Option<u64>,
    /// Set when the client went away; the query stops at the next check.
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Report non-fatal errors to this callback (CLI prints them to stderr).
    pub cli: bool,
}

pub struct Engine<'s, W: Write> {
    pub f: Fetch<'s>,
    frames: Vec<HashMap<String, Slot>>,
    /// Keys stored on sets (`for` writes `val`).
    pub set_keys: HashMap<String, HashMap<String, String>>,
    pub p: Printer<W>,
    pub settings: Settings,
    started: Instant,
    timeout: Duration,
    pub derived_counter: u64,
    pub area_level: bool,
    cur_stmt: (&'static str, usize),
    pub cli: bool,
    pub messages: Vec<String>,
    /// What `out` and `compare` do in the current pass of a diff.
    pub action: diff::Action,
    /// The two times of a diff; equal otherwise.
    pub diff_from: crate::model::Stamp,
    pub diff_to: crate::model::Stamp,
    /// State of `out` and `compare` statements between the passes of a diff.
    comparisons: HashMap<usize, diff::Comparison>,
    /// The polygons of the last `(area)` clause, with its input set (weak:
    /// the set may go, the polygons then no longer match) and id
    /// (`Engine::shared_area_ctx`).
    area_ctx_last: Option<(
        std::rc::Weak<Set>,
        Option<crate::model::Id>,
        Rc<area::AreaCtx>,
    )>,
    /// The cell ranges of those polygons per element kind and edge kind
    /// (`Engine::area_ranges`).
    area_ranges_last: Vec<(crate::store::Kind, bool, Rc<Vec<crate::geo::CodeRange>>)>,
    /// Bytes of the two above beyond the database areas, counted against
    /// the memory limit while they are kept (at most `AREA_KEEP_MAX`).
    area_kept_bytes: u64,
    /// While a member of a union runs whose result only the union reads
    /// (`union_only_reads`): the parts the union holds so far. A recursion
    /// down leaves out the elements they hold (`by_ids_new`).
    known: Vec<Rc<Set>>,
}

pub fn stmt_name(k: &StmtKind) -> &'static str {
    match k {
        StmtKind::Query { types, filters } => {
            query::standalone_name(types, filters).unwrap_or("query")
        }
        StmtKind::Union(_) => "union",
        StmtKind::Difference(..) => "difference",
        StmtKind::Recurse { .. } => "recurse",
        StmtKind::Item { .. } => "item",
        StmtKind::Out { .. } => "print",
        StmtKind::Foreach { .. } => "foreach",
        StmtKind::For { .. } => "for",
        StmtKind::If { .. } => "if",
        StmtKind::Complete { .. } => "complete",
        StmtKind::IsIn { .. } => "coord-query",
        StmtKind::MapToArea { .. } => "map-to-area",
        StmtKind::Make { .. } => "make",
        StmtKind::Convert { .. } => "convert",
        StmtKind::Retro { .. } => "retro",
        StmtKind::Timeline { .. } => "timeline",
        StmtKind::Compare { .. } => "compare",
        StmtKind::Unsupported(_) => "unsupported",
    }
}

#[cfg(test)]
thread_local! {
    /// Members of unions read the elements the union holds again.
    static KNOWN_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MEMORY_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// Ids that members of unions did not read (`recurse::split_known`).
    static KNOWN_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Parts visited when counting elements and bytes.
    static SIZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Elements of the parts that were merged (`Part::merged`).
    static MERGED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `st`, a member of a union into `into` followed by the member
/// `next`, is a recursion down (`>`, `>>`, `node(w.a)`, `way(r.a)`, with tag
/// filters at most) whose result nothing but the union reads: the next
/// member stores its result under the same name without reading it, or it
/// is the last member and has the name of the union. Such a member may
/// leave out the elements that the union already holds.
fn union_only_reads(st: &Stmt, next: Option<&Stmt>, into: &str) -> bool {
    let down = match &st.kind {
        StmtKind::Recurse { op, .. } => matches!(op, RecurseOp::Down | RecurseOp::DownRel),
        StmtKind::Query { types, filters } => {
            let recurse = |f: &Filter| {
                matches!(
                    f,
                    Filter::Recurse {
                        kind: RecurseFilter::W | RecurseFilter::R,
                        ..
                    }
                )
            };
            let tag = |f: &Filter| {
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
            !types.area
                && !types.derived
                && filters.iter().any(recurse)
                && filters.iter().all(|f| recurse(f) || tag(f))
        }
        _ => false,
    };
    if !down {
        return false;
    }
    match next {
        None => st.into == into,
        Some(n) => {
            let stores = match &n.kind {
                StmtKind::Query { .. }
                | StmtKind::Recurse { .. }
                | StmtKind::Union(_)
                | StmtKind::Difference(..)
                | StmtKind::Make { .. }
                | StmtKind::Convert { .. }
                | StmtKind::IsIn { .. }
                | StmtKind::MapToArea { .. } => true,
                StmtKind::Item { set } => *set != n.into,
                _ => false,
            };
            stores && n.into == st.into && !query::reads_set(n, &st.into)
        }
    }
}

/// Whether the script needs area support (decides area output and headers).
pub fn uses_areas(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|s| match &s.kind {
        StmtKind::IsIn { .. } | StmtKind::MapToArea { .. } => true,
        StmtKind::Query { types, filters } => {
            types.area || filters.iter().any(|f| matches!(f, Filter::Area { .. }))
        }
        StmtKind::Union(v) => uses_areas(v),
        StmtKind::Difference(a, b) => {
            uses_areas(std::slice::from_ref(a)) || uses_areas(std::slice::from_ref(b))
        }
        StmtKind::Foreach { body, .. }
        | StmtKind::For { body, .. }
        | StmtKind::Complete { body, .. }
        | StmtKind::Retro { body, .. }
        | StmtKind::Compare { body, .. } => uses_areas(body),
        StmtKind::If { then, els, .. } => uses_areas(then) || uses_areas(els),
        _ => false,
    })
}

/// Parse and run a query, writing the document to `w`.
pub fn run<W: Write>(
    db: &Db,
    src: &str,
    w: W,
    opts: &RunOptions,
) -> std::result::Result<Printer<W>, (Option<Printer<W>>, RunError)> {
    let script = match crate::ql::parse(src) {
        Ok(s) => s,
        Err(e) => return Err((None, RunError::Rejected(e.to_string()))),
    };
    let snap = match db.snapshot() {
        Ok(s) => s,
        Err(e) => return Err((None, RunError::Rejected(format!("runtime error: {e}")))),
    };
    run_script(&snap, script, w, opts, false)
}

/// Queries running in this process.
static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Worker threads for parallel sections (0 = not set: all cores).
static THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Set the size of the thread pool used for parallel sections.
pub fn set_threads(n: usize) {
    THREADS.store(n.max(1), std::sync::atomic::Ordering::Relaxed);
}

/// Pool size: as set, else half the CPUs of this process, at most 8.
/// Larger pools cost more in idle spinning of the workers between parallel
/// sections than they gain (measured on 16 threads: 8 is fastest).
fn threads() -> usize {
    match THREADS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => (cpus() / 2).clamp(1, 8),
        n => n,
    }
}

/// CPUs this process may use: its affinity mask and the CPU quota of its
/// cgroup (a container with `--cpus`), as `available_parallelism` reads
/// them. Read once.
fn cpus() -> usize {
    static CPUS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CPUS.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// CPUs of the host, which the run queue of /proc/loadavg is spread over
/// (inside a container too). Read once; `cpus()` if unknown.
fn host_cpus() -> usize {
    static HOST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *HOST.get_or_init(|| {
        std::fs::read_to_string("/sys/devices/system/cpu/online")
            .ok()
            .and_then(|s| count_cpus(&s))
            .unwrap_or_else(cpus)
            .max(cpus())
    })
}

/// Number of CPUs in a list such as `0-23` or `0-3,8-11,16`.
fn count_cpus(list: &str) -> Option<usize> {
    let mut n = 0;
    for part in list.trim().split(',') {
        n += match part.split_once('-') {
            Some((a, b)) => {
                b.parse::<usize>()
                    .ok()?
                    .checked_sub(a.parse::<usize>().ok()?)?
                    + 1
            }
            None => part.parse::<usize>().map(|_| 1).ok()?,
        };
    }
    (n > 0).then_some(n)
}

/// Runnable threads on the host (this one included), the fourth field of
/// /proc/loadavg (`runnable/total`). Read at most every 50 ms; 0 if
/// unknown.
fn runnable() -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CHECKED: AtomicU64 = AtomicU64::new(0);
    static RUNNABLE: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let now = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1;
    let last = CHECKED.load(Ordering::Relaxed);
    if last == 0 || now.saturating_sub(last) >= 50 {
        CHECKED.store(now, Ordering::Relaxed);
        let n = std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| s.split_whitespace().nth(3)?.split('/').next()?.parse().ok())
            .unwrap_or(0);
        RUNNABLE.store(n, Ordering::Relaxed);
    }
    RUNNABLE.load(Ordering::Relaxed) as usize
}

/// What `spread` decides on.
#[derive(Clone, Copy, Debug)]
struct Load {
    /// Threads of the pool.
    threads: usize,
    /// Queries running in this process, the asking one included.
    active: usize,
    /// CPUs this process may use (`cpus`).
    cpus: usize,
    /// CPUs of the host (`host_cpus`).
    host_cpus: usize,
    /// Runnable threads on the host, the asking one included (`runnable`).
    runnable: usize,
}

/// Whether a query may hand a parallel section to the pool: the pool must
/// find as many idle CPUs as it can use (its threads, at most the CPUs of
/// this process) on the host, where other processes run (e.g. queries
/// run as separate processes), and among the CPUs of this process, where
/// its other queries keep one each; and at most half as many queries as
/// the pool has threads may run in this process. The asking thread waits
/// while the pool works, so it does not count. Handing work to a saturated
/// machine only adds waiting; on a host with more CPUs than the pool, a
/// few other runnable threads leave room for it.
fn spread(l: Load) -> bool {
    if l.threads < 2 || l.active * 2 > l.threads {
        return false;
    }
    let need = l.threads.min(l.cpus);
    let host_idle = l.host_cpus.saturating_sub(l.runnable.saturating_sub(1));
    let own_idle = l.cpus.saturating_sub(l.active.saturating_sub(1));
    host_idle >= need && own_idle >= need
}

/// Whether a query may spread work over the thread pool (`spread`). Starts
/// the pool on first use. Outside a query (`import` or `replicate`, processes
/// of their own) the work stays on the calling thread, as in 0.2.8: there the
/// pool would not take turns with the queries of the server. The unit tests
/// call sections directly.
fn parallel_ok() -> bool {
    static POOL: std::sync::Once = std::sync::Once::new();
    let active = ACTIVE.load(std::sync::atomic::Ordering::Relaxed);
    if active == 0 && !cfg!(test) {
        return false;
    }
    let threads = threads();
    let ok = spread(Load {
        threads,
        active,
        cpus: cpus(),
        host_cpus: host_cpus(),
        runnable: runnable(),
    });
    if ok {
        // The pool starts on first use (fails harmlessly if already built).
        POOL.call_once(|| {
            let _ = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build_global();
        });
    }
    ok
}

/// How long a section keeps the thread pool before it gives way to the
/// section of another query that waits for it, and how long a section
/// works on its own thread before it waits for the pool (`par_run`).
const TURN: std::time::Duration = std::time::Duration::from_millis(10);

/// About how long a pool thread works on one run of items of a section
/// before it takes the next: a section gives way within about this after
/// its turn, and its last runs end about together.
const RUN: std::time::Duration = std::time::Duration::from_millis(1);

/// Sections on the thread pool now, of all queries: from when they queue
/// for it until their tasks end.
static ON_POOL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts a section on the pool (`ON_POOL`) while it lives.
struct OnPool;

impl OnPool {
    fn enter() -> OnPool {
        ON_POOL.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        OnPool
    }
}

impl Drop for OnPool {
    fn drop(&mut self) {
        ON_POOL.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Stops the other tasks of a section when a task panics (the panic
/// reaches the caller when they have ended).
struct StopOnPanic<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// `f` over `items`, each result handed to `sink` in input order; stops at
/// the first error. All parallel work of a query goes through here
/// (`par_parts`).
pub fn par_run<I: Sync, T: Send, E: Send>(
    items: &[I],
    min: usize,
    f: impl Fn(&I) -> std::result::Result<T, E> + Sync,
    mut sink: impl FnMut(T) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    for part in par_parts(items, min, &f, &mut sink)? {
        for r in part {
            sink(r)?;
        }
    }
    Ok(())
}

/// `f` over `items`, results in input order (`par_parts`).
pub fn par_map<I: Sync, T: Send>(items: &[I], min: usize, f: impl Fn(&I) -> T + Sync) -> Vec<T> {
    let mut out = Vec::with_capacity(items.len());
    let parts: std::result::Result<Vec<Vec<T>>, std::convert::Infallible> =
        par_parts(items, min, &|it| Ok(f(it)), |r| {
            out.push(r);
            Ok(())
        });
    let Ok(parts) = parts;
    for part in parts {
        out.extend(part);
    }
    out
}

/// Sorts `v` like `sort_unstable_by_key`, a long one on the thread pool.
pub fn par_sort_by_key<T: Send, K: Ord>(v: &mut [T], key: impl Fn(&T) -> K + Sync) {
    const MIN: usize = 1 << 16;
    if v.is_sorted_by_key(&key) {
        return;
    }
    if v.len() < MIN || rayon::current_thread_index().is_some() || !parallel_ok() {
        v.sort_unstable_by_key(key);
    } else {
        sort_halves(v, key);
    }
}

/// Splits `v` at the median, the halves at theirs and so on, then sorts the
/// parts. This works in place, and all but the first split run in parallel.
fn sort_halves<T: Send, K: Ord>(v: &mut [T], key: impl Fn(&T) -> K + Sync) {
    let mut parts = vec![v];
    for _ in 0..threads().next_power_of_two().ilog2() {
        parts = par_take(parts, |part| {
            let mid = part.len() / 2;
            if mid > 0 {
                part.select_nth_unstable_by_key(mid, &key);
            }
            let (low, high) = part.split_at_mut(mid);
            [low, high]
        })
        .into_iter()
        .flatten()
        .collect();
    }
    par_take(parts, |part| part.sort_unstable_by_key(&key));
}

/// `par_map` that hands each item over.
fn par_take<I: Send, T: Send>(items: Vec<I>, f: impl Fn(I) -> T + Sync) -> Vec<T> {
    let items: Vec<_> = items
        .into_iter()
        .map(|i| std::sync::Mutex::new(Some(i)))
        .collect();
    par_map(&items, 2, |i| f(i.lock().unwrap().take().unwrap()))
}

/// `f` over `items`, stopping at the first error. The results of the items
/// that run on the calling thread go to `one` as they come; those of the
/// thread pool follow them in the parts returned, in input order.
///
/// Sections of at least `min` items run on the thread pool while the host
/// has room for it (`parallel_ok`). Rayon takes a job from the queue of
/// the pool only when the jobs it runs do not have work left to hand out, so
/// the section of a light query used to wait for the whole running section
/// of another one (seconds). Hence: while another section is on the pool,
/// a section starts on its own thread, where a small one ends; after TURN
/// it queues for the pool, and a section on the pool that has had it for
/// TURN stops taking items when another one is there, and queues the rest
/// behind it. Sections take turns of about TURN; one alone on the pool
/// runs in one go.
///
/// On the pool a section is one task per pool thread (the first one queues
/// the others). Each takes runs of items that take about RUN (one slow
/// item, a chunk read from disk, holds one thread, not the others), at
/// most 1/64 of its share and smaller toward the end, until none are left
/// or it gives way. The
/// tasks never wait for each other: a pool thread that waits (as in a
/// rayon join) runs any queued job meanwhile, also the whole section of
/// another query, and the section it waits in ends only after that.
pub fn par_parts<I: Sync, T: Send, E: Send>(
    items: &[I],
    min: usize,
    f: &(impl Fn(&I) -> std::result::Result<T, E> + Sync),
    mut one: impl FnMut(T) -> std::result::Result<(), E>,
) -> std::result::Result<Vec<Vec<T>>, E> {
    let mut apply = |item: &I| one(f(item)?);
    let mut rest = items;
    // A nested section would wait for other work on the pool.
    if items.len() >= min.max(2) && rayon::current_thread_index().is_none() {
        rest = caller_prefix(items, &mut apply)?;
        if !rest.is_empty() && parallel_ok() {
            return pool_parts(rest, f);
        }
    }
    rest.iter().try_for_each(apply)?;
    Ok(Vec::new())
}

// Start on the calling thread while another section has the pool. Finish
// there too if the rest would take less than another turn at this rate.
fn caller_prefix<'a, I, E>(
    items: &'a [I],
    apply: &mut impl FnMut(&I) -> Result<(), E>,
) -> Result<&'a [I], E> {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    if ON_POOL.load(SeqCst) == 0 {
        return Ok(items);
    }
    let start = Instant::now();
    let mut done = 0;
    while done < items.len() && ON_POOL.load(Relaxed) > 0 && start.elapsed() < TURN {
        apply(&items[done])?;
        done += 1;
    }
    let rest = &items[done..];
    if done > 0
        && start.elapsed().as_nanos() * (rest.len() as u128) < TURN.as_nanos() * done as u128
    {
        rest.iter().try_for_each(apply)?;
        return Ok(&[]);
    }
    Ok(rest)
}

fn pool_parts<I: Sync, T: Send, E: Send>(
    rest: &[I],
    f: &(impl Fn(&I) -> Result<T, E> + Sync),
) -> Result<Vec<Vec<T>>, E> {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    let n = rest.len();
    let tasks = rayon::current_num_threads().min(n);
    // runs of at most 1/64 of the share of a thread (16 items at least): the
    // cost of items can change along a section (a city of long ways after
    // open land), and a run grown on cheap items must not take a whole
    // stretch of dear ones (1/16 cost the around tests of a railway query 8%)
    let most = (n / (tasks * 64)).max(16);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts: Mutex<Vec<(usize, Vec<T>)>> = Mutex::new(Vec::new());
    let failed: Mutex<Option<E>> = Mutex::new(None);
    let stop = std::sync::atomic::AtomicBool::new(false);
    // a section that gave way keeps the pool: the host load is checked
    // once, as for a section that runs in one go
    while next.load(SeqCst) < n && !stop.load(SeqCst) {
        let on = OnPool::enter();
        let started = std::sync::OnceLock::new();
        let (next, parts, failed, stop, started) = (&next, &parts, &failed, &stop, &started);
        let work = move || {
            let _panic = StopOnPanic(stop);
            let turn = *started.get_or_init(std::time::Instant::now);
            let mut mine = Vec::new();
            let mut k = 1;
            while !stop.load(Relaxed) && (ON_POOL.load(Relaxed) < 2 || turn.elapsed() < TURN) {
                let Some(range) = claim_run(next, n, tasks, k.min(most)) else {
                    break;
                };
                let start = Instant::now();
                let mut part = Vec::with_capacity(range.len());
                let result = rest[range.clone()]
                    .iter()
                    .try_for_each(|it| f(it).map(|v| part.push(v)));
                match result {
                    Ok(()) => mine.push((range.start, part)),
                    Err(e) => {
                        failed
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(e);
                        stop.store(true, Relaxed);
                        break;
                    }
                }
                k = next_run_size(range.len(), start.elapsed());
            }
            parts.lock().unwrap_or_else(|p| p.into_inner()).extend(mine);
        };
        spawn_tasks(tasks, &work);
        drop(on);
        if let Some(e) = failed.lock().unwrap_or_else(|p| p.into_inner()).take() {
            return Err(e);
        }
    }
    let mut parts = parts.into_inner().unwrap_or_else(|p| p.into_inner());
    parts.sort_unstable_by_key(|p| p.0);
    Ok(parts.into_iter().map(|p| p.1).collect())
}

// Toward the end take at most half the remaining share of one thread.
fn claim_run(
    next: &std::sync::atomic::AtomicUsize,
    n: usize,
    tasks: usize,
    want: usize,
) -> Option<std::ops::Range<usize>> {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    let left = n.saturating_sub(next.load(Relaxed));
    let take = want.min((left / (2 * tasks)).max(1));
    let start = next.fetch_add(take, SeqCst);
    (start < n).then(|| start..(start + take).min(n))
}

fn next_run_size(take: usize, took: Duration) -> usize {
    if took < RUN / 2 {
        take * 2
    } else if took > RUN * 2 {
        (take / 2).max(1)
    } else {
        take
    }
}

fn spawn_tasks(tasks: usize, work: &(impl Fn() + Sync)) {
    rayon::in_place_scope(|s| {
        // one task from this thread (one wake-up, as for a rayon job); it
        // queues the others on its pool thread, where idle threads take
        // them
        s.spawn(move |s| {
            for _ in 1..tasks {
                s.spawn(move |_| work());
            }
            work();
        });
    });
}

pub fn run_script<W: Write>(
    snap: &Snapshot,
    script: Script,
    w: W,
    opts: &RunOptions,
    jsonp: bool,
) -> std::result::Result<Printer<W>, (Option<Printer<W>>, RunError)> {
    let mut script = script;
    query::fuse_filter_pairs(&mut script.stmts);
    ACTIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _active = ActiveGuard;
    let area_level = uses_areas(&script.stmts);
    let ts = snap.info("osm_base").ok().flatten().unwrap_or_default();
    let area_ts = if area_level {
        Some(
            snap.info("area_base")
                .ok()
                .flatten()
                .unwrap_or_else(|| ts.clone()),
        )
    } else {
        None
    };
    let mut timeout = script.settings.timeout;
    if let Some(m) = opts.max_timeout {
        timeout = timeout.min(m);
    }
    let mut p = Printer::new(w, script.settings.out.clone());
    p.area_level = area_level;
    p.jsonp = jsonp;
    p.header(&ts, area_ts.as_deref());
    if let Some(b) = &script.settings.bbox {
        if b.south <= b.north {
            p.global_bbox(&(b.south, b.west, b.north, b.east));
        }
    }
    let started = Instant::now();
    let mut fetch = Fetch::new(snap);
    let settings = script.settings;
    let mem = std::sync::Arc::new(fetch::MemBudget::new(memory_limit(
        settings.maxsize,
        opts.max_maxsize,
    )));
    fetch.limits = fetch::Limits {
        deadline: Some(started + Duration::from_secs(timeout as u64)),
        cancel: opts.cancel.clone(),
        mem: Some(mem),
    };
    fetch::set_thread_limits(fetch.limits.clone());
    p.set_limits(&fetch.limits);
    let mut eng = Engine {
        f: fetch,
        frames: vec![HashMap::new()],
        set_keys: HashMap::new(),
        p,
        settings,
        started,
        timeout: Duration::from_secs(timeout as u64),
        derived_counter: 0,
        area_level,
        cur_stmt: ("", 0),
        cli: opts.cli,
        messages: Vec::new(),
        action: diff::Action::Positive,
        diff_from: crate::model::NOW,
        diff_to: crate::model::NOW,
        comparisons: HashMap::new(),
        area_ctx_last: None,
        area_ranges_last: Vec::new(),
        area_kept_bytes: 0,
        known: Vec::new(),
    };
    eng.f.set_time(eng.settings.date);
    let res = eng.run_passes(&script.stmts);
    let mut err = None;
    if let Err(e) = res {
        let msg = match e.downcast_ref::<Abort>() {
            Some(a) => a.0.clone(),
            None if fetch::is_interrupted(&e) => eng.interrupted_message(),
            None if e.is::<fetch::OutOfMemory>() => eng.out_of_memory_message(),
            None => format!("Query failed with the exception: {e}"),
        };
        let text = format!("runtime error: {msg}");
        if eng.p.failure().is_none() {
            eng.report(&text);
        }
        err = Some(text);
    }
    if let Some(m) = eng.p.failure() {
        err = Some(m.to_string());
    }
    if let Err(e) = eng.p.footer() {
        // the footer writes the last block of a PBF file
        if *eng.p.format() == OutFormat::Pbf {
            return Err((
                Some(eng.p),
                RunError::Runtime(format!(
                    "runtime error: Query failed with the exception: {e}"
                )),
            ));
        }
        return Err((None, RunError::Io(e)));
    }
    match err {
        Some(m) => Err((Some(eng.p), RunError::Runtime(m))),
        None => Ok(eng.p),
    }
}

/// Keep the old 2 GiB limit for queries without `[maxsize:]`. An explicit
/// value and the server cap get 10% extra, as the count is an estimate.
fn memory_limit(maxsize: Option<u64>, cap: Option<u64>) -> u64 {
    #[cfg(test)]
    if let Some(n) = MEMORY_LIMIT.get() {
        return n;
    }
    let with_margin = |n: u64| n.saturating_add(n / 10);
    let limit = maxsize.map_or(2 << 30, with_margin);
    cap.map_or(limit, |m| limit.min(with_margin(m)))
}

impl<'s, W: Write> Engine<'s, W> {
    /// Run a script: once, or for a diff at the first date and then at the
    /// second one, which is when output happens.
    fn run_passes(&mut self, stmts: &[Stmt]) -> Result<()> {
        if let Some(from) = self.settings.diff_from {
            self.diff_to = self.settings.date;
            self.diff_from = from;
            self.action = diff::Action::CollectLhs;
            self.f.set_time(from);
            self.exec_block(stmts)?;
            self.frames.last_mut().unwrap().clear();
            self.set_keys.clear();
            self.action = diff::Action::CollectRhs {
                deletions: self.settings.augmented,
            };
            self.f.set_time(self.diff_to);
        }
        self.exec_block(stmts)
    }

    /// Non-fatal error or remark: embedded in the output (HTTP) or kept
    /// for stderr (CLI).
    pub fn report(&mut self, text: &str) {
        if self.cli {
            eprintln!("{text}");
            self.messages.push(text.to_string());
        }
        if !self.cli || self.settings.out == OutFormat::Pbf {
            self.p.remark(text);
        }
    }

    pub fn lookup(&self, name: &str) -> Option<&Rc<Set>> {
        self.lookup_set_slot(name).map(|s| &s.whole().set)
    }

    /// The slot of `name`, unless it holds the result of `compare`. A clone
    /// keeps the set counted while other statements run.
    fn lookup_set_slot(&self, name: &str) -> Option<&Slot> {
        self.lookup_slot(name).filter(|s| s.diff.is_none())
    }

    /// The diff set stored under `name`.
    fn lookup_diff(&self, name: &str) -> Option<Rc<diff::DiffSet>> {
        self.frames
            .iter()
            .rev()
            .find_map(|f| f.get(name))
            .and_then(|s| s.diff.clone())
    }

    /// Store the result of `compare`.
    fn set_diff(&mut self, name: &str, d: diff::DiffSet) {
        self.set_keys.remove(name);
        let bytes = d.approx_bytes();
        let slot = Slot {
            diff: Some(Rc::new(d)),
            ..self.slot(Rc::default(), bytes)
        };
        self.frames
            .last_mut()
            .unwrap()
            .insert(name.to_string(), slot);
    }

    pub fn get(&self, name: &str) -> Rc<Set> {
        self.lookup(name).cloned().unwrap_or_default()
    }

    fn lookup_from(&self, depth: usize, name: &str) -> Option<&Rc<Set>> {
        self.frames[..depth]
            .iter()
            .rev()
            .find_map(|f| f.get(name))
            .filter(|s| s.diff.is_none())
            .map(|s| &s.whole().set)
    }

    pub fn set(&mut self, name: &str, s: Set) {
        self.set_rc(name, Rc::new(s));
    }

    pub fn set_rc(&mut self, name: &str, mut s: Rc<Set>) {
        if !s.derived.is_sorted_by_key(|d| d.id) {
            Rc::make_mut(&mut s).derived.sort_by_key(|d| d.id);
        }
        let slot = self.new_slot(s);
        self.set_slot(name, slot);
    }

    fn new_slot(&self, set: Rc<Set>) -> Slot {
        let bytes = set.approx_bytes();
        self.slot(set, bytes)
    }

    fn slot(&self, set: Rc<Set>, bytes: u64) -> Slot {
        Self::single(Part::new(set, bytes, self.f.limits.mem.clone()))
    }

    fn single(part: Part) -> Slot {
        Slot {
            value: StoredSet::Single(part),
            diff: None,
        }
    }

    fn stored(&self, list: Vec<Part>) -> Slot {
        Slot {
            value: StoredSet::Union(Rc::new(Parts {
                list: list.into(),
                whole: Default::default(),
            })),
            diff: None,
        }
    }

    /// Count bytes against the memory limit until the result is dropped.
    fn hold(&self, bytes: u64) -> Held {
        Held::new(bytes, self.f.limits.mem.clone())
    }

    /// Store a set that is already stored under another name (or in another
    /// frame): `.a;`, `.a->.b;` and the set a block statement takes into its
    /// frame share its elements and count once.
    fn set_slot(&mut self, name: &str, slot: Slot) {
        self.set_keys.remove(name);
        self.frames
            .last_mut()
            .unwrap()
            .insert(name.to_string(), slot);
    }

    fn lookup_slot(&self, name: &str) -> Option<&Slot> {
        self.frames.iter().rev().find_map(|f| f.get(name))
    }

    fn interrupted_message(&self) -> String {
        if self
            .f
            .limits
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            return "Query cancelled: the client closed the connection.".into();
        }
        format!(
            "Query timed out in \"{}\" at line {} after {} seconds.",
            self.cur_stmt.0,
            self.cur_stmt.1,
            self.started.elapsed().as_secs()
        )
    }

    /// Periodic resource check (timeout and cancellation).
    pub fn check(&self) -> Result<()> {
        if self.started.elapsed() > self.timeout || self.f.limits.expired() {
            return Err(Abort(self.interrupted_message()).into());
        }
        if let Some(m) = self.p.failure() {
            return Err(Abort(m.to_string()).into());
        }
        Ok(())
    }

    fn memory_limit(&self) -> u64 {
        self.f.limits.mem.as_ref().map_or(u64::MAX, |m| m.max)
    }

    fn out_of_memory_message(&self) -> String {
        format!(
            "Query run out of memory using about {} MB of RAM.",
            self.memory_limit() >> 20
        )
    }

    /// Bytes of the stored sets.
    fn stored_bytes(&self) -> u64 {
        self.f
            .limits
            .mem
            .as_ref()
            .map_or(0, |m| m.sets.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Forget what the last statement decoded.
    fn reset_mem_budget(&self) {
        if let Some(m) = &self.f.limits.mem {
            m.reset(self.area_kept_bytes);
        }
    }

    /// Fail when the stored sets plus `extra` bytes exceed the memory limit.
    pub fn check_memory(&self, extra: u64) -> Result<()> {
        if self
            .stored_bytes()
            .saturating_add(self.area_kept_bytes)
            .saturating_add(extra)
            > self.memory_limit()
        {
            return Err(Abort(self.out_of_memory_message()).into());
        }
        Ok(())
    }

    pub fn exec_block(&mut self, stmts: &[Stmt]) -> Result<()> {
        for s in stmts {
            self.exec(s)?;
        }
        Ok(())
    }

    pub fn exec(&mut self, s: &Stmt) -> Result<()> {
        self.cur_stmt = (stmt_name(&s.kind), s.line);
        self.check()?;
        self.exec_kind(s)?;
        self.cur_stmt = (stmt_name(&s.kind), s.line);
        self.check()?;
        self.check_memory(0)?;
        self.reset_mem_budget();
        Ok(())
    }

    fn exec_kind(&mut self, s: &Stmt) -> Result<()> {
        use StmtKind::*;
        match &s.kind {
            Query { .. }
            | Difference(..)
            | Recurse { .. }
            | Make { .. }
            | Convert { .. }
            | IsIn { .. }
            | MapToArea { .. }
            | Timeline { .. } => {
                let r = self.new_set(s)?;
                self.set(&s.into, r);
                Ok(())
            }
            Foreach { .. } | Complete { .. } | For { .. } | If { .. } | Retro { .. } => {
                self.exec_body(&s.kind)
            }
            Union(stmts) => self.union(stmts, &s.into),
            Item { set } => {
                self.copy_set(set, &s.into);
                Ok(())
            }
            Out { input, opts } => self.out(s, input, opts),
            Compare { input, delta, body } => self.compare(s, input, delta.as_ref(), body),
            Unsupported(name) => {
                Err(Abort(format!("The statement \"{name}\" is not supported.")).into())
            }
        }
    }

    /// The result of a statement that gives a new set.
    fn new_set(&mut self, s: &Stmt) -> Result<Set> {
        match &s.kind {
            StmtKind::Query { types, filters } => self.query(types, filters),
            StmtKind::Difference(a, b) => self.difference(a, b, &s.into),
            StmtKind::Recurse { op, input } => self.recurse(*op, &self.get(input)),
            StmtKind::Make { name, entries } => self.make(name, entries),
            StmtKind::Convert {
                input,
                name,
                entries,
            } => self.convert(&self.get(input), name, entries),
            StmtKind::IsIn { input, coord } => self.is_in(input, *coord),
            StmtKind::MapToArea { input } => self.map_to_area(&self.get(input)),
            StmtKind::Timeline { etype, id, version } => self.timeline(*etype, *id, *version),
            kind => unreachable!("{} does not give a new set", stmt_name(kind)),
        }
    }

    /// Statements that run a block of others.
    fn exec_body(&mut self, kind: &StmtKind) -> Result<()> {
        match kind {
            StmtKind::Foreach { input, var, body } => {
                self.foreach(input, var.as_deref().unwrap_or("_"), body)
            }
            StmtKind::Complete {
                input,
                var,
                limit,
                body,
            } => self.complete(
                input,
                var.as_deref().unwrap_or("_"),
                limit.unwrap_or(4096),
                body,
            ),
            StmtKind::For {
                input,
                var,
                key,
                body,
            } => self.for_loop(input, var.as_deref().unwrap_or("_"), key, body),
            StmtKind::If { cond, then, els } => {
                let v = self.eval_global(cond)?;
                self.exec_block(if eval::num::truthy(&v) { then } else { els })
            }
            StmtKind::Retro { date, body } => self.retro(date, body),
            _ => unreachable!("{} does not have a block", stmt_name(kind)),
        }
    }

    fn copy_set(&mut self, from: &str, into: &str) {
        if from == into {
            return;
        }
        match self.lookup_slot(from).cloned() {
            Some(slot) => self.set_slot(into, slot),
            None => self.set_rc(into, Rc::default()),
        }
    }

    fn out(&mut self, s: &Stmt, input: &str, opts: &OutOpts) -> Result<()> {
        if matches!(
            self.action,
            diff::Action::CollectLhs | diff::Action::CollectRhs { .. }
        ) {
            return self.print_comparison(s, input, opts);
        }
        let inp = self.get(input);
        self.p.action = self.action.element_frame();
        let r = self.print(&inp, opts);
        self.p.action = None;
        r
    }

    fn take_into_frame(&mut self, name: &str) {
        let caller = self.frames.len() - 2;
        let v = if self.frames[caller].contains_key(name) {
            self.frames[caller].remove(name)
        } else {
            self.frames[..caller]
                .iter()
                .rev()
                .find_map(|f| f.get(name))
                .cloned()
        };
        match v {
            Some(slot) => self.set_slot(name, slot),
            None => self.set_rc(name, Rc::default()),
        }
    }

    pub fn push_frame(&mut self) {
        self.frames.push(HashMap::new());
    }

    /// Leave a frame, dropping the sets made in it.
    pub fn drop_frame(&mut self) {
        self.frames.pop();
    }

    pub fn pop_frame_leak(&mut self, except: Option<&str>) {
        self.pop_and_leak(except)
    }

    fn pop_and_leak(&mut self, except: Option<&str>) {
        let f = self.frames.pop().unwrap();
        let caller = self.frames.last_mut().unwrap();
        for (k, v) in f {
            // As in C++, only sets leave a block, not the results of `compare`.
            if Some(k.as_str()) != except && v.diff.is_none() {
                caller.insert(k, v);
            }
        }
    }

    /// The parts of a union are merged at its end, in one pass. Two cases
    /// merge earlier, into `acc`: many parts (64 and more, when they outgrow
    /// twice the merged ones: `(.a; .b; .a; .b; ...)` with a million parts
    /// would hold a million copies), and large parts: once they take a
    /// quarter of the memory limit, or once all stored sets take half of it.
    /// A set that follows itself (`(.a; .a;)`) is taken once.
    fn union(&mut self, stmts: &[Stmt], into: &str) -> Result<()> {
        self.frames.push(HashMap::new());
        self.take_into_frame(into);
        let mut acc: Option<Part> = None;
        let mut parts: Vec<Part> = Vec::with_capacity(stmts.len().min(MANY_PARTS));
        let (mut parts_len, mut parts_bytes) = (0usize, 0u64);
        let mut last: Option<Slot> = None;
        for (i, st) in stmts.iter().enumerate() {
            self.union_member(st, stmts.get(i + 1), into, acc.as_ref(), &parts)?;
            let Some(slot) = self.lookup_set_slot(&st.into).cloned() else {
                continue;
            };
            if last.as_ref().is_some_and(|l| l.same_set(&slot)) {
                continue;
            }
            let start = parts.len();
            slot.append_to(&mut parts);
            last = Some(slot);
            let (len, bytes) = size(&parts[start..]);
            parts_len += len;
            parts_bytes += bytes;
            // The end merges the last part without a copy.
            if i + 1 == stmts.len()
                || !self.merge_early(acc.as_ref(), parts.len(), parts_len, parts_bytes)
            {
                continue;
            }
            let all = acc.take().into_iter().chain(parts.drain(..)).collect();
            acc = Some(Part::merged(all, self.f.has_read_history()));
            (parts_len, parts_bytes) = (0, 0);
            self.check_memory(0)?;
            self.check()?;
        }
        drop(last);
        // The frame goes first: the result of the last member stored under
        // the name of the union is then held by `parts` alone, and its
        // elements move into the result.
        self.pop_and_leak(Some(into));
        if let Some(a) = acc {
            parts.insert(0, a);
        }
        let slot = self.union_slot(parts);
        self.set_slot(into, slot);
        Ok(())
    }

    fn union_member(
        &mut self,
        st: &Stmt,
        next: Option<&Stmt>,
        into: &str,
        acc: Option<&Part>,
        parts: &[Part],
    ) -> Result<()> {
        #[cfg(test)]
        let off = KNOWN_OFF.get();
        #[cfg(not(test))]
        let off = false;
        if !off
            && !self.f.has_read_history()
            && union_only_reads(st, next, into)
            && !(parts.is_empty() && acc.is_none())
        {
            self.known = acc
                .into_iter()
                .chain(parts)
                .map(|p| p.set.clone())
                .collect();
        }
        let done = self.exec(st);
        self.known.clear();
        done
    }

    fn merge_early(
        &self,
        acc: Option<&Part>,
        count: usize,
        parts_len: usize,
        parts_bytes: u64,
    ) -> bool {
        if acc.is_none() && count == 1 {
            return false;
        }
        let (acc_len, acc_bytes) = acc.map_or((0, 0), |a| (a.set.len(), a.held.bytes));
        let many = count >= MANY_PARTS && parts_len > 2 * acc_len + 100_000;
        // Past half the limit the parts are merged once they are a
        // quarter of the merged ones or 256 MiB: parts that add little
        // do not each cost a merge.
        let large = self.stored_bytes() > self.memory_limit() / 2
            && (parts_bytes >= acc_bytes / 4 || parts_bytes >= 256 << 20);

        many || large || parts_bytes > self.memory_limit() / 4
    }

    fn union_slot(&self, mut parts: Vec<Part>) -> Slot {
        // Each pass of join_small sorts the remaining parts. Merge a wide
        // union in one pass even when most of its members are small.
        if parts.is_empty() {
            self.slot(Rc::default(), 0)
        } else if parts.len() < MANY_PARTS && self.can_wait(&parts) {
            join_small(&mut parts);
            self.stored(parts)
        } else {
            Self::single(Part::merged(parts, self.f.has_read_history()))
        }
    }

    /// Whether the union of the parts can wait until it is read (`Parts`): one
    /// is large, and the others hold a quarter of its elements at most. A
    /// double element counts twice until then, so there has to be memory.
    fn can_wait(&self, parts: &[Part]) -> bool {
        const LARGE: usize = 100;
        let large = parts.iter().map(|p| p.set.len()).max().unwrap_or(0);
        parts.len() > 1
            && large >= LARGE
            && (size(parts).0 - large) * 4 <= large
            && !self.f.has_read_history()
            && parts.iter().all(|p| p.set.derived.is_empty())
            && self.stored_bytes() <= self.memory_limit() / 4
    }

    fn difference(&mut self, a: &Stmt, b: &Stmt, into: &str) -> Result<Set> {
        self.frames.push(HashMap::new());
        self.exec(a)?;
        let left = self.lookup_set_slot(&a.into).cloned();
        self.exec(b)?;
        let acc = left.map_or_else(Set::default, |l| l.whole().set.minus(&self.get(&b.into)));
        self.pop_and_leak(Some(into));
        Ok(acc)
    }

    fn foreach(&mut self, input: &str, var: &str, body: &[Stmt]) -> Result<()> {
        let src = self
            .lookup_set_slot(input)
            .cloned()
            .unwrap_or_else(|| self.slot(Rc::default(), 0));
        self.set_rc(var, Rc::default());
        self.frames.push(HashMap::new());
        let elems = eval::ordered(&src.whole().set);
        let _list = self.hold(std::mem::size_of_val(&*elems) as u64);
        self.check_memory(0)?;
        for el in elems {
            let mut item = Set::default();
            el.add_to(&mut item);
            self.set(var, item);
            self.exec_block(body)?;
            self.check()?;
        }
        self.pop_and_leak(Some(var));
        Ok(())
    }

    fn complete(&mut self, input: &str, var: &str, limit: u64, body: &[Stmt]) -> Result<()> {
        self.frames.push(HashMap::new());
        let depth = self.frames.len() - 1;
        let mut cnt = 0u64;
        loop {
            let cur = self.lookup_from(depth, input).cloned().unwrap_or_default();
            self.set_rc(var, cur.clone());
            self.exec_block(body)?;
            let body_s = self.lookup(input).cloned().unwrap_or_default();
            let merged = cur.union(&body_s);
            let grown = merged.len() > cur.len();
            let bytes = merged.approx_bytes();
            let slot = self.slot(Rc::new(merged), bytes);
            self.frames[depth - 1].insert(input.to_string(), slot);
            cnt += 1;
            if !grown || cnt > limit {
                break;
            }
            self.check()?;
        }
        let cur = self.lookup_from(depth, input).cloned().unwrap_or_default();
        self.set_rc(var, cur);
        self.pop_and_leak(None);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        Load, count_cpus, par_map, par_run, par_sort_by_key, sort_halves, spread, threads,
    };
    use std::time::Duration;

    #[test]
    fn sorting_in_halves_sorts() {
        let mut x = 1u64;
        for len in [0, 1, 2, 3, 31, 33, 1000, 70_000] {
            for range in [1, 7, u64::MAX] {
                let mut v: Vec<(u64, usize)> = (0..len)
                    .map(|i| {
                        x = x
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        ((x >> 7) % range, i)
                    })
                    .collect();
                let mut want = v.clone();
                want.sort();
                let mut keyed = v.clone();
                sort_halves(&mut v, |e| *e);
                assert_eq!(v, want, "{len} {range}");
                par_sort_by_key(&mut keyed, |e| e.0);
                assert!(keyed.is_sorted_by_key(|e| e.0), "{len} {range}");
                keyed.sort();
                assert_eq!(keyed, want, "{len} {range}");
            }
        }
    }

    #[test]
    fn default_memory_limit() {
        let limit =
            |q, cap| super::memory_limit(crate::ql::parse(q).unwrap().settings.maxsize, cap);
        let plain = "node(1);out;";
        assert_eq!(limit(plain, None), 2 << 30);
        assert_eq!(limit(plain, Some(4 << 30)), 2 << 30);
        assert_eq!(limit(plain, Some(100 << 20)), 110 << 20);
        let size = 512u64 << 20;
        assert_eq!(
            limit("[maxsize:512Mi];node(1);out;", None),
            size + size / 10
        );
        assert_eq!(
            limit(r#"<osm-script element-limit="536870912"/>"#, None),
            size + size / 10
        );
        assert_eq!(
            limit("[maxsize:3Gi];node(1);out;", Some(100 << 20)),
            110 << 20
        );
    }

    /// The tests that time sections beside a long one run one at a time,
    /// and not beside the tests of other modules with long sections of
    /// their own (which take this too).
    pub(crate) fn pool_test() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Results in input order, as on one thread, for sections of any size.
    #[test]
    fn par_map_keeps_the_order() {
        for len in [0, 1, 2, 7, 511, 512, 513, 100_000, 1_000_000] {
            let items: Vec<u64> = (0..len).collect();
            let want: Vec<u64> = items.iter().map(|x| x * 3 + 1).collect();
            assert_eq!(par_map(&items, 512, |x| x * 3 + 1), want, "{len}");
            assert_eq!(par_map(&items, 2, |x| x * 3 + 1), want, "{len}");
        }
    }

    /// A section inside a section (on a pool thread) finishes.
    #[test]
    fn par_map_nested() {
        let outer: Vec<u64> = (0..32).collect();
        let inner: Vec<u64> = (0..10_000).collect();
        let got = par_map(&outer, 2, |&k| {
            par_map(&inner, 2, |x| x + k).iter().sum::<u64>()
        });
        let want: Vec<u64> = outer
            .iter()
            .map(|&k| inner.iter().map(|x| x + k).sum())
            .collect();
        assert_eq!(got, want);
    }

    /// An error of an item or of the sink ends the section; the sink has
    /// seen the results before it, in order, or none.
    #[test]
    fn par_run_stops_at_the_first_error() {
        let items: Vec<u32> = (0..200_000).collect();
        let mut sunk = Vec::new();
        let r = par_run(
            &items,
            8,
            |&x| if x == 5000 { Err(x) } else { Ok(x) },
            |x| {
                sunk.push(x);
                Ok(())
            },
        );
        assert_eq!(r, Err(5000));
        assert!(
            sunk.iter().copied().eq(0..sunk.len() as u32) && sunk.len() <= 5000,
            "{}",
            sunk.len()
        );
        let mut n = 0;
        let r = par_run(
            &items,
            8,
            |&x| Ok::<u32, u32>(x),
            |x| {
                n += 1;
                if x == 7 { Err(x) } else { Ok(()) }
            },
        );
        assert_eq!((r, n), (Err(7), 8));
        // below `min`: on this thread
        let r: Result<(), ()> = par_run(
            &items[..7],
            8,
            |_| {
                assert!(rayon::current_thread_index().is_none());
                Ok(())
            },
            |_| Ok(()),
        );
        assert!(r.is_ok());
    }

    /// Runs `second` while a long section of another thread (400 items of
    /// 2 ms per pool thread, about 0.8 s on the pool) has the pool. Returns
    /// whether the long section used the pool, and whether it was still
    /// running when `second` ended.
    fn beside_a_long_section(second: impl FnOnce()) -> (bool, bool) {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let long_done = AtomicBool::new(false);
        let on_pool = AtomicBool::new(false);
        let mut running = false;
        std::thread::scope(|s| {
            s.spawn(|| {
                let items: Vec<usize> = (0..400 * threads()).collect();
                let got = par_map(&items, 2, |&x| {
                    if rayon::current_thread_index().is_some() {
                        on_pool.store(true, SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                    x * 2
                });
                assert!(got.iter().copied().eq(items.iter().map(|x| x * 2)));
                long_done.store(true, SeqCst);
            });
            std::thread::sleep(Duration::from_millis(200));
            second();
            running = !long_done.load(SeqCst);
        });
        let used = on_pool.load(SeqCst);
        if !used {
            // vacuous when the host did not have room for the pool
            eprintln!("beside_a_long_section: the pool was not used");
        }
        (used, running)
    }

    /// A small section does not wait for the long section of another
    /// query on the pool (with one rayon job per section it waited for all
    /// of it: rayon takes a new job only when the running ones do not have
    /// work left to hand out).
    #[test]
    fn small_section_does_not_wait_for_a_long_one() {
        let _one = pool_test();
        let mut took = Duration::ZERO;
        let (busy, _) = beside_a_long_section(|| {
            let items: Vec<u32> = (0..64).collect();
            let start = std::time::Instant::now();
            assert_eq!(par_map(&items, 2, |x| x + 1), (1..65).collect::<Vec<u32>>());
            took = start.elapsed();
        });
        assert!(!busy || took < Duration::from_millis(50), "{took:?}");
    }

    /// A large section gets turns on the pool beside the long section of
    /// another query, and ends first (it waited for all of it), with its
    /// results in order across its own work and the turns.
    #[test]
    fn large_sections_take_turns() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let _one = pool_test();
        let on_pool = AtomicBool::new(false);
        let (busy, long_running) = beside_a_long_section(|| {
            let items: Vec<usize> = (0..50 * threads()).collect();
            let got = par_map(&items, 2, |&x| {
                if rayon::current_thread_index().is_some() {
                    on_pool.store(true, SeqCst);
                }
                std::thread::sleep(Duration::from_millis(2));
                x + 1
            });
            assert!(got.iter().copied().eq(items.iter().map(|x| x + 1)));
        });
        assert!(
            !busy || (on_pool.load(SeqCst) && long_running),
            "{} {long_running}",
            on_pool.load(SeqCst)
        );
    }

    /// No active query (0 used to wrap in `active - 1`): the host has room.
    /// (`parallel_ok` keeps sections outside a query off the pool.)
    #[test]
    fn spread_without_an_active_query() {
        assert!(spread(Load {
            active: 0,
            ..HOST24
        }));
    }

    /// A section that has to go to the pool beside the long section of
    /// another query waits about a TURN, not for the other section (on
    /// 0.2.8 all of its remaining 0.6 s).
    #[test]
    fn medium_section_waits_about_a_turn() {
        let _one = pool_test();
        let mut took = Duration::ZERO;
        let (busy, _) = beside_a_long_section(|| {
            let items: Vec<u32> = (0..40).collect();
            let start = std::time::Instant::now();
            let got = par_map(&items, 2, |&x| {
                std::thread::sleep(Duration::from_millis(1));
                x + 1
            });
            took = start.elapsed();
            assert!(got.iter().copied().eq(1..41));
        });
        assert!(!busy || took < Duration::from_millis(100), "{took:?}");
    }

    /// The rest of a section after its TURN on its own thread ends there
    /// when it takes less than another TURN, instead of waiting for the
    /// pool. A host that stalls in the first TURN makes the rest look long,
    /// and it goes to the pool as it should: one try of ten has to stay.
    #[test]
    fn small_rest_ends_on_its_own_thread() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let _one = pool_test();
        let mut stayed = false;
        let (busy, _) = beside_a_long_section(|| {
            let items: Vec<u32> = (0..12).collect();
            stayed = (0..10).any(|_| {
                let on_pool = AtomicBool::new(false);
                let got = par_map(&items, 2, |&x| {
                    if rayon::current_thread_index().is_some() {
                        on_pool.store(true, SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    x
                });
                assert!(got.iter().copied().eq(0..12));
                !on_pool.load(SeqCst)
            });
        });
        assert!(!busy || stayed, "went to the pool in every try");
    }

    /// A pool of 8 on a host of 24 CPUs without a quota, one query.
    const HOST24: Load = Load {
        threads: 8,
        active: 1,
        cpus: 24,
        host_cpus: 24,
        runnable: 1,
    };

    /// The pool goes to work while the host has as many idle CPUs as the
    /// pool has threads: up to 17 runnable threads on 24 CPUs (16 others
    /// and the asking one), where a run queue of 5 used to keep a query on
    /// one thread.
    #[test]
    fn spread_while_the_host_has_room() {
        for runnable in [0, 1, 3, 5, 9, 17] {
            assert!(spread(Load { runnable, ..HOST24 }), "{runnable}");
        }
        for runnable in [18, 24, 100] {
            assert!(!spread(Load { runnable, ..HOST24 }), "{runnable}");
        }
        // 16 CPUs: up to 9 runnable
        assert!(spread(Load {
            host_cpus: 16,
            cpus: 16,
            runnable: 9,
            ..HOST24
        }));
        assert!(!spread(Load {
            host_cpus: 16,
            cpus: 16,
            runnable: 10,
            ..HOST24
        }));
        // a pool larger than the CPUs needs them all idle
        assert!(spread(Load {
            host_cpus: 4,
            cpus: 4,
            runnable: 1,
            ..HOST24
        }));
        assert!(!spread(Load {
            host_cpus: 4,
            cpus: 4,
            runnable: 2,
            ..HOST24
        }));
        // 4 CPUs, a pool of 2 (the default): up to 3 runnable
        let small = Load {
            threads: 2,
            active: 1,
            cpus: 4,
            host_cpus: 4,
            runnable: 3,
        };
        assert!(spread(small));
        assert!(!spread(Load {
            runnable: 4,
            ..small
        }));
    }

    /// Queries in this process: at most half as many as the pool has
    /// threads, and each other one keeps one of the CPUs of the process.
    #[test]
    fn spread_with_other_queries() {
        for active in 1..=4 {
            assert!(
                spread(Load {
                    active,
                    runnable: active + 2,
                    ..HOST24
                }),
                "{active}"
            );
        }
        assert!(!spread(Load {
            active: 5,
            ..HOST24
        }));
        // a quota of 8 CPUs (a container with --cpus 8) and a pool of 8:
        // one query only; the host does not matter
        let quota = Load { cpus: 8, ..HOST24 };
        assert!(spread(quota));
        assert!(!spread(Load { active: 2, ..quota }));
        // the default pool of half the quota: up to 2 queries
        let half = Load {
            threads: 4,
            ..quota
        };
        assert!(spread(Load { active: 2, ..half }));
        assert!(!spread(Load { active: 3, ..half }));
        // a pool of one thread never spreads
        assert!(!spread(Load {
            threads: 1,
            ..HOST24
        }));
    }

    /// More runnable threads or queries never turn a refusal into a yes.
    #[test]
    fn spread_is_monotone() {
        for host_cpus in [2, 4, 8, 16, 24, 64] {
            for cpus in [1, 2, 4, 8, host_cpus] {
                for threads in [1, 2, 4, 8] {
                    for active in 1..6 {
                        let mut was = true;
                        for runnable in 0..80 {
                            let now = spread(Load {
                                threads,
                                active,
                                cpus,
                                host_cpus,
                                runnable,
                            });
                            assert!(
                                was || !now,
                                "{threads} {active} {cpus} {host_cpus} {runnable}"
                            );
                            was = now;
                            assert!(
                                !now || spread(Load {
                                    threads,
                                    active: active.max(2) - 1,
                                    cpus,
                                    host_cpus,
                                    runnable
                                })
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cpu_lists() {
        assert_eq!(count_cpus("0-23\n"), Some(24));
        assert_eq!(count_cpus("0"), Some(1));
        assert_eq!(count_cpus("0-3,8-11,16"), Some(9));
        assert_eq!(count_cpus(""), None);
        assert_eq!(count_cpus("3-1"), None);
        assert_eq!(count_cpus("x"), None);
    }
}

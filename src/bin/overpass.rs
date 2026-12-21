use anyhow::Result;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Functions of mimalloc (linked through the mimalloc crate) for the bulk
// import (`overpass::bulk::Allocator`).
unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_option_get(option: i32) -> std::ffi::c_long;
    fn mi_option_set(option: i32, value: std::ffi::c_long);
}

/// `mi_option_purge_delay` (mimalloc 3, libmimalloc-sys 0.1.49; the same id
/// in mimalloc 2): ms before freed memory is given back to the system, 1000
/// by default. Check the id whenever mimalloc is updated.
const PURGE_DELAY: i32 = 15;
/// The purge delay while freed memory is to go back soon. (For the whole
/// import, 100 ms made Germany 2-3 s slower for no lower peak, and 0 ms
/// 16 s slower for a peak 15 % lower.)
const QUICK_PURGE_MS: std::ffi::c_long = 100;

/// The purge delay of the import, restored after a quick release.
static PURGE_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1000);

fn mi_release() {
    // SAFETY: mi_collect takes no pointers; it frees the empty pages of
    // this thread and gives memory without live blocks back to the system.
    unsafe { mi_collect(true) }
}

fn mi_keep() {
    // SAFETY: as in `mi_quick`; -1: no purging at all.
    unsafe { mi_option_set(PURGE_DELAY, -1) }
}

fn mi_quick(on: bool) {
    let ms = if on { QUICK_PURGE_MS } else { PURGE_MS.load(std::sync::atomic::Ordering::Relaxed) as std::ffi::c_long };
    // SAFETY: no pointers; the option id is in range (mimalloc checks it and
    // ignores one that is not). mimalloc stores the value with a plain,
    // aligned `long` write that other threads may read meanwhile: they see
    // the old or the new delay, either of which is valid.
    unsafe { mi_option_set(PURGE_DELAY, ms) }
}

/// Hand the import the allocator hooks.
fn import_allocator() {
    // SAFETY: no pointers; reads the option (from the environment the first
    // time), before the import starts its threads.
    let ms = unsafe { mi_option_get(PURGE_DELAY) };
    PURGE_MS.store(ms as i64, std::sync::atomic::Ordering::Relaxed);
    overpass::bulk::set_allocator(overpass::bulk::Allocator { release: mi_release, quick: mi_quick, keep: mi_keep });
}

use clap::{Parser, Subcommand};
use overpass::import::{ImportOptions, ImportReport, import_file_with, set_base_timestamp};
use overpass::exec::{RunError, RunOptions};
use overpass::say;
use overpass::store::Db;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "overpass", about = "Overpass API server and tools")]
struct Cli {
    /// Database directory.
    #[arg(long, global = true, default_value = "data/db")]
    db: PathBuf,
    /// Worker threads for parallel decoding and formatting (default: half the cores, at most 8; 1 = serial).
    #[arg(long, global = true, env = "OVERPASS_THREADS")]
    threads: Option<usize>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Load .osm.pbf, .osm or .osc files (.osm/.osc also as .gz or .bz2; `-` for
    /// OSM XML on stdin). Into an empty database, a sorted OSM file (nodes,
    /// ways, relations) is bulk loaded; this scales to the whole planet.
    Import {
        files: Vec<PathBuf>,
        /// Data timestamp for output headers (default: replication timestamp
        /// of a .pbf header, else the newest element timestamp).
        #[arg(long)]
        timestamp: Option<String>,
        /// Store meta data (version, timestamp, changeset, user): yes or no.
        #[arg(long, default_value = "yes", value_parser = ["yes", "no"])]
        meta: String,
        /// Build the areas at the end of an import into an empty database,
        /// as make-areas does: yes or no. The in-memory import builds them
        /// from the data it holds while it writes (its remarks about broken
        /// relations are not listed; make-areas lists them).
        #[arg(long, default_value = "yes", value_parser = ["yes", "no"])]
        areas: String,
        /// Memory for a bulk import, in MiB. On Linux, a PBF file is imported
        /// in memory (much faster) when this is at least 4096, and at least
        /// 3072 plus 32 per thread, 192 per packing thread (as many as fit
        /// in a quarter of this, at least 4) and twice the size of the file (and
        /// without --attic or --history, for a file whose header says it is
        /// sorted by type and id, as osmium sort writes it; an unsorted file
        /// is imported again the other way). Otherwise the import sorts in
        /// temporary files within this budget.
        #[arg(long, default_value_t = 1024, env = "OVERPASS_IMPORT_MEMORY")]
        memory: usize,
        /// Directory for temporary files (default: inside the database directory).
        #[arg(long)]
        tmp: Option<PathBuf>,
        /// Keep the history of elements from now on (attic data): needed for
        /// [date:], [diff:], [adiff:], retro, timeline and changed.
        #[arg(long)]
        attic: bool,
        /// The file holds several versions of elements (.osh and .osh.pbf
        /// files count as such anyway). Implies --attic.
        #[arg(long)]
        history: bool,
        /// History file: keep the history from this date on (YYYY-MM-DD or
        /// YYYY-MM-DDTHH:MM:SSZ). Of earlier versions, only the one in effect
        /// then is kept. The C++ Overpass instances start at 2012-09-12.
        #[arg(long, env = "OVERPASS_HISTORY_SINCE")]
        since: Option<String>,
    },
    /// Apply OsmChange files in one transaction.
    Update {
        files: Vec<PathBuf>,
        #[arg(long)]
        timestamp: Option<String>,
    },
    /// Keep the database current with replication diffs (minutely, hourly or
    /// daily), e.g. https://planet.openstreetmap.org/replication/minute.
    Replicate {
        /// Replication base URL (default: from the header of the imported .pbf).
        #[arg(long)]
        url: Option<String>,
        /// Continue after this sequence number (default: the last applied one,
        /// else derived from the data timestamp).
        #[arg(long)]
        sequence: Option<u64>,
        /// Apply the available diffs and exit.
        #[arg(long)]
        once: bool,
        /// Seconds between checks for new diffs.
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Diffs applied per transaction.
        #[arg(long, default_value_t = 60)]
        batch: usize,
        /// Seconds one download (a state file or a diff) may take.
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
    /// Build areas from multipolygon/boundary relations (C++ areas.osm3s rules),
    /// replacing the stored ones.
    MakeAreas {
        /// Memory for sorting, in MiB.
        #[arg(long, default_value_t = 256)]
        memory: usize,
        /// Print only the summary, not the remarks about broken relations.
        #[arg(long)]
        quiet: bool,
    },
    /// Show the database state (timestamps, replication, size).
    Info,
    /// Check the box and flags of ways against their nodes (a random
    /// sample of id buckets; 0 = all ways) and optionally compute the
    /// ways with problems again.
    CheckWays {
        #[arg(long, default_value_t = 1000)]
        sample: usize,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long)]
        repair: bool,
    },
    /// Rewrite the database file without unused pages.
    Compact,
    /// Convert a database of storage format 1 (written by overpass-rust
    /// 0.3 and earlier) to storage format 2, attic data included.
    Migrate {
        /// Write the converted database into this new directory and keep
        /// the old one (default: replace the database in place; that needs
        /// free space for a second copy while it runs).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Serve the Overpass API over HTTP.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
        /// Maximum number of queries running at the same time.
        #[arg(long)]
        max_concurrent: Option<usize>,
        /// Upper bound for the [timeout:] a query may request, in seconds.
        #[arg(long, default_value_t = 1800)]
        max_timeout: u32,
        /// Upper bound for the [maxsize:] a query may request, in bytes.
        #[arg(long, default_value_t = 4 << 30)]
        max_maxsize: u64,
        /// Upper bound for the sum of [maxsize:] over the running queries,
        /// in bytes, like the --space of the C++ dispatcher. A query waits
        /// for room as for a slot. Default: no bound.
        #[arg(long)]
        max_space: Option<u64>,
        /// Largest accepted query text, in bytes.
        #[arg(long, default_value_t = 1 << 20)]
        max_query_size: usize,
        /// Bytes of answers that may wait on disk (in TMPDIR) for clients that
        /// read slower than the query writes, over all queries. The query does
        /// not wait for such a client; when this is used up, it does, until its
        /// [timeout:] + 30 s. 0: queries always wait for their clients.
        #[arg(long, default_value_t = 4 << 30)]
        spool_max: u64,
    },
    /// Run an Overpass QL query (from a file, or stdin when omitted).
    Query {
        file: Option<PathBuf>,
        /// Query text given directly.
        #[arg(long, short = 'q')]
        request: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(n) = cli.threads {
        rayon::ThreadPoolBuilder::new().num_threads(n.max(1)).build_global()?;
        overpass::exec::set_threads(n);
    }
    match cli.cmd {
        Cmd::Import { files, timestamp, meta, areas, memory, tmp, attic, history, since } => {
            import_allocator();
            let since = match since.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => Some(overpass::model::parse_timestamp(s).ok_or_else(|| anyhow::anyhow!("--since: not a date: {s}"))?),
                None => None,
            };
            let db = Db::open(&cli.db)?;
            db.check_complete(&cli.db)?;
            let start = Instant::now();
            let mut report = ImportReport::default();
            // Areas of a load into an empty database only (not of diffs
            // applied to one); the import builds those of one file itself,
            // else make-areas runs at the end.
            let areas = areas == "yes" && db.is_empty()?;
            let opts = ImportOptions { tmp, memory: memory << 20, meta: meta == "yes", attic: attic || history || since.is_some(), history: history || since.is_some(), since, areas: areas && files.len() == 1 };
            for f in &files {
                import_file_with(&db, f, &opts, &mut report)?;
            }
            set_base_timestamp(&db, timestamp.as_deref(), &report)?;
            say!("applied {} elements in {:.2?}", report.elements, start.elapsed());
            if let Some(r) = &report.areas {
                say!("built {} of {} candidate areas during the import ({} remarks; make-areas lists them)", r.created, r.candidates, r.remarks.len());
            } else if areas {
                let t = Instant::now();
                let r = overpass::update::areas::make_areas_with(&db, &cli.db.join("areas-tmp"), (memory << 20).max(256 << 20))?;
                say!("built {} of {} candidate areas in {:.2?} ({} remarks; make-areas lists them)", r.created, r.candidates, t.elapsed(), r.remarks.len());
            }
            // Chunks rewritten by later batches leave free pages behind.
            let (used, size) = db.usage()?;
            if size - used > (used / 8).max(16 << 20) && !db.used_by_others()? {
                db.compact(&cli.db)?;
                say!("compacted {} MB to {} MB", size >> 20, used >> 20);
            }
            say!("database ready in {:.2?}", start.elapsed());
        }
        Cmd::Compact => {
            let db = Db::open(&cli.db)?;
            let (used, size) = db.usage()?;
            db.compact(&cli.db)?;
            say!("compacted {} MB to {} MB", size >> 20, used >> 20);
        }
        Cmd::Migrate { out } => {
            let start = Instant::now();
            let r = overpass::migrate::migrate(&cli.db, out.as_deref())?;
            say!("converted to storage format 2 in {:.2?}: {} records copied, {} meta records in {} chunks", start.elapsed(), r.copied, r.metas, r.meta_chunks);
        }
        Cmd::Update { files, timestamp } => {
            let db = Db::open(&cli.db)?;
            db.check_complete(&cli.db)?;
            let start = Instant::now();
            let mut report = ImportReport::default();
            overpass::import::update_files(&db, &files, timestamp.as_deref(), &mut report)?;
            say!("applied {} elements in {:.2?}", report.elements, start.elapsed());
        }
        Cmd::Replicate { url, sequence, once, interval, batch, timeout } => {
            let db = Db::open(&cli.db)?;
            db.check_complete(&cli.db)?;
            let opts = overpass::replicate::ReplicateOptions { url, sequence, once, interval: std::time::Duration::from_secs(interval), batch, timeout: std::time::Duration::from_secs(timeout) };
            overpass::replicate::run(&db, &opts)?;
        }
        Cmd::Info => {
            let db = Db::open_read(&cli.db, 8)?;
            let snap = db.snapshot()?;
            for k in ["format", "osm_base", "area_base", "meta", "attic", "replication_url", "replication_sequence", "replication_timestamp"] {
                if let Some(v) = snap.info(k)? {
                    println!("{k}: {v}");
                }
            }
            let (used, size) = db.usage()?;
            println!("size: {} MiB ({} MiB in use)", size >> 20, used >> 20);
        }
        Cmd::CheckWays { sample, seed, repair } => {
            let db = Db::open(&cli.db)?;
            db.check_complete(&cli.db)?;
            let (n, problems) = overpass::update::check::check_ways(&db, sample, seed)?;
            for p in &problems {
                println!("way {}: {}", p.way, p.what);
            }
            println!("{n} ways checked, {} with problems", problems.len());
            if repair && !problems.is_empty() {
                let mut ids: Vec<u64> = problems.iter().map(|p| p.way).collect();
                ids.dedup();
                overpass::update::check::repair_ways(&db, &ids)?;
                println!("{} ways computed again", ids.len());
            }
            if !problems.is_empty() && !repair {
                std::process::exit(1);
            }
        }
        Cmd::MakeAreas { memory, quiet } => {
            let db = Db::open(&cli.db)?;
            db.check_complete(&cli.db)?;
            let start = Instant::now();
            let tmp = cli.db.join("areas-tmp");
            let r = overpass::update::areas::make_areas_with(&db, &tmp, memory << 20)?;
            for m in r.remarks.iter().filter(|_| !quiet) {
                say!("runtime remark: {m}");
            }
            say!("built {} of {} candidate areas in {:.2?} ({} kept from the last build)", r.created, r.candidates, start.elapsed(), r.kept);
        }
        Cmd::Serve { listen, max_concurrent, max_timeout, max_maxsize, max_space, max_query_size, spool_max } => {
            let mut cfg = overpass::server::ServerConfig { max_timeout: Some(max_timeout), max_maxsize: Some(max_maxsize), max_space, max_query_len: max_query_size, spool_max, ..Default::default() };
            if let Some(m) = max_concurrent {
                cfg.max_concurrent = m;
            }
            let db = std::sync::Arc::new(Db::open_read(&cli.db, cfg.max_concurrent as u32 + 16)?);
            // Large stacks: query evaluation recurses over the statement tree.
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(64 << 20).build()?;
            rt.block_on(overpass::server::serve(db, &listen, cfg))?;
        }
        Cmd::Query { file, request } => {
            let src = match (request, file) {
                (Some(r), _) => r,
                (None, Some(f)) => std::fs::read_to_string(f)?,
                (None, None) => {
                    let mut s = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                    s
                }
            };
            let db = Db::open_read(&cli.db, 8)?;
            let stdout = std::io::stdout();
            let out = std::io::BufWriter::new(stdout.lock());
            let opts = RunOptions { cli: true, ..Default::default() };
            match overpass::exec::run(&db, &src, out, &opts) {
                Ok(_) => {}
                Err((_, RunError::Rejected(m))) => {
                    eprintln!("{m}");
                }
                Err((_, RunError::Runtime(m))) => {
                    eprintln!("{m}");
                    std::process::exit(2);
                }
                Err((_, RunError::Io(e))) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

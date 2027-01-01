use anyhow::Result;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use clap::{Args, Parser, Subcommand};
use overpass::exec::{RunError, RunOptions};
use overpass::import::{ImportOptions, ImportReport, import_files};
use overpass::replicate::ReplicateOptions;
use overpass::say;
use overpass::server::ServerConfig;
use overpass::store::{Db, INDEX_THREADS};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
    /// At the end, the areas are built from multipolygon and boundary
    /// relations (rules of the C++ areas.osm3s).
    Import(ImportArgs),
    /// Apply OsmChange files in one transaction, with the areas they change.
    /// Builds all areas first if they are missing or from a version that built
    /// them differently, also without files.
    Update {
        files: Vec<PathBuf>,
        #[arg(long)]
        timestamp: Option<String>,
    },
    /// Keep the database current with replication diffs (minutely, hourly or
    /// daily), e.g. https://planet.openstreetmap.org/replication/minute.
    /// Areas are updated with the data. As `update`, it first builds all areas if needed.
    Replicate(ReplicateArgs),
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
    /// Serve the Overpass API over HTTP.
    Serve(ServeArgs),
    /// Run an Overpass QL query (from a file, or stdin when omitted).
    Query {
        file: Option<PathBuf>,
        /// Query text given directly.
        #[arg(long, short = 'q')]
        request: Option<String>,
    },
}

#[derive(Args)]
struct ImportArgs {
    files: Vec<PathBuf>,
    /// Data timestamp for output headers (default: replication timestamp
    /// of a .pbf header, else the newest element timestamp).
    #[arg(long)]
    timestamp: Option<String>,
    /// Store meta data (version, timestamp, changeset, user): yes or no.
    #[arg(long, default_value = "yes", value_parser = ["yes", "no"])]
    meta: String,
    /// Memory for sorting during a bulk import and for its areas, in MiB.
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
}

#[derive(Args)]
struct ReplicateArgs {
    /// Replication base URL (default: from the header of the imported .pbf).
    #[arg(long, env = "OVERPASS_REPLICATE_URL")]
    url: Option<String>,
    /// Continue after this sequence number (default: the last applied one,
    /// else derived from the data timestamp).
    #[arg(long)]
    sequence: Option<u64>,
    /// Apply the available diffs and exit.
    #[arg(long)]
    once: bool,
    /// Seconds between checks for new diffs.
    #[arg(long, default_value_t = 60, env = "OVERPASS_REPLICATE_INTERVAL")]
    interval: u64,
    /// Diffs applied per transaction.
    #[arg(long, default_value_t = 60, env = "OVERPASS_REPLICATE_BATCH")]
    batch: usize,
    /// Seconds one download (a state file or a diff) may take.
    #[arg(long, default_value_t = 180, env = "OVERPASS_REPLICATE_TIMEOUT")]
    timeout: u64,
}

#[derive(Args)]
struct ServeArgs {
    /// Address and port to listen on.
    #[arg(long, default_value = "127.0.0.1:8080", env = "OVERPASS_LISTEN")]
    listen: String,
    /// Maximum number of queries running at the same time.
    #[arg(long, env = "OVERPASS_MAX_CONCURRENT")]
    max_concurrent: Option<usize>,
    /// Threads that read indexes from disk beside the threads of the queries, shared by all of them (0 = none).
    #[arg(long, env = "OVERPASS_INDEX_THREADS", default_value_t = INDEX_THREADS)]
    index_threads: usize,
    /// Upper bound for the [timeout:] a query may request, in seconds.
    #[arg(long, default_value_t = 1800, env = "OVERPASS_MAX_TIMEOUT")]
    max_timeout: u32,
    /// Upper bound for the [maxsize:] a query may request, in bytes.
    #[arg(long, default_value_t = 4 << 30, env = "OVERPASS_MAX_MAXSIZE")]
    max_maxsize: u64,
    /// Upper bound for the sum of [maxsize:] over the running queries,
    /// in bytes, like the --space of the C++ dispatcher. A query waits
    /// for room as for a slot. Default: no bound.
    #[arg(long, env = "OVERPASS_MAX_SPACE")]
    max_space: Option<u64>,
    /// Largest accepted query text, in bytes.
    #[arg(long, default_value_t = 1 << 20, env = "OVERPASS_MAX_QUERY_SIZE")]
    max_query_size: usize,
    /// Bytes of answers that may wait on disk (in TMPDIR) for clients that
    /// read slower than the query writes, over all queries. The query does
    /// not wait for such a client; when this is used up, it does, until its
    /// [timeout:] + 30 s. 0: queries always wait for their clients.
    /// Before that, up to 16 MiB of each answer wait in memory. Without the
    /// first 1 MiB of each, all answers together take at most a quarter of
    /// `--spool-max` there.
    #[arg(long, default_value_t = 4 << 30, env = "OVERPASS_SPOOL_MAX")]
    spool_max: u64,
}

fn asks_for_pbf(query: &str) -> bool {
    let text: String = query
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
        .collect();
    text.contains("[out:pbf") || text.contains("output=pbf")
}

/// Open the database for a command that changes the data. The lock comes
/// first: `Db::open` waits as long as an import is writing.
fn open_locked(path: &Path) -> Result<(std::fs::File, Db)> {
    let lock = Db::lock_updates(path)?;
    let db = Db::open(path)?;
    db.check_complete(path)?;
    Ok((lock, db))
}

fn set_threads(threads: Option<usize>) -> Result<()> {
    if let Some(n) = threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(n.max(1))
            .build_global()?;
        overpass::exec::set_threads(n);
    }
    Ok(())
}

fn parse_since(since: Option<&str>) -> Result<Option<i64>> {
    match since.filter(|s| !s.is_empty()) {
        Some(s) => Ok(Some(
            overpass::model::parse_timestamp(s)
                .ok_or_else(|| anyhow::anyhow!("--since: not a date: {s}"))?,
        )),
        None => Ok(None),
    }
}

fn import(path: &Path, args: ImportArgs) -> Result<()> {
    let since = parse_since(args.since.as_deref())?;
    let history = args.history || since.is_some();
    let opts = ImportOptions {
        tmp: args.tmp,
        memory: args.memory << 20,
        meta: args.meta == "yes",
        attic: args.attic || history,
        history,
        since,
    };
    let (_lock, db) = open_locked(path)?;
    let mut report = ImportReport::default();
    import_files(
        &db,
        &args.files,
        args.timestamp.as_deref(),
        &opts,
        &mut report,
    )?;
    compact_if_sparse(db, path)
}

/// Chunks rewritten by later batches leave free pages behind.
fn compact_if_sparse(db: Db, path: &Path) -> Result<()> {
    let (used, size) = db.usage()?;
    if size - used > (used / 8).max(16 << 20) && !db.used_by_others()? {
        compact(db, path)?;
    }
    Ok(())
}

fn compact(db: Db, path: &Path) -> Result<()> {
    let (used, size) = db.usage()?;
    db.compact(path)?;
    say!("compacted {} MB to {} MB", size >> 20, used >> 20);
    Ok(())
}

fn update(path: &Path, files: &[PathBuf], timestamp: Option<&str>) -> Result<()> {
    let (_lock, db) = open_locked(path)?;
    let start = Instant::now();
    let mut report = ImportReport::default();
    overpass::import::update_files(&db, files, timestamp, &mut report)?;
    say!(
        "applied {} elements in {:.2?}",
        report.elements,
        start.elapsed()
    );
    Ok(())
}

fn replicate(path: &Path, args: ReplicateArgs) -> Result<()> {
    let ReplicateArgs {
        url,
        sequence,
        once,
        interval,
        batch,
        timeout,
    } = args;
    let (_lock, db) = open_locked(path)?;
    let opts = ReplicateOptions {
        url,
        sequence,
        once,
        interval: Duration::from_secs(interval),
        batch,
        timeout: Duration::from_secs(timeout),
    };
    overpass::replicate::run(&db, &opts)
}

fn info(path: &Path) -> Result<()> {
    let db = Db::open_read(path, 8, 0)?;
    let snap = db.snapshot()?;
    for k in [
        "format",
        "osm_base",
        "area_base",
        "meta",
        "attic",
        "replication_url",
        "replication_sequence",
        "replication_timestamp",
    ] {
        if let Some(v) = snap.info(k)? {
            println!("{k}: {v}");
        }
    }
    let (used, size) = db.usage()?;
    println!("size: {} MiB ({} MiB in use)", size >> 20, used >> 20);
    Ok(())
}

fn check_ways(path: &Path, sample: usize, seed: u64, repair: bool) -> Result<()> {
    let (_lock, db) = if repair {
        let (lock, db) = open_locked(path)?;
        (Some(lock), db)
    } else {
        (None, Db::open_read(path, 8, INDEX_THREADS)?)
    };
    let (n, problems) = overpass::update::check::check_ways(&db, sample, seed)?;
    for p in &problems {
        println!("way {}: {}", p.way, p.what);
    }
    println!("{n} ways checked, {} with problems", problems.len());
    if problems.is_empty() {
        return Ok(());
    }
    if !repair {
        std::process::exit(1);
    }
    let mut ids: Vec<u64> = problems.iter().map(|p| p.way).collect();
    ids.dedup();
    overpass::update::check::repair_ways(&db, &ids)?;
    println!("{} ways computed again", ids.len());
    Ok(())
}

fn serve(path: &Path, args: ServeArgs) -> Result<()> {
    let mut cfg = ServerConfig {
        max_timeout: Some(args.max_timeout),
        max_maxsize: Some(args.max_maxsize),
        max_space: args.max_space,
        max_query_len: args.max_query_size,
        spool_max: args.spool_max,
        ..Default::default()
    };
    if let Some(m) = args.max_concurrent {
        cfg.max_concurrent = m;
    }
    // The other slots are for the programs that update the database.
    let readers = cfg.max_concurrent as u32 + 16;
    let db = std::sync::Arc::new(Db::open_read(path, readers, args.index_threads)?);
    // Large stacks: query evaluation recurses over the statement tree.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(64 << 20)
        .build()?;
    rt.block_on(overpass::server::serve(db, &args.listen, cfg))
}

fn query_text(request: Option<String>, file: Option<PathBuf>) -> std::io::Result<String> {
    match (request, file) {
        (Some(r), _) => Ok(r),
        (None, Some(f)) => std::fs::read_to_string(f),
        (None, None) => std::io::read_to_string(std::io::stdin()),
    }
}

fn query(path: &Path, request: Option<String>, file: Option<PathBuf>) -> Result<()> {
    let src = query_text(request, file)?;
    let db = Db::open_read(path, 8, INDEX_THREADS)?;
    let out = std::io::BufWriter::new(std::io::stdout().lock());
    let opts = RunOptions {
        cli: true,
        ..Default::default()
    };
    match overpass::exec::run(&db, &src, out, &opts) {
        Ok(_) => {}
        Err((_, RunError::Rejected(m))) => {
            eprintln!("{m}");
            // the other formats exit with 0, as Overpass API does
            if asks_for_pbf(&src) {
                std::process::exit(1);
            }
        }
        Err((_, RunError::Runtime(m))) => {
            eprintln!("{m}");
            std::process::exit(2);
        }
        Err((_, RunError::Io(e))) => return Err(e.into()),
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    set_threads(cli.threads)?;
    match cli.cmd {
        Cmd::Import(args) => import(&cli.db, args),
        Cmd::Update { files, timestamp } => update(&cli.db, &files, timestamp.as_deref()),
        Cmd::Replicate(args) => replicate(&cli.db, args),
        Cmd::Info => info(&cli.db),
        Cmd::CheckWays {
            sample,
            seed,
            repair,
        } => check_ways(&cli.db, sample, seed, repair),
        Cmd::Compact => compact(Db::open(&cli.db)?, &cli.db),
        Cmd::Serve(args) => serve(&cli.db, args),
        Cmd::Query { file, request } => query(&cli.db, request, file),
    }
}

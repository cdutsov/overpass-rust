//! Loading files into the database.

use crate::bulk::{self, BulkOptions, Loader};
use crate::bulk_history::HistoryLoader;
use crate::model::{Id, format_timestamp, stamp_of};
use crate::store::Db;
use crate::update::pbf::PbfHeader;
use crate::update::{self, Change};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

/// Changes applied at a time (`OVERPASS_BATCH` for tests of batch borders).
fn batch_size() -> usize {
    std::env::var("OVERPASS_BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000)
}

#[derive(Default, Debug)]
pub struct ImportReport {
    pub elements: usize,
    pub batches: usize,
    pub max_timestamp: i64,
    /// Replication state from a PBF header.
    pub replication: Option<PbfHeader>,
    /// Elements of a diff that could not be read and were left out, with
    /// the reason (`apply_reader`).
    pub skipped: Vec<String>,
    /// Relations that the applied changes touched (`update::areas::update`).
    pub touched_relations: BTreeSet<Id>,
}

impl ImportReport {
    /// Count a file that went through a bulk loader.
    fn add_load(&mut self, elements: usize, max_timestamp: i64) {
        self.elements += elements;
        self.max_timestamp = self.max_timestamp.max(max_timestamp);
        self.batches += 1;
    }

    fn set_replication(&mut self, header: Option<PbfHeader>) {
        if header
            .as_ref()
            .is_some_and(|h| h.timestamp.is_some() || h.sequence.is_some())
        {
            self.replication = header;
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImportOptions {
    /// Directory for temporary files (default: `import-tmp` for the bulk import
    /// and `areas-tmp` for the areas, inside the database directory).
    pub tmp: Option<PathBuf>,
    /// Memory for sorting during a bulk import and for its areas, in bytes.
    pub memory: usize,
    /// Store meta data (version, timestamp, changeset, user).
    pub meta: bool,
    /// Keep the history of elements (attic data).
    pub attic: bool,
    /// The file may hold several versions of an element: no bulk load.
    pub history: bool,
    /// History from this time on: of the versions before it, only the one in
    /// effect then is kept (a history file only).
    pub since: Option<i64>,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions {
            tmp: None,
            memory: 1 << 30,
            meta: true,
            attic: false,
            history: false,
            since: None,
        }
    }
}

/// Open a file, decompressing `.gz` and `.bz2`; `-` is stdin.
pub fn open_input(path: &Path) -> Result<Box<dyn BufRead>> {
    let name = path.to_string_lossy();
    if name == "-" {
        return Ok(Box::new(BufReader::with_capacity(
            1 << 20,
            std::io::stdin(),
        )));
    }
    let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let r: Box<dyn Read> = if name.ends_with(".gz") {
        Box::new(flate2::read::MultiGzDecoder::new(BufReader::with_capacity(
            1 << 20,
            f,
        )))
    } else if name.ends_with(".bz2") {
        Box::new(bzip2::read::MultiBzDecoder::new(BufReader::with_capacity(
            1 << 20,
            f,
        )))
    } else {
        Box::new(f)
    };
    Ok(Box::new(BufReader::with_capacity(1 << 20, r)))
}

fn is_change_file(path: &Path) -> bool {
    path.to_string_lossy().contains(".osc")
}

fn is_history_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().contains(".osh"))
}

/// Stream the changes of an `.osm`, `.osc` (optionally `.gz`/`.bz2`) or
/// `.osm.pbf` file; returns the replication state of a PBF header.
fn read_changes(
    path: &Path,
    history: bool,
    sink: &mut dyn FnMut(Change) -> Result<()>,
) -> Result<Option<PbfHeader>> {
    if path.to_string_lossy().ends_with(".pbf") {
        return update::pbf::read(path, history, sink).map(Some);
    }
    if history {
        update::osm_xml::read_history(open_input(path)?, sink)?;
    } else {
        update::osm_xml::read(open_input(path)?, sink)?;
    }
    Ok(None)
}

/// Whether the database keeps meta data (set at import with `meta: false`).
fn keeps_meta(txn: &crate::store::WriteTxn) -> Result<bool> {
    Ok(txn.info("meta")?.as_deref() != Some("no"))
}

fn apply_batch(
    txn: &mut crate::store::WriteTxn,
    batch: &mut Vec<Change>,
    report: &mut ImportReport,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let meta = keeps_meta(txn)?;
    for c in batch.iter_mut() {
        if let Some(m) = &c.meta {
            report.max_timestamp = report.max_timestamp.max(m.timestamp);
        }
        if !meta {
            c.meta = None;
            c.user = None;
        }
    }
    report.elements += batch.len();
    report.batches += 1;
    report
        .touched_relations
        .extend(update::apply(txn, std::mem::take(batch))?.touched_relations);
    txn.flush_indexes()
}

/// Apply a replication diff read from `input` within `txn` (in batches).
/// The input must be a complete OsmChange document; elements that cannot
/// be read are left out and listed in `report.skipped`.
pub fn apply_reader(
    txn: &mut crate::store::WriteTxn,
    input: impl BufRead,
    report: &mut ImportReport,
) -> Result<()> {
    let size = batch_size();
    let mut batch: Vec<Change> = Vec::new();
    let mut skipped = Vec::new();
    let mut skip = |s: String| skipped.push(s);
    let r = update::osm_xml::read_with(
        input,
        true,
        |c| {
            batch.push(c);
            if batch.len() >= size {
                apply_batch(txn, &mut batch, report)?;
            }
            Ok(())
        },
        Some(&mut skip),
    );
    report.skipped.append(&mut skipped);
    r?;
    apply_batch(txn, &mut batch, report)
}

/// Apply OsmChange (or OSM) files and the new data timestamp as one
/// transaction: readers see all of it or nothing, also after a crash. The
/// areas of the relations they touch are built again.
pub fn update_files(
    db: &Db,
    files: &[PathBuf],
    timestamp: Option<&str>,
    report: &mut ImportReport,
) -> Result<()> {
    update::areas::make_areas_if_outdated(db)?;
    let mut txn = db.write()?;
    let size = batch_size();
    for f in files {
        let mut batch: Vec<Change> = Vec::new();
        read_changes(f, false, &mut |c| {
            batch.push(c);
            if batch.len() >= size {
                apply_batch(&mut txn, &mut batch, report)?;
            }
            Ok(())
        })?;
        apply_batch(&mut txn, &mut batch, report)?;
    }
    update::areas::update(&mut txn, &report.touched_relations)?;
    if let Some(ts) = base_timestamp(timestamp, report) {
        update::areas::set_base(&mut txn, &ts)?;
    }
    txn.commit()
}

fn base_timestamp(value: Option<&str>, report: &ImportReport) -> Option<String> {
    match value {
        Some(v) => Some(v.to_string()),
        None => match report.replication.as_ref().and_then(|r| r.timestamp) {
            Some(t) => Some(format_timestamp(t)),
            None if report.max_timestamp > 0 => Some(format_timestamp(report.max_timestamp)),
            None => None,
        },
    }
}

/// Import files, set the data timestamp and build all areas, unless the
/// database had current ones: `import_file_with` then built those that changed.
pub fn import_files(
    db: &Db,
    files: &[PathBuf],
    timestamp: Option<&str>,
    opts: &ImportOptions,
    report: &mut ImportReport,
) -> Result<()> {
    let start = std::time::Instant::now();
    for f in files {
        import_file_with(db, f, opts, report)?;
    }
    set_base_timestamp(db, timestamp, report)?;
    crate::say!(
        "applied {} elements in {:.2?}",
        report.elements,
        start.elapsed()
    );
    let tmp = opts
        .tmp
        .clone()
        .unwrap_or_else(|| update::areas::default_tmp(db));
    update::areas::make_areas_if_outdated_with(db, &tmp, opts.memory).context("the data is imported, but its areas are not built; `overpass update` without files builds them, with temporary files in the database directory")
}

/// Read an `.osm`, `.osc` or `.osm.pbf` file (`-` for OSM XML on stdin) and
/// apply its content with default options. Areas that the database does not
/// have yet are left to `import_files`.
pub fn import_file(db: &Db, path: &Path, report: &mut ImportReport) -> Result<()> {
    import_file_with(db, path, &ImportOptions::default(), report)
}

/// Import a file. Into an empty database, OSM data files go through the bulk
/// loader (any size up to the planet); otherwise the content is applied as
/// changes in one transaction.
pub fn import_file_with(
    db: &Db,
    path: &Path,
    opts: &ImportOptions,
    report: &mut ImportReport,
) -> Result<()> {
    let opts = options_for(path, opts)?;
    let empty = db.is_empty()?;
    if empty && !opts.history && !is_change_file(path) {
        load_data(db, path, &opts, report)
    } else if empty && opts.history && std::env::var("OVERPASS_HISTORY_BATCHED").is_err() {
        // OVERPASS_HISTORY_BATCHED asks for the batched path (to compare them).
        load_history(db, path, &opts, report)
    } else {
        apply_file(db, path, &opts, empty, report)
    }
}

/// The options with what the name of the file implies.
fn options_for(path: &Path, opts: &ImportOptions) -> Result<ImportOptions> {
    let history = opts.history || is_history_file(path);
    let attic = opts.attic || history;
    if attic && !opts.meta {
        anyhow::bail!("attic data needs meta data: --attic and --meta no exclude each other");
    }
    Ok(ImportOptions {
        attic,
        history,
        ..opts.clone()
    })
}

fn read_file(
    path: &Path,
    opts: &ImportOptions,
    sink: &mut dyn FnMut(Change) -> Result<()>,
) -> Result<Option<PbfHeader>> {
    if opts.history {
        read_history(path, opts.since, sink)
    } else {
        read_changes(path, false, sink)
    }
}

fn bulk_options(db: &Db, opts: &ImportOptions) -> BulkOptions {
    let tmp = opts
        .tmp
        .clone()
        .unwrap_or_else(|| bulk::default_tmp(db.path()));
    BulkOptions {
        tmp,
        memory: opts.memory,
        meta: opts.meta,
        attic: opts.attic,
    }
}

fn load_data(db: &Db, path: &Path, opts: &ImportOptions, report: &mut ImportReport) -> Result<()> {
    let bulk = bulk_options(db, opts);
    let tmp = bulk.tmp.clone();
    let mut loader = Loader::new(db, bulk)?;
    let header = read_file(path, opts, &mut |c| loader.add(c))?;
    report.add_load(loader.elements, loader.max_timestamp);
    loader.finish()?;
    let _ = std::fs::remove_dir(&tmp);
    report.set_replication(header);
    Ok(())
}

fn load_history(
    db: &Db,
    path: &Path,
    opts: &ImportOptions,
    report: &mut ImportReport,
) -> Result<()> {
    let bulk = bulk_options(db, opts);
    let tmp = bulk.tmp.clone();
    let mut loader = HistoryLoader::new(db, bulk)?;
    let header = read_file(path, opts, &mut |c| loader.add(c))?;
    report.add_load(loader.elements, loader.max_timestamp);
    loader.finish()?;
    let _ = std::fs::remove_dir(&tmp);
    report_skipped();
    report.set_replication(header);
    Ok(())
}

/// Apply the content of a file as changes.
fn apply_file(
    db: &Db,
    path: &Path,
    opts: &ImportOptions,
    empty: bool,
    report: &mut ImportReport,
) -> Result<()> {
    // A history file loaded into an empty database commits every
    // OVERPASS_COMMIT_CHANGES changes (default 10 million): in one transaction
    // LMDB spills the dirty pages of a large import to the file and reads them
    // back again and again. Until the end the database is marked as an
    // unfinished import, which readers and later imports refuse.
    let steps = opts.history && empty;
    let txn = begin(db, opts, empty, steps)?;
    let mut batches = Batches::new(
        db,
        txn,
        opts.history,
        if steps { commit_size() } else { 0 },
        report,
    );
    let header = read_file(path, opts, &mut |c| batches.add(c))?;
    let mut txn = batches.finish()?;
    // Taken, so that the next file does not build these areas again.
    update::areas::update(&mut txn, &std::mem::take(&mut report.touched_relations))?;
    if steps {
        txn.delete_info(crate::store::IMPORT_RUNNING)?;
    }
    report_skipped();
    if opts.history {
        report.set_replication(header);
    }
    txn.commit()
}

/// The first transaction, with the settings of the database.
fn begin<'d>(
    db: &'d Db,
    opts: &ImportOptions,
    empty: bool,
    steps: bool,
) -> Result<crate::store::WriteTxn<'d>> {
    let mut txn = db.write()?;
    if !opts.meta {
        txn.set_info("meta", "no")?;
    }
    if opts.attic {
        keep_attic(db, &mut txn, empty)?;
    }
    if steps {
        txn.set_info(crate::store::IMPORT_RUNNING, "1")?;
    }
    Ok(txn)
}

fn keep_attic(db: &Db, txn: &mut crate::store::WriteTxn, empty: bool) -> Result<()> {
    if !empty && !txn.has_attic()? {
        anyhow::bail!(
            "the database at {} does not keep attic data; import into an empty database",
            db.path().display()
        );
    }
    txn.enable_attic()
}

fn commit_size() -> usize {
    std::env::var("OVERPASS_COMMIT_CHANGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000_000)
}

/// Applies the changes of a file in batches.
struct Batches<'d, 'r> {
    db: &'d Db,
    /// None only between a commit and the next transaction.
    txn: Option<crate::store::WriteTxn<'d>>,
    history: bool,
    size: usize,
    batch: Vec<Change>,
    /// Changes per transaction; 0: one transaction for all.
    commit_every: usize,
    since_commit: usize,
    start: std::time::Instant,
    report: &'r mut ImportReport,
}

impl<'d, 'r> Batches<'d, 'r> {
    fn new(
        db: &'d Db,
        txn: crate::store::WriteTxn<'d>,
        history: bool,
        commit_every: usize,
        report: &'r mut ImportReport,
    ) -> Self {
        let size = batch_size();
        Batches {
            db,
            txn: Some(txn),
            history,
            size,
            batch: Vec::with_capacity(size.min(1 << 20)),
            commit_every,
            since_commit: 0,
            start: std::time::Instant::now(),
            report,
        }
    }

    fn add(&mut self, c: Change) -> Result<()> {
        // The versions of an element stay in one batch: split over two, the
        // second would find a state the first cut at a later node or member
        // change, and take it back (`rewind`) with a coarser result.
        let together = self.history && self.batch.last().is_some_and(|l| same_element(l, &c));
        if self.batch.len() >= self.size && !together {
            self.since_commit += self.batch.len();
            self.apply()?;
            if self.commit_every > 0 && self.since_commit >= self.commit_every {
                self.commit()?;
            }
        }
        self.batch.push(c);
        Ok(())
    }

    fn apply(&mut self) -> Result<()> {
        apply_batch(
            self.txn.as_mut().expect("open transaction"),
            &mut self.batch,
            self.report,
        )
    }

    fn commit(&mut self) -> Result<()> {
        self.txn.take().expect("open transaction").commit()?;
        self.txn = Some(self.db.write()?);
        self.since_commit = 0;
        crate::say!(
            "import: {} versions applied ({:.0?})",
            self.report.elements,
            self.start.elapsed()
        );
        Ok(())
    }

    /// Apply the last batch; its transaction is still to commit.
    fn finish(mut self) -> Result<crate::store::WriteTxn<'d>> {
        self.apply()?;
        Ok(self.txn.expect("open transaction"))
    }
}

fn same_element(a: &Change, b: &Change) -> bool {
    a.elem.id() == b.elem.id() && std::mem::discriminant(&a.elem) == std::mem::discriminant(&b.elem)
}

/// The versions of a history file, element by element; with `since`, each
/// element from the version in effect at that time on (none if it was
/// deleted then). The versions are cleaned as the attic paths clean them
/// (`update::attic::push_version`), so that "in effect" means the same.
fn read_history(
    path: &Path,
    since: Option<i64>,
    sink: &mut dyn FnMut(Change) -> Result<()>,
) -> Result<Option<PbfHeader>> {
    let Some(since) = since else {
        return read_changes(path, true, sink);
    };
    let at = stamp_of(since);
    let mut elem: Vec<Change> = Vec::new();
    let flush =
        |elem: &mut Vec<Change>, sink: &mut dyn FnMut(Change) -> Result<()>| -> Result<()> {
            let mut raw = std::mem::take(elem);
            raw.sort_by_key(|c| c.meta.map_or(0, |m| m.version));
            let mut v = Vec::with_capacity(raw.len());
            for c in raw {
                update::attic::push_version(&mut v, c);
            }
            let start = match v.iter().rposition(|c| update::attic::time_of(c) <= at) {
                None => 0,
                Some(k) if v[k].delete => k + 1,
                Some(k) => k,
            };
            for c in v.drain(start..) {
                sink(c)?;
            }
            Ok(())
        };
    let header = read_changes(path, true, &mut |c| {
        if elem.last().is_some_and(|l| !same_element(l, &c)) {
            flush(&mut elem, sink)?;
        }
        elem.push(c);
        Ok(())
    })?;
    flush(&mut elem, sink)?;
    Ok(header)
}

/// Report the node versions of a history file left out for their coordinates.
fn report_skipped() {
    let skipped = update::SKIPPED_POSITIONS.swap(0, std::sync::atomic::Ordering::Relaxed);
    if skipped > 0 {
        crate::say!("left out {skipped} node versions with coordinates outside the WGS84 range");
    }
}

/// Set the data timestamp shown in output headers (explicit value, else the
/// replication timestamp of a PBF header, else the newest element), and the
/// replication state for `overpass replicate`.
pub fn set_base_timestamp(db: &Db, value: Option<&str>, report: &ImportReport) -> Result<()> {
    let mut txn = db.write()?;
    if let Some(ts) = base_timestamp(value, report) {
        update::areas::set_base(&mut txn, &ts)?;
    }
    if let Some(h) = &report.replication {
        if let Some(s) = h.sequence {
            txn.set_info("replication_sequence", &s.to_string())?;
        }
        if let Some(u) = &h.url {
            txn.set_info("replication_url", u)?;
        }
        if let Some(t) = h.timestamp {
            txn.set_info("replication_timestamp", &format_timestamp(t))?;
        }
    }
    txn.commit()
}

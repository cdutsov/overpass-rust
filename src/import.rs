//! Loading files into the database.

use crate::bulk::{self, BulkOptions, Loader};
use crate::model::{format_timestamp, stamp_of};
use crate::store::Db;
use crate::update::pbf::PbfHeader;
use crate::update::{self, Change};
use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

/// Changes applied at a time (`OVERPASS_BATCH` for tests of batch borders).
fn batch_size() -> usize {
    std::env::var("OVERPASS_BATCH").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000)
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
    /// The areas, when the import built them (`ImportOptions::areas`).
    pub areas: Option<crate::update::areas::AreaReport>,
}

#[derive(Clone, Debug)]
pub struct ImportOptions {
    /// Directory for temporary files of a bulk import (default: `import-tmp`
    /// inside the database directory).
    pub tmp: Option<PathBuf>,
    /// Memory for sorting during a bulk import, in bytes.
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
    /// Build the areas in the in-memory import of a PBF file (then
    /// `ImportReport::areas` is set, and `set_base_timestamp` sets their
    /// base); other imports leave them to `make_areas`.
    pub areas: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions { tmp: None, memory: 1 << 30, meta: true, attic: false, history: false, since: None, areas: false }
    }
}

/// Open a file, decompressing `.gz` and `.bz2`; `-` is stdin.
pub fn open_input(path: &Path) -> Result<Box<dyn BufRead>> {
    let name = path.to_string_lossy();
    if name == "-" {
        return Ok(Box::new(BufReader::with_capacity(1 << 20, std::io::stdin())));
    }
    let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let r: Box<dyn Read> = if name.ends_with(".gz") {
        Box::new(flate2::read::MultiGzDecoder::new(BufReader::with_capacity(1 << 20, f)))
    } else if name.ends_with(".bz2") {
        Box::new(bzip2::read::MultiBzDecoder::new(BufReader::with_capacity(1 << 20, f)))
    } else {
        Box::new(f)
    };
    Ok(Box::new(BufReader::with_capacity(1 << 20, r)))
}

fn is_change_file(path: &Path) -> bool {
    path.to_string_lossy().contains(".osc")
}

fn is_history_file(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n.to_string_lossy().contains(".osh"))
}

/// Stream the changes of an `.osm`, `.osc` (optionally `.gz`/`.bz2`) or
/// `.osm.pbf` file; returns the replication state of a PBF header.
fn read_changes(path: &Path, history: bool, sink: &mut dyn FnMut(Change) -> Result<()>) -> Result<Option<PbfHeader>> {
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

fn apply_batch(txn: &mut crate::store::WriteTxn, batch: &mut Vec<Change>, report: &mut ImportReport) -> Result<()> {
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
    update::apply(txn, std::mem::take(batch))?;
    txn.flush_indexes()
}

/// Apply a replication diff read from `input` within `txn` (in batches).
/// The input must be a complete OsmChange document; elements that cannot
/// be read are left out and listed in `report.skipped`.
pub fn apply_reader(txn: &mut crate::store::WriteTxn, input: impl BufRead, report: &mut ImportReport) -> Result<()> {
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
/// transaction: readers see all of it or nothing, also after a crash.
pub fn update_files(db: &Db, files: &[PathBuf], timestamp: Option<&str>, report: &mut ImportReport) -> Result<()> {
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
    if let Some(ts) = base_timestamp(timestamp, report) {
        txn.set_info("osm_base", &ts)?;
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

/// Read an `.osm`, `.osc` or `.osm.pbf` file (`-` for OSM XML on stdin) and
/// apply its content with default options.
pub fn import_file(db: &Db, path: &Path, report: &mut ImportReport) -> Result<()> {
    import_file_with(db, path, &ImportOptions::default(), report)
}

/// Import a file. Into an empty database, OSM data files go through the bulk
/// loader (any size up to the planet); otherwise the content is applied as
/// changes in one transaction.
pub fn import_file_with(db: &Db, path: &Path, opts: &ImportOptions, report: &mut ImportReport) -> Result<()> {
    let history = opts.history || is_history_file(path);
    let attic = opts.attic || history;
    if attic && !opts.meta {
        anyhow::bail!("attic data needs meta data: --attic and --meta no exclude each other");
    }
    if !is_change_file(path) && !history && db.is_empty()? {
        let tmp = opts.tmp.clone().unwrap_or_else(|| bulk::default_tmp(db.path()));
        let bulk_opts = BulkOptions { tmp: tmp.clone(), memory: opts.memory, meta: opts.meta, attic, areas: opts.areas };
        // A budget that holds the file: in memory (`bulk::mem`). A file that
        // is not sorted after all goes to the `Loader`.
        #[cfg(target_os = "linux")]
        if bulk::mem::fits(path, &bulk_opts) {
            match bulk::mem::import_pbf(db, path, &bulk_opts) {
                Ok(r) => {
                    report.elements += r.elements;
                    report.max_timestamp = report.max_timestamp.max(r.max_timestamp);
                    report.batches += 1;
                    if r.header.timestamp.is_some() || r.header.sequence.is_some() {
                        report.replication = Some(r.header);
                    }
                    report.areas = r.areas;
                    return Ok(());
                }
                Err(e) if bulk::mem::take_fallback() => {
                    crate::say!("{e:#}; importing without the in-memory path");
                    db.clear_all()?;
                }
                Err(e) => return Err(e),
            }
        }
        let mut loader = Loader::new(db, bulk_opts)?;
        // PBF: the loader decodes the blocks itself (`Loader::read_pbf`).
        let header = if path.to_string_lossy().ends_with(".pbf") { Some(loader.read_pbf(path)?) } else { read_changes(path, false, &mut |c| loader.add(c))? };
        report.elements += loader.elements;
        report.max_timestamp = report.max_timestamp.max(loader.max_timestamp);
        report.batches += 1;
        loader.finish()?;
        let _ = std::fs::remove_dir(&tmp);
        if header.as_ref().is_some_and(|h| h.timestamp.is_some() || h.sequence.is_some()) {
            report.replication = header;
        }
        return Ok(());
    }
    let empty = db.is_empty()?;
    // A history file into an empty database: the bulk history loader, unless
    // OVERPASS_HISTORY_BATCHED asks for the batched path (to compare them).
    if history && empty && std::env::var("OVERPASS_HISTORY_BATCHED").is_err() {
        let tmp = opts.tmp.clone().unwrap_or_else(|| bulk::default_tmp(db.path()));
        let mut loader = crate::bulk_history::HistoryLoader::new(db, BulkOptions { tmp: tmp.clone(), memory: opts.memory, meta: true, attic: true, areas: false })?;
        let header = read_history(path, opts.since, &mut |c| loader.add(c))?;
        report.elements += loader.elements;
        report.max_timestamp = report.max_timestamp.max(loader.max_timestamp);
        report.batches += 1;
        loader.finish()?;
        let _ = std::fs::remove_dir(&tmp);
        report_skipped();
        if header.as_ref().is_some_and(|h| h.timestamp.is_some() || h.sequence.is_some()) {
            report.replication = header;
        }
        return Ok(());
    }
    let mut txn = db.write()?;
    if !opts.meta {
        txn.set_info("meta", "no")?;
    }
    if attic {
        if !empty && !txn.has_attic()? {
            anyhow::bail!("the database at {} keeps no attic data; import into an empty database", db.path().display());
        }
        txn.enable_attic()?;
    }
    // A history file loaded into an empty database commits every
    // OVERPASS_COMMIT_CHANGES changes (default 10 million): in one transaction
    // LMDB spills the dirty pages of a large import to the file and reads them
    // back again and again. Until the end the database is marked as an
    // unfinished import, which readers and later imports refuse.
    let steps = history && empty;
    let commit_every: usize = std::env::var("OVERPASS_COMMIT_CHANGES").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000);
    if steps {
        txn.set_info(crate::store::IMPORT_RUNNING, "1")?;
    }
    let size = batch_size();
    let mut batch: Vec<Change> = Vec::with_capacity(size.min(1 << 20));
    let mut txn = Some(txn);
    let mut since_commit = 0usize;
    let start = std::time::Instant::now();
    let read = |sink: &mut dyn FnMut(Change) -> Result<()>| if history { read_history(path, opts.since, sink) } else { read_changes(path, false, sink) };
    let header = read(&mut |c| {
        // The versions of an element stay in one batch: split over two, the
        // second would find a state the first cut at a later node or member
        // change, and take it back (`rewind`) with a coarser result.
        let same_element = history && batch.last().is_some_and(|l: &Change| l.elem.id() == c.elem.id() && std::mem::discriminant(&l.elem) == std::mem::discriminant(&c.elem));
        if batch.len() >= size && !same_element {
            since_commit += batch.len();
            apply_batch(txn.as_mut().expect("open transaction"), &mut batch, report)?;
            if steps && commit_every > 0 && since_commit >= commit_every {
                txn.take().expect("open transaction").commit()?;
                txn = Some(db.write()?);
                since_commit = 0;
                crate::say!("import: {} versions applied ({:.0?})", report.elements, start.elapsed());
            }
        }
        batch.push(c);
        Ok(())
    })?;
    let mut txn = txn.expect("open transaction");
    apply_batch(&mut txn, &mut batch, report)?;
    if steps {
        txn.delete_info(crate::store::IMPORT_RUNNING)?;
    }
    report_skipped();
    if history && header.as_ref().is_some_and(|h| h.timestamp.is_some() || h.sequence.is_some()) {
        report.replication = header;
    }
    txn.commit()
}

/// The versions of a history file, element by element; with `since`, each
/// element from the version in effect at that time on (none if it was
/// deleted then). The versions are cleaned as the attic paths clean them
/// (`update::attic::push_version`), so that "in effect" means the same.
fn read_history(path: &Path, since: Option<i64>, sink: &mut dyn FnMut(Change) -> Result<()>) -> Result<Option<PbfHeader>> {
    let Some(since) = since else { return read_changes(path, true, sink) };
    let at = stamp_of(since);
    let mut elem: Vec<Change> = Vec::new();
    let flush = |elem: &mut Vec<Change>, sink: &mut dyn FnMut(Change) -> Result<()>| -> Result<()> {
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
        if elem.last().is_some_and(|l| l.elem.id() != c.elem.id() || std::mem::discriminant(&l.elem) != std::mem::discriminant(&c.elem)) {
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
    let base = base_timestamp(value, report);
    if let Some(ts) = &base {
        txn.set_info("osm_base", ts)?;
    }
    // Areas built by the import are of this data (as `make_areas` sets it).
    if report.areas.is_some() {
        txn.set_info("area_base", base.as_deref().unwrap_or_default())?;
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

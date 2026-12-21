//! Reader for `.osm.pbf` files. Blobs are decoded in parallel; elements
//! reach the sink in file order. The bulk loader decodes the blocks itself
//! (`read_blocks`): its records are made on the decoding threads.

use super::{Change, Elem};
use crate::geo::Rect;
use crate::model::*;
use anyhow::Result;
use osmpbf::{Blob, BlobDecode, BlobReader, Element, PrimitiveBlock, RelMemberType};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// Replication state recorded in the file header (Osmosis fields).
#[derive(Clone, Debug, Default)]
pub struct PbfHeader {
    pub sequence: Option<u64>,
    /// Seconds since the epoch.
    pub timestamp: Option<i64>,
    pub url: Option<String>,
    /// The file says it is sorted by type, then id (`Sort.Type_then_ID`).
    pub sorted: bool,
}

pub(crate) fn meta_of(version: i32, millis: i64, changeset: i64, uid: i32) -> Option<Meta> {
    if version <= 0 && millis == 0 {
        return None;
    }
    Some(Meta { version: version.max(0) as u32, timestamp: millis / 1000, changeset: changeset.max(0) as u64, uid: uid.max(0) as u32 })
}

/// The position of a node; deleted versions in history files have none.
pub(crate) fn node_pos(id: i64, lat: f64, lon: f64, deleted: bool) -> Result<crate::geo::Pt> {
    if deleted {
        return Ok(crate::geo::Pt { y: 0, x: 0 });
    }
    crate::update::checked_pos(id as Id, lat, lon)
}

pub(crate) fn check_id(id: i64) -> Result<()> {
    if id < 0 {
        anyhow::bail!("negative id {id}");
    }
    Ok(())
}

/// None for a node version of a history file with invalid coordinates.
pub(crate) fn convert(el: Element, history: bool) -> Result<Option<Change>> {
    check_id(match &el {
        Element::Node(n) => n.id(),
        Element::DenseNode(n) => n.id(),
        Element::Way(w) => w.id(),
        Element::Relation(r) => r.id(),
    })?;
    Ok(Some(match el {
        Element::Node(n) => {
            let info = n.info();
            let delete = history && info.deleted();
            if history && !delete && crate::update::skip_history_pos(n.lat(), n.lon()) {
                return Ok(None);
            }
            let tags = Tags::from_pairs(n.tags());
            Change {
                elem: Elem::Node(Node { id: n.id() as Id, pos: node_pos(n.id(), n.lat(), n.lon(), delete)?, tags, expires: NOW }),
                delete,
                meta: meta_of(info.version().unwrap_or(0), info.milli_timestamp().unwrap_or(0), info.changeset().unwrap_or(0), info.uid().unwrap_or(0)),
                user: info.user().and_then(|u| u.ok()).map(|u| u.to_string()),
            }
        }
        Element::DenseNode(n) => {
            let delete = history && n.info().is_some_and(|i| i.deleted());
            if history && !delete && crate::update::skip_history_pos(n.lat(), n.lon()) {
                return Ok(None);
            }
            let tags = Tags::from_pairs(n.tags());
            let (meta, user) = match n.info() {
                Some(i) => (meta_of(i.version(), i.milli_timestamp(), i.changeset(), i.uid()), i.user().ok().map(|u| u.to_string())),
                None => (None, None),
            };
            Change { elem: Elem::Node(Node { id: n.id() as Id, pos: node_pos(n.id(), n.lat(), n.lon(), delete)?, tags, expires: NOW }), delete, meta, user }
        }
        Element::Way(w) => {
            let info = w.info();
            let tags = Tags::from_pairs(w.tags());
            let nodes = w.refs().map(|r| r as Id).collect();
            Change {
                elem: Elem::Way(Way { id: w.id() as Id, nodes, tags, bbox: Rect::EMPTY, idx: 0, missing: false, expires: NOW }),
                delete: history && info.deleted(),
                meta: meta_of(info.version().unwrap_or(0), info.milli_timestamp().unwrap_or(0), info.changeset().unwrap_or(0), info.uid().unwrap_or(0)),
                user: info.user().and_then(|u| u.ok()).map(|u| u.to_string()),
            }
        }
        Element::Relation(r) => {
            let info = r.info();
            let tags = Tags::from_pairs(r.tags());
            let members = r
                .members()
                .map(|m| Member {
                    mtype: match m.member_type {
                        RelMemberType::Node => ElemType::Node,
                        RelMemberType::Way => ElemType::Way,
                        RelMemberType::Relation => ElemType::Relation,
                    },
                    id: m.member_id as Id,
                    role: m.role().unwrap_or("").into(),
                })
                .collect();
            Change {
                elem: Elem::Relation(Relation { id: r.id() as Id, members, tags, bbox: Rect::EMPTY, idx: 0, spatial: false, expires: NOW }),
                delete: history && info.deleted(),
                meta: meta_of(info.version().unwrap_or(0), info.milli_timestamp().unwrap_or(0), info.changeset().unwrap_or(0), info.uid().unwrap_or(0)),
                user: info.user().and_then(|u| u.ok()).map(|u| u.to_string()),
            }
        }
    }))
}

pub(crate) enum Decoded<T> {
    Header(PbfHeader),
    Data(T),
    /// A blob of a type this reader does not know.
    Skip,
}

pub(crate) fn decode_blob<T>(blob: &Blob, decode: impl Fn(&PrimitiveBlock) -> Result<T>) -> Result<Decoded<T>> {
    match blob.decode()? {
        BlobDecode::OsmHeader(h) => Ok(Decoded::Header(PbfHeader {
            sequence: h.osmosis_replication_sequence_number().filter(|s| *s > 0).map(|s| s as u64),
            timestamp: h.osmosis_replication_timestamp().filter(|t| *t > 0),
            url: h.osmosis_replication_base_url().filter(|u| !u.is_empty()).map(String::from),
            sorted: h.optional_features().iter().any(|f| f == "Sort.Type_then_ID"),
        })),
        BlobDecode::OsmData(block) => Ok(Decoded::Data(decode(&block)?)),
        BlobDecode::Unknown(_) => Ok(Decoded::Skip),
    }
}

/// The elements of a block as changes, in file order.
pub(crate) fn block_changes(block: &PrimitiveBlock, history: bool) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    let mut err = None;
    block.for_each_element(|el| {
        if err.is_none() {
            match convert(el, history) {
                Ok(Some(c)) => out.push(c),
                Ok(None) => {}
                Err(e) => err = Some(e),
            }
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

/// Sort by key and value and drop repeated pairs, as `Tags::from_pairs`.
pub(crate) fn sort_tags(tags: &mut Vec<(&str, &str)>) {
    if tags.len() > 1 {
        tags.sort_unstable();
        tags.dedup();
    }
}

/// The nodes of a block that holds nothing but nodes, in file order, as the
/// bulk loader takes them: id, position, tags sorted as `Tags::from_pairs`
/// sorts them, meta data and user name. No element structs are built: the
/// strings stay in the block. Returns false, without a call of `f`, for a
/// block with ways or relations (see `block_changes`).
pub(crate) fn for_each_node(block: &PrimitiveBlock, mut f: impl FnMut(Id, crate::geo::Pt, &[(&str, &str)], Option<Meta>, Option<&str>) -> Result<()>) -> Result<bool> {
    if block.groups().any(|g| g.ways().len() > 0 || g.relations().len() > 0) {
        return Ok(false);
    }
    let mut tags: Vec<(&str, &str)> = Vec::new();
    for g in block.groups() {
        for n in g.nodes() {
            check_id(n.id())?;
            let info = n.info();
            tags.clear();
            tags.extend(n.tags());
            sort_tags(&mut tags);
            let meta = meta_of(info.version().unwrap_or(0), info.milli_timestamp().unwrap_or(0), info.changeset().unwrap_or(0), info.uid().unwrap_or(0));
            f(n.id() as Id, node_pos(n.id(), n.lat(), n.lon(), false)?, &tags, meta, info.user().and_then(|u| u.ok()))?;
        }
        for n in g.dense_nodes() {
            check_id(n.id())?;
            tags.clear();
            tags.extend(n.tags());
            sort_tags(&mut tags);
            let (meta, user) = match n.info() {
                Some(i) => (meta_of(i.version(), i.milli_timestamp(), i.changeset(), i.uid()), i.user().ok()),
                None => (None, None),
            };
            f(n.id() as Id, node_pos(n.id(), n.lat(), n.lon(), false)?, &tags, meta, user)?;
        }
    }
    Ok(true)
}

/// Threads decoding blobs at most. The sink (one thread) takes no more than
/// these decode; with the threads of the pool (one per core) every one of
/// them would hold on to the memory of the blocks it decoded last.
const DECODERS: usize = 8;

fn decoders() -> usize {
    rayon::current_num_threads().clamp(1, DECODERS)
}

/// Stream the data blocks of a PBF file through `decode` to `sink`; returns
/// the replication fields of the header. `decode` runs on threads of its
/// own, for several blocks at once; `sink` gets the results in file order,
/// while the following blocks are decoded. The blobs read ahead of the sink
/// are bounded (two per thread), and with them the memory of the decoded
/// elements.
pub(crate) fn read_blocks<T: Send>(path: &Path, decode: impl Fn(&PrimitiveBlock) -> Result<T> + Sync, mut sink: impl FnMut(T) -> Result<()>) -> Result<PbfHeader> {
    let mut reader = BlobReader::from_path(path)?;
    let mut header = PbfHeader::default();
    let threads = decoders();
    let window = threads * 2;
    type Slot<T> = SyncSender<Result<Decoded<T>>>;
    let (jobs, queue) = sync_channel::<(Blob, Slot<T>)>(window);
    let queue = Mutex::new(queue);
    std::thread::scope(|s| -> Result<()> {
        // Dropped on return: the threads end.
        let jobs = jobs;
        for _ in 0..threads {
            std::thread::Builder::new().name("pbf-decoder".into()).spawn_scoped(s, || {
                loop {
                    let job = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((blob, slot)) = job else { break };
                    let _ = slot.send(decode_blob(&blob, &decode));
                }
            })?;
        }
        // One slot per blob in flight, in file order.
        let mut pending: VecDeque<Receiver<Result<Decoded<T>>>> = VecDeque::with_capacity(window);
        let mut more = true;
        loop {
            while more && pending.len() < window {
                match reader.next() {
                    Some(blob) => {
                        let (slot, result) = sync_channel(1);
                        if jobs.send((blob?, slot)).is_err() {
                            anyhow::bail!("the PBF decoding threads ended early");
                        }
                        pending.push_back(result);
                    }
                    None => more = false,
                }
            }
            let Some(result) = pending.pop_front() else { return Ok(()) };
            match result.recv().map_err(|_| anyhow::anyhow!("decoding a PBF blob failed"))?? {
                Decoded::Header(h) => header = h,
                Decoded::Data(t) => sink(t)?,
                Decoded::Skip => {}
            }
        }
    })?;
    Ok(header)
}

/// Stream the elements of a PBF file to `sink` in file order; returns the
/// replication fields of the header. In a `history` file, versions that are
/// not visible are deletions.
pub fn read(path: &Path, history: bool, mut sink: impl FnMut(Change) -> Result<()>) -> Result<PbfHeader> {
    read_blocks(
        path,
        |block| block_changes(block, history),
        |changes| {
            for c in changes {
                sink(c)?;
            }
            Ok(())
        },
    )
}

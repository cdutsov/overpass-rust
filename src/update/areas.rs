//! Building DB areas, equivalent to running the C++ rules script
//! `rules/areas.osm3s` with `osm3s_query --rules` (docs/spec/areas.md §3).

use crate::bulk::Appender;
use crate::exec::areageom::{self, Blocks, IC};
use crate::exec::fetch::Fetch;
use crate::exec::filter::TagFilter;
use crate::geo::{Cell, Rect};
use crate::model::*;
use crate::replicate::{beat, guarded};
use crate::sorter::Sorter;
use crate::store::codec;
use crate::store::{Db, Kind, Raw, Table, WriteTxn};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};

/// Version of the code that builds areas, stored with them. Raise it when a
/// change gives other areas for the same data: the next `replicate`,
/// `update` or `import` then builds all of them again.
const VERSION: &str = "1";
pub(crate) const VERSION_KEY: &str = "area_version";

#[derive(Default, Debug)]
pub struct AreaReport {
    pub candidates: usize,
    pub created: usize,
    /// Candidates that did not give an area this time (an open ring while a
    /// border is being edited) and keep the area of the last build, as C++
    /// does. Counted in `created` too.
    pub kept: usize,
}

/// The relation selections of `rules/areas.osm3s`.
fn rules() -> Vec<Vec<TagFilter>> {
    let has = |k: &str| TagFilter::HasKey(k.into());
    let eq = |k: &str, v: &str| TagFilter::Eq(k.into(), vec![v.into()]);
    vec![
        vec![eq("type", "multipolygon"), has("name")],
        vec![eq("type", "boundary"), has("name")],
        vec![has("admin_level"), has("name")],
        vec![has("postal_code")],
        vec![has("addr:postcode")],
    ]
}

fn qualifies(rules: &[Vec<TagFilter>], tags: &Tags) -> bool {
    rules
        .iter()
        .any(|rule| rule.iter().all(|t| t.matches(tags)))
}

fn area_id(rel: Id) -> Id {
    (rel as u32).wrapping_add(3_600_000_000) as Id
}

fn ic(p: crate::geo::Pt) -> IC {
    (p.y, p.ilon())
}

/// Bounding rectangle of the used block tiles.
fn tiles_rect(used: &[u32]) -> Rect {
    let mut r = Rect::EMPTY;
    for &t in used {
        let (s, w) = areageom::tile_sw(t);
        let p0 = crate::geo::Pt::from_ilat_ilon(s, w);
        r.extend(p0);
        r.extend(crate::geo::Pt {
            y: p0.y.saturating_add(0xfffff),
            x: p0.x.saturating_add(0xfffff),
        });
    }
    r
}

/// Candidate relations handled per snapshot. Snapshots are renewed so that a
/// long run does not pin old pages that concurrent updates have freed.
const GROUP: usize = 2000;

/// Memory for sorting in a full build that `replicate` or `update` starts, in bytes.
const MEMORY: usize = 256 << 20;

/// Compute all areas from the current data and replace the stored ones
/// (areas whose relation is deleted or no longer qualifies disappear; a
/// relation that qualifies but does not give an area keeps its stored one). The computation
/// reads short-lived snapshots; the results go through external sorters
/// and are written in one short transaction at the end. The data must not
/// change meanwhile (`Db::lock_updates`).
pub fn make_areas(db: &Db) -> Result<AreaReport> {
    make_areas_with(db, &default_tmp(db), MEMORY)
}

/// The same for all commands: a build overwrites the files of one that was
/// stopped. Those in the `--tmp` of a stopped import stay.
pub(crate) fn default_tmp(db: &Db) -> std::path::PathBuf {
    db.path().join("areas-tmp")
}

fn make_areas_with(db: &Db, tmp: &std::path::Path, memory: usize) -> Result<AreaReport> {
    std::fs::create_dir_all(tmp)?;
    let mut records = Records::new(tmp, memory);
    let (base, order) = candidates(db)?;
    let mut report = AreaReport {
        candidates: order.len(),
        ..Default::default()
    };
    for group in order.chunks(GROUP) {
        build_group(db, group, &mut records, &mut report)?;
    }
    beat();
    records.replace_areas(db, &base)?;
    let _ = std::fs::remove_dir(tmp);
    Ok(report)
}

/// `osm_base` and the relations that qualify, as they are stored.
fn candidates(db: &Db) -> Result<(String, Vec<(Cell, Id)>)> {
    let snap = db.snapshot()?;
    let f = Fetch::new(&snap);
    let mut order: Vec<(Cell, Id)> = Vec::new();
    for rule in rules() {
        let pairs = f.tag_candidates(Kind::Relation, &rule[0], None)?;
        for chunk in pairs.chunks(50_000) {
            beat();
            for r in f.at::<Relation>(chunk.to_vec())? {
                if rule.iter().all(|t| t.matches(&r.tags)) {
                    order.push((r.cell(), r.id));
                }
            }
        }
    }
    order.sort_unstable();
    order.dedup();
    Ok((snap.info("osm_base")?.unwrap_or_default(), order))
}

/// Builds the areas of up to `GROUP` candidates from one snapshot.
fn build_group(
    db: &Db,
    group: &[(Cell, Id)],
    records: &mut Records,
    report: &mut AreaReport,
) -> Result<()> {
    let snap = db.snapshot()?;
    let f = Fetch::new(&snap);
    let ids: Vec<Id> = group.iter().map(|(_, id)| *id).collect();
    let mut by_id: rustc_hash::FxHashMap<Id, Relation> = f
        .by_ids::<Relation>(&ids)?
        .into_iter()
        .map(|r| (r.id, r))
        .collect();
    for id in ids {
        // Deleted since the candidates were collected.
        let Some(rel) = by_id.remove(&id) else {
            continue;
        };
        beat();
        let mut area = built_or_logged(id, || {
            build(rel, |ids| f.ways_untagged(ids), |ids| f.node_positions(ids))
        });
        if area.is_none() {
            area = stored_area(&snap, &f, id)?;
            report.kept += area.is_some() as usize;
        }
        if let Some((area, blocks)) = area {
            report.created += 1;
            records.push(&area, &blocks)?;
        }
    }
    Ok(())
}

/// The records of the area tables on their way through external sorters.
struct Records {
    data: Sorter,
    ids: Sorter,
    tags: Sorter,
    blocks: Sorter,
}

impl Records {
    fn new(tmp: &std::path::Path, memory: usize) -> Records {
        Records {
            data: Sorter::new(tmp, "area-data", memory * 4 / 10),
            ids: Sorter::new(tmp, "area-ids", memory / 10),
            tags: Sorter::new(tmp, "area-tags", memory / 10),
            blocks: Sorter::new(tmp, "area-blocks", memory * 4 / 10),
        }
    }

    fn push(&mut self, area: &Area, blocks: &Blocks) -> Result<()> {
        let cell = area.cell();
        let key = crate::store::chunk_key(cell, area.id);
        self.data.push(&key, &crate::bulk::area_record(area))?;
        self.ids.push(&area.id.to_be_bytes(), &cell.to_bytes())?;
        for (k, v) in area.tags.iter() {
            self.tags
                .push(&crate::bulk::tag_record(k, v, cell, area.id), &[])?;
        }
        for (tile, bs) in blocks {
            let mut k = tile.to_be_bytes().to_vec();
            k.extend_from_slice(&(area.id as u32).to_be_bytes());
            self.blocks.push(&k, &codec::encode_area_blocks(bs))?;
        }
        Ok(())
    }

    /// Replaces the stored areas, which are then current for `base`.
    fn replace_areas(self, db: &Db, base: &str) -> Result<()> {
        let mut txn = db.write()?;
        for t in [
            Raw::Chunks(Table::Data(Kind::Area)),
            Raw::Chunks(Table::Meta(Kind::Area)),
            Raw::Ids(Kind::Area),
            Raw::Tags(Kind::Area),
            Raw::AreaBlocks,
        ] {
            txn.clear(t)?;
        }
        // One transaction: with a commit in between, queries would read area
        // tables that are empty or half written.
        let mut app = Appender::one_transaction(txn);
        self.write(&mut app)?;
        app.txn().set_info("area_base", base)?;
        app.txn().set_info(VERSION_KEY, VERSION)?;
        app.commit()
    }

    fn write(self, app: &mut Appender) -> Result<()> {
        crate::bulk::write_ids(app, Kind::Area, &mut self.ids.finish()?)?;
        beat();
        crate::bulk::write_chunks(
            app,
            Table::Data(Kind::Area),
            &mut self.data.finish()?,
            crate::bulk::area_from,
        )?;
        beat();
        crate::bulk::write_tags(app, Raw::Tags(Kind::Area), &mut self.tags.finish()?)?;
        write_blocks(app, self.blocks)
    }
}

fn write_blocks(app: &mut Appender, blocks: Sorter) -> Result<()> {
    let mut blocks = blocks.finish()?;
    while let Some((k, v)) = blocks.next()? {
        beat();
        app.append(Raw::AreaBlocks, k, v)?;
    }
    Ok(())
}

/// Whether the stored areas are those of the stored data. A program from
/// before this version number changes the data and `osm_base` only.
fn current(info: impl Fn(&str) -> Result<Option<String>>) -> Result<bool> {
    let base = |k: &str| Ok::<_, anyhow::Error>(info(k)?.unwrap_or_default());
    Ok(info(VERSION_KEY)?.as_deref() == Some(VERSION) && base("area_base")? == base("osm_base")?)
}

/// Build all areas if the stored ones are not current.
pub fn make_areas_if_outdated(db: &Db) -> Result<()> {
    make_areas_if_outdated_with(db, &default_tmp(db), MEMORY)
}

pub fn make_areas_if_outdated_with(db: &Db, tmp: &std::path::Path, memory: usize) -> Result<()> {
    let snap = db.snapshot()?;
    if current(|k| snap.info(k))? {
        return Ok(());
    }
    drop(snap);
    crate::say!("building all areas; later updates build only those that change");
    let start = std::time::Instant::now();
    let r = make_areas_with(db, tmp, memory)?;
    crate::say!(
        "built {} of {} candidate areas in {:.2?} ({} kept from the last build)",
        r.created,
        r.candidates,
        start.elapsed(),
        r.kept
    );
    Ok(())
}

/// Set the time of the data, and that of the areas if they are current. Call
/// it after `update`.
pub fn set_base(txn: &mut WriteTxn, time: &str) -> Result<()> {
    let current = current(|k| txn.info(k))?;
    txn.set_info("osm_base", time)?;
    if current {
        txn.set_info("area_base", time)?;
    } else {
        // `time` may be that of the old areas
        txn.delete_info(VERSION_KEY)?;
    }
    Ok(())
}

/// Build the areas of the relations `rels`, which changed in this
/// transaction, with the same result as `make_areas`. An area that fails
/// with an error keeps its last state and does not hold up the update.
/// Outdated areas are left to the next full build.
pub fn update(txn: &mut WriteTxn, rels: &BTreeSet<Id>) -> Result<()> {
    if !current(|k| txn.info(k))? {
        return Ok(());
    }
    let rules = rules();
    let rels: Vec<Id> = rels.iter().copied().collect();
    for group in rels.chunks(GROUP) {
        let mut gone: BTreeSet<Id> = group.iter().map(|id| area_id(*id)).collect();
        let mut built = Vec::new();
        for rel in super::by_ids::<Relation>(txn, group)? {
            if !qualifies(&rules, &rel.tags) {
                continue;
            }
            beat();
            let id = rel.id;
            gone.remove(&area_id(id));
            built.extend(built_or_logged(id, || {
                build(
                    rel,
                    |ids| super::by_ids(txn, ids),
                    |ids| super::node_positions(txn, ids),
                )
            }));
        }
        super::write_areas(txn, &gone, built)?;
    }
    Ok(())
}

/// The result of `build`, or `None` and a line in the log if it fails.
fn built_or_logged(
    rel: Id,
    build: impl FnOnce() -> Result<Option<(Area, Blocks)>>,
) -> Option<(Area, Blocks)> {
    guarded(build).unwrap_or_else(|e| {
        crate::say!("the area of relation {rel} stays as it was: {e:#}");
        None
    })
}

/// The stored area of relation `rel_id` with its blocks. C++ replaces the area
/// of a relation only when `make-area` succeeds: a relation whose rings are
/// open at the time of the run keeps the area of the run before (2026-11-25:
/// China and India lost theirs for a day while their common border was being
/// edited during the build).
fn stored_area(
    snap: &crate::store::Snapshot,
    f: &Fetch,
    rel_id: Id,
) -> Result<Option<(Area, Blocks)>> {
    let id = area_id(rel_id);
    let Some(area) = f.by_ids::<Area>(&[id])?.into_iter().next() else {
        return Ok(None);
    };
    let mut blocks = Blocks::new();
    for &tile in &area.used {
        if let Some(b) = snap.area_blocks(tile, id as u32)? {
            blocks.insert(tile, b);
        }
    }
    Ok(Some((area, blocks)))
}

/// The area of one candidate relation (C++ `make-area` of the rules).
/// `ways` and `positions` look up ways and nodes; the tags of ways are not used.
fn build<S: std::hash::BuildHasher>(
    rel: Relation,
    ways: impl FnOnce(&[Id]) -> Result<Vec<Way>>,
    positions: impl FnOnce(&[Id]) -> Result<HashMap<Id, crate::geo::Pt, S>>,
) -> Result<Option<(Area, Blocks)>> {
    let way_ids: Vec<Id> = rel
        .members
        .iter()
        .filter(|m| m.mtype == ElemType::Way)
        .map(|m| m.id)
        .collect();
    let mut ways = ways(&way_ids)?;
    // Parity check over all member ways (C++ check_node_parity).
    let mut odd: BTreeSet<Id> = BTreeSet::new();
    for w in &ways {
        if w.nodes.len() < 2 {
            continue;
        }
        for n in [w.nodes[0], w.nodes[w.nodes.len() - 1]] {
            if !odd.remove(&n) {
                odd.insert(n);
            }
        }
    }
    if !odd.is_empty() {
        return Ok(None);
    }
    let id = area_id(rel.id);
    let nids: Vec<Id> = ways.iter().flat_map(|w| w.nodes.iter().copied()).collect();
    let pos = positions(&nids)?;
    ways.sort_by_key(|w| w.id);
    let geoms: Vec<Vec<IC>> = ways
        .iter()
        .filter_map(|w| {
            let g: Option<Vec<IC>> = w.nodes.iter().map(|n| pos.get(n).map(|p| ic(*p))).collect();
            g
        })
        .collect();
    let Some(blocks) = areageom::build_area(&geoms) else {
        return Ok(None);
    };
    let used: Vec<u32> = blocks.keys().copied().collect();
    let bbox = tiles_rect(&used);
    Ok(Some((
        Area {
            id,
            tags: rel.tags,
            used,
            bbox,
        },
        blocks,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::codec::Pick;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Areas stored, and blocks found for the tiles they list.
    fn stored(db: &Db) -> (usize, usize) {
        let snap = db.snapshot().unwrap();
        let (mut areas, mut blocks) = (0, 0);
        for v in snap.all_chunks(Kind::Area).unwrap() {
            for a in codec::decode_areas(v, Pick::All).unwrap() {
                areas += 1;
                blocks += a
                    .used
                    .iter()
                    .filter(|t| snap.area_blocks(**t, a.id as u32).unwrap().is_some())
                    .count();
            }
        }
        (areas, blocks)
    }

    fn monaco(name: &str) -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("areas-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let file =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/data/monaco.osm.gz");
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        (db, dir)
    }

    /// `area` with `(pivot)` or a recursion clause does not give areas (it read
    /// every area of the database).
    #[test]
    fn area_statement_with_pivot_or_recursion_gives_no_areas() {
        let (db, dir) = monaco("pivot");
        make_areas(&db).unwrap();
        let types = |q: &str| -> Vec<String> {
            let p = match crate::exec::run(
                &db,
                &format!("[out:csv(::type;false)];{q}"),
                Vec::new(),
                &Default::default(),
            ) {
                Ok(p) => p,
                Err((_, e)) => panic!("{q}: {e}"),
            };
            String::from_utf8(p.w)
                .unwrap()
                .lines()
                .map(String::from)
                .collect()
        };
        // the closed ways with the tags and the areas of the database
        let areas = types("area[name];out ids;")
            .iter()
            .filter(|t| *t == "area")
            .count();
        assert!(areas > 20, "{areas} areas");
        for q in [
            "area(pivot);out ids;",
            "area[name];area(pivot);out ids;",
            "area[name]->.a;area(pivot.a);out ids;",
            "rel[type];area(>);out ids;",
            "node[name];area(<);out ids;",
            "rel[type];area(<<);out ids;",
        ] {
            let got = types(q);
            assert!(!got.iter().any(|t| t == "area"), "{q}: {} areas", got.len());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn change(db: &Db, xml: &str) {
        let mut t = db.write().unwrap();
        let mut r = crate::import::ImportReport::default();
        crate::import::apply_reader(&mut t, std::io::BufReader::new(xml.as_bytes()), &mut r)
            .unwrap();
        t.commit().unwrap();
    }

    /// A relation whose ring is open at the time of a build keeps the area of
    /// the build before, as on C++; a deleted relation loses it.
    #[test]
    fn open_ring_keeps_the_last_area() {
        let dir = std::env::temp_dir().join(format!("areas-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let n = |id: u32, lat: f64, lon: f64| {
            format!(r#"<node id="{id}" version="1" lat="{lat}" lon="{lon}"/>"#)
        };
        let base = format!(
            r#"<osmChange version="0.6"><create>{}{}{}{}{}
<way id="11" version="1"><nd ref="1"/><nd ref="2"/><nd ref="3"/></way>
<way id="12" version="1"><nd ref="3"/><nd ref="4"/><nd ref="1"/></way>
<relation id="21" version="1"><member type="way" ref="11" role="outer"/><member type="way" ref="12" role="outer"/>
<tag k="type" v="boundary"/><tag k="boundary" v="administrative"/><tag k="name" v="Square"/></relation>
</create></osmChange>"#,
            n(1, 47.0, 8.0),
            n(2, 47.0, 8.1),
            n(3, 47.1, 8.1),
            n(4, 47.1, 8.0),
            n(5, 47.2, 8.2)
        );
        change(&db, &base);
        let first = make_areas(&db).unwrap();
        assert_eq!((first.created, first.kept), (1, 0));
        let full = stored(&db);
        assert!(full.0 == 1 && full.1 >= 1, "{full:?}");
        let is_in = |db: &Db| -> String {
            let p = crate::exec::run(
                db,
                "[out:csv(::id;false)];is_in(47.05,8.05);out ids;",
                Vec::new(),
                &Default::default(),
            )
            .map_err(|(_, e)| e)
            .unwrap();
            String::from_utf8(p.w).unwrap()
        };
        assert_eq!(is_in(&db).trim(), "3600000021");
        // a mapper moves the end of way 12 to node 5: the ring is open
        change(
            &db,
            r#"<osmChange version="0.6"><modify><way id="12" version="2"><nd ref="3"/><nd ref="4"/><nd ref="5"/></way></modify></osmChange>"#,
        );
        let second = make_areas(&db).unwrap();
        assert_eq!((second.created, second.kept), (1, 1));
        assert_eq!(stored(&db), full);
        assert_eq!(is_in(&db).trim(), "3600000021");
        // the relation is deleted: its area goes
        change(
            &db,
            r#"<osmChange version="0.6"><delete><relation id="21" version="2"/></delete></osmChange>"#,
        );
        let third = make_areas(&db).unwrap();
        assert_eq!((third.created, third.kept), (0, 0));
        assert_eq!(stored(&db), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every stored area with its blocks.
    fn areas(db: &Db) -> Vec<(Area, Blocks)> {
        let snap = db.snapshot().unwrap();
        let f = Fetch::new(&snap);
        let mut ids: Vec<Id> = snap
            .all_chunks(Kind::Area)
            .unwrap()
            .into_iter()
            .flat_map(|v| codec::decode_areas(v, Pick::All).unwrap())
            .map(|a| a.id)
            .collect();
        ids.sort_unstable();
        ids.into_iter()
            .map(|id| stored_area(&snap, &f, id - 3_600_000_000).unwrap().unwrap())
            .collect()
    }

    fn change_with_areas(db: &Db, xml: &str) {
        let f = db.path().with_file_name("change.osc");
        std::fs::write(&f, format!("<osmChange version=\"0.6\">{xml}</osmChange>")).unwrap();
        crate::import::update_files(db, &[f], None, &mut Default::default()).unwrap();
    }

    fn square(id: u64, version: u32, kind: &str) -> String {
        format!(
            r#"<relation id="{id}" version="{version}"><member type="way" ref="{}" role="outer"/><tag k="type" v="{kind}"/><tag k="name" v="Square"/></relation>"#,
            id - 10
        )
    }

    /// Two squares, relations 21 and 22, side by side, sorted as in a planet
    /// file. `extra`: more attributes of each element.
    fn squares_xml(extra: &str) -> String {
        let mut xml = String::new();
        for i in 0..2 {
            for (k, lat, lon) in [
                (1, 47.0, 8.0),
                (2, 47.0, 8.1),
                (3, 47.1, 8.1),
                (4, 47.1, 8.0),
            ] {
                xml += &format!(
                    r#"<node id="{}" version="1"{extra} lat="{lat}" lon="{}"/>"#,
                    i * 4 + k,
                    lon + i as f64
                );
            }
        }
        for i in 0..2 {
            let n = i * 4;
            xml += &format!(
                r#"<way id="{}" version="1"{extra}><nd ref="{}"/><nd ref="{}"/><nd ref="{}"/><nd ref="{}"/><nd ref="{}"/></way>"#,
                11 + i,
                n + 1,
                n + 2,
                n + 3,
                n + 4,
                n + 1
            );
        }
        for i in 0..2 {
            xml += &square(21 + i, 1, "boundary").replacen(
                r#"version="1""#,
                &format!(r#"version="1"{extra}"#),
                1,
            );
        }
        xml
    }

    fn squares(name: &str) -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("areas-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        change_with_areas(&db, &format!("<create>{}</create>", squares_xml("")));
        assert_eq!(areas(&db).len(), 2);
        (db, dir)
    }

    /// Areas follow the data in the transaction of a diff, each step with the
    /// result of a full build.
    #[test]
    fn diffs_build_the_areas_they_change() {
        let (db, dir) = squares("diffs");
        let mut last = areas(&db);
        let way = |v: u32, end: u32| {
            format!(
                r#"<modify><way id="11" version="{v}"><nd ref="1"/><nd ref="2"/><nd ref="3"/><nd ref="4"/><nd ref="{end}"/></way></modify>"#
            )
        };
        for (what, xml, changed, left) in [
            (
                "a node of the ring moves",
                r#"<modify><node id="3" version="2" lat="47.2" lon="8.2"/></modify>"#.to_string(),
                true,
                2,
            ),
            ("an open ring keeps its area", way(2, 2), false, 2),
            ("the ring is closed again", way(3, 1), false, 2),
            (
                "another node moves",
                r#"<modify><node id="1" version="2" lat="46.9" lon="7.9"/></modify>"#.to_string(),
                true,
                2,
            ),
            (
                "the tags stop matching",
                format!("<modify>{}</modify>", square(21, 2, "route")),
                true,
                1,
            ),
            (
                "the tags match again",
                format!("<modify>{}</modify>", square(21, 3, "multipolygon")),
                true,
                2,
            ),
            (
                "the relation is deleted",
                r#"<delete><relation id="21" version="4"/></delete>"#.to_string(),
                true,
                1,
            ),
        ] {
            change_with_areas(&db, &xml);
            let now = areas(&db);
            assert_eq!((now != last, now.len()), (changed, left), "{what}");
            make_areas(&db).unwrap();
            assert!(now == areas(&db), "{what}: not the areas of a full build");
            last = now;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A relation whose area cannot be built (here because of a node chunk that
    /// cannot be read) keeps its area; the diff and the other areas are stored.
    #[test]
    fn failed_area_does_not_stop_the_diff() {
        let (db, dir) = squares("failed");
        let before = areas(&db);
        let mut t = db.write().unwrap();
        let cell = t.cells_of(Kind::Node, &[1]).unwrap()[&1];
        let key = t
            .chunk_span(Table::Data(Kind::Node), &crate::store::chunk_key(cell, 1))
            .unwrap()
            .key
            .unwrap();
        t.put_chunk(Table::Data(Kind::Node), &key, b"broken")
            .unwrap();
        assert!(
            guarded(|| super::super::node_positions(&t, &[1])).is_err(),
            "node 1 can be read"
        );
        t.commit().unwrap();
        change_with_areas(
            &db,
            &format!(
                "<modify>{}</modify><delete><relation id=\"22\" version=\"2\"/></delete>",
                square(21, 2, "multipolygon")
            ),
        );
        assert!(areas(&db) == before[..1], "area of relation 21");
        let snap = db.snapshot().unwrap();
        let rel = Fetch::new(&snap)
            .by_ids::<Relation>(&[21])
            .unwrap()
            .pop()
            .unwrap();
        assert!(
            rel.tags
                .iter()
                .any(|(k, v)| k == "type" && v == "multipolygon"),
            "the diff is stored"
        );
        drop(snap);
        // a full build does not stop either
        let r = make_areas(&db).unwrap();
        assert_eq!((r.created, r.kept), (1, 1));
        assert!(areas(&db) == before[..1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panic_in_one_area_is_logged() {
        assert!(built_or_logged(21, || panic!("broken geometry")).is_none());
    }

    #[test]
    fn repaired_ways_build_their_areas() {
        let (db, dir) = squares("repair");
        let all = areas(&db);
        let mut t = db.write().unwrap();
        super::super::write_areas(&mut t, &[3_600_000_021].into(), Vec::new()).unwrap();
        t.commit().unwrap();
        super::super::check::repair_ways(&db, &[11]).unwrap();
        assert!(areas(&db) == all);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// All areas are built again after a change of the version, and after a
    /// program that does not build areas has changed the data.
    #[test]
    fn outdated_areas_are_built_again() {
        let (db, dir) = squares("outdated");
        let all = areas(&db);
        let base = |db: &Db, key: &str| db.snapshot().unwrap().info(key).unwrap();
        let update_to = |db: &Db, time: &str| {
            let none = dir.join("none.osc");
            std::fs::write(&none, r#"<osmChange version="0.6"></osmChange>"#).unwrap();
            crate::import::update_files(db, &[none], Some(time), &mut Default::default()).unwrap();
            assert_eq!(
                (
                    base(db, "osm_base").as_deref(),
                    base(db, "area_base").as_deref()
                ),
                (Some(time), Some(time))
            );
        };
        let lose_one = |db: &Db, key: &str, value: &str| {
            let mut t = db.write().unwrap();
            super::super::write_areas(&mut t, &[3_600_000_021].into(), Vec::new()).unwrap();
            t.set_info(key, value).unwrap();
            t.commit().unwrap();
        };
        update_to(&db, "2026-12-01T00:00:00Z");
        lose_one(&db, VERSION_KEY, VERSION);
        update_to(&db, "2026-12-02T00:00:00Z");
        assert_eq!(areas(&db).len(), 1, "current areas are not built again");
        lose_one(&db, VERSION_KEY, "0");
        update_to(&db, "2026-12-03T00:00:00Z");
        assert!(areas(&db) == all, "another version");
        assert_eq!(base(&db, VERSION_KEY).as_deref(), Some(VERSION));
        lose_one(&db, "osm_base", "2026-12-04T00:00:00Z");
        super::super::check::repair_ways(&db, &[12]).unwrap();
        assert_eq!(
            base(&db, "area_base").as_deref(),
            Some("2026-12-03T00:00:00Z"),
            "a repair does not make old areas current"
        );
        update_to(&db, "2026-12-05T00:00:00Z");
        assert!(areas(&db) == all, "a diff applied without its areas");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_into_a_database_with_areas() {
        let (db, dir) = squares("import");
        let import = |db: &Db, name: &str, xml: String, time: &str| -> Result<()> {
            let f = dir.join(name);
            if !xml.is_empty() {
                std::fs::write(&f, format!(r#"<osm version="0.6">{xml}</osm>"#)).unwrap();
            }
            let mut r = Default::default();
            crate::import::import_file(db, &f, &mut r)?;
            crate::import::set_base_timestamp(db, Some(time), &r)
        };
        let is_current = |db: &Db| current(|k| db.snapshot().unwrap().info(k)).unwrap();
        assert!(import(&db, "no-such-file.osm", String::new(), "").is_err());
        assert!(is_current(&db), "a failed import");
        import(
            &db,
            "more.osm",
            square(22, 2, "route"),
            "2026-12-01T00:00:00Z",
        )
        .unwrap();
        assert!(is_current(&db));
        assert_eq!(areas(&db).len(), 1, "relation 22 is not an area any more");
        let mut t = db.write().unwrap();
        t.set_info("osm_base", "2026-12-02T00:00:00Z").unwrap();
        t.commit().unwrap();
        import(
            &db,
            "more.osm",
            square(22, 3, "route"),
            "2026-12-03T00:00:00Z",
        )
        .unwrap();
        assert!(!is_current(&db), "areas that were old before the import");
        // the bulk loader leaves the areas to `import_files`
        let empty = Db::open(&dir.join("empty")).unwrap();
        make_areas(&empty).unwrap();
        assert!(is_current(&empty));
        crate::import::import_file(&empty, &dir.join("more.osm"), &mut Default::default()).unwrap();
        assert!(!is_current(&empty));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn import_files(
        db: &Db,
        files: &[&std::path::Path],
        time: Option<&str>,
        opts: &crate::import::ImportOptions,
    ) -> Result<()> {
        let files: Vec<_> = files.iter().map(|f| f.to_path_buf()).collect();
        crate::import::import_files(db, &files, time, opts, &mut Default::default())
    }

    fn base(db: &Db, key: &str) -> Option<String> {
        db.snapshot().unwrap().info(key).unwrap()
    }

    /// `import` leaves the areas of a full build, whichever loader reads the
    /// files, and later updates do not build all of them again.
    #[test]
    fn import_builds_the_areas() {
        let (start, dir) = squares("import-builds");
        let two = areas(&start);
        let time = r#" timestamp="2026-11-01T00:00:00Z""#;
        let [osm, history, untimed] =
            [("a.osm", time), ("a.osh", time), ("untimed.osm", "")].map(|(name, extra)| {
                let f = dir.join(name);
                std::fs::write(
                    &f,
                    format!(r#"<osm version="0.6">{}</osm>"#, squares_xml(extra)),
                )
                .unwrap();
                f
            });
        let diff = dir.join("b.osc");
        std::fs::write(
            &diff,
            format!(
                r#"<osmChange version="0.6"><modify>{}</modify></osmChange>"#,
                square(22, 2, "route")
            ),
        )
        .unwrap();
        let attic = crate::import::ImportOptions {
            attic: true,
            ..Default::default()
        };
        let no_meta = crate::import::ImportOptions {
            meta: false,
            ..Default::default()
        };
        let plain = crate::import::ImportOptions::default();
        for (what, files, time, opts, left) in [
            ("bulk", vec![&*osm], None, &plain, 2),
            ("without meta data", vec![&*osm], None, &no_meta, 2),
            ("from now on with history", vec![&*osm], None, &attic, 2),
            (
                "history file",
                vec![&*history],
                Some("2026-12-01T00:00:00Z"),
                &plain,
                2,
            ),
            ("without timestamps", vec![&*untimed], None, &plain, 2),
            ("changes only", vec![&*diff], None, &plain, 0),
            (
                "two files",
                vec![&*osm, &*diff],
                Some("2026-12-01T00:00:00Z"),
                &plain,
                1,
            ),
        ] {
            let path = dir.join("new");
            let _ = std::fs::remove_dir_all(&path);
            let db = Db::open(&path).unwrap();
            // as after a build without data: the areas must not count as current
            make_areas(&db).unwrap();
            import_files(&db, &files, time, opts).unwrap();
            assert!(
                areas(&db) == two[..left],
                "{what}: {} areas",
                areas(&db).len()
            );
            assert_eq!(base(&db, VERSION_KEY).as_deref(), Some(VERSION), "{what}");
            assert_eq!(
                base(&db, "area_base").unwrap_or_default(),
                base(&db, "osm_base").unwrap_or_default(),
                "{what}"
            );
            let mut t = db.write().unwrap();
            super::super::write_areas(&mut t, &[3_600_000_021].into(), Vec::new()).unwrap();
            t.commit().unwrap();
            crate::import::update_files(&db, &[], None, &mut Default::default()).unwrap();
            assert_eq!(
                areas(&db).len(),
                left.saturating_sub(1),
                "{what}: the update builds all areas again"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `import` into a database with current areas builds those that changed;
    /// with outdated ones it builds all.
    #[test]
    fn import_into_a_database_builds_what_it_needs() {
        let (db, dir) = squares("import-needs");
        let all = areas(&db);
        let f = dir.join("more.osc");
        let plain = Default::default();
        let lose_first = |version: &str| {
            let mut t = db.write().unwrap();
            super::super::write_areas(&mut t, &[3_600_000_021].into(), Vec::new()).unwrap();
            t.set_info(VERSION_KEY, version).unwrap();
            t.commit().unwrap();
        };
        let import = |version: u32, kind: &str, day: u32| {
            std::fs::write(
                &f,
                format!(
                    r#"<osmChange version="0.6"><modify>{}</modify></osmChange>"#,
                    square(22, version, kind)
                ),
            )
            .unwrap();
            import_files(
                &db,
                &[&f],
                Some(&format!("2026-12-{day:02}T00:00:00Z")),
                &plain,
            )
            .unwrap();
            assert_eq!(base(&db, "area_base"), base(&db, "osm_base"));
        };
        lose_first(VERSION);
        import(2, "route", 1);
        assert!(areas(&db).is_empty(), "relation 21 did not change");
        import(3, "boundary", 2);
        assert!(areas(&db) == all[1..], "relation 22 changed");
        lose_first("0");
        import(4, "boundary", 3);
        assert!(areas(&db) == all, "outdated areas");
        lose_first(VERSION);
        let mut t = db.write().unwrap();
        t.set_info("osm_base", "2026-12-04T00:00:00Z").unwrap();
        t.commit().unwrap();
        import(5, "boundary", 3);
        assert!(
            areas(&db) == all,
            "outdated areas with the time of the import"
        );
        let mut report = Default::default();
        for (rel, version) in [(21, 2), (22, 6)] {
            lose_first(VERSION);
            std::fs::write(
                &f,
                format!(
                    r#"<osmChange version="0.6"><modify>{}</modify></osmChange>"#,
                    square(rel, version, "boundary")
                ),
            )
            .unwrap();
            crate::import::import_file(&db, &f, &mut report).unwrap();
        }
        assert!(
            areas(&db) == all[1..],
            "the second file builds the area of the first again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The data of an import stays when its areas cannot be built, and an
    /// update without files builds them.
    #[test]
    fn failed_build_keeps_the_import() {
        let (start, dir) = squares("import-fails");
        let two = areas(&start);
        let osc = dir.join("change.osc");
        let db = Db::open(&dir.join("new")).unwrap();
        let tmp = dir.join("a-file");
        std::fs::write(&tmp, "").unwrap();
        let opts = crate::import::ImportOptions {
            tmp: Some(tmp.clone()),
            ..Default::default()
        };
        let e = import_files(&db, &[&osc], Some("2026-12-01T00:00:00Z"), &opts).unwrap_err();
        assert!(format!("{e:#}").contains("the data is imported"), "{e:#}");
        assert_eq!(
            (areas(&db).len(), base(&db, "osm_base").as_deref()),
            (0, Some("2026-12-01T00:00:00Z"))
        );
        db.check_complete(db.path()).unwrap();
        crate::import::update_files(&db, &[], None, &mut Default::default()).unwrap();
        assert!(areas(&db) == two);
        // --tmp is also the place for the temporary files of the areas
        std::fs::remove_file(&tmp).unwrap();
        let db = Db::open(&dir.join("other")).unwrap();
        for name in ["areas-tmp", "import-tmp"] {
            std::fs::write(db.path().join(name), "").unwrap();
        }
        import_files(&db, &[&osc], None, &opts).unwrap();
        assert!(areas(&db) == two);
        assert!(!tmp.exists(), "temporary files are left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The watchdog of `replicate` must see that a full build is running.
    #[test]
    fn full_build_marks_progress() {
        let (db, dir) = monaco("beat");
        let before = crate::replicate::BEATS_TEST.get();
        let r = make_areas(&db).unwrap();
        let beats = crate::replicate::BEATS_TEST.get() - before;
        let blocks = stored(&db).1;
        assert!(r.candidates > 20 && blocks > 20);
        assert!(
            beats >= r.candidates + blocks,
            "{beats} marks for {} candidates and {blocks} blocks",
            r.candidates
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `VERSION` has to change with the areas that the code builds.
    #[test]
    fn other_areas_need_another_version() {
        const RECORDED: (&str, u64) = ("1", 0x8d6a1346ad82d31b);
        let (db, dir) = monaco("version");
        make_areas(&db).unwrap();
        let mut lines = Vec::new();
        db.dump_lines(&mut |l| {
            if l.starts_with("a ") {
                lines.push(l)
            }
        })
        .unwrap();
        lines.sort_unstable();
        let mut h = rustc_hash::FxHasher::default();
        lines
            .iter()
            .for_each(|l| std::hash::Hasher::write(&mut h, l.as_bytes()));
        let hash = std::hash::Hasher::finish(&h);
        assert!(
            (VERSION, hash) == RECORDED,
            "the code builds other areas than before: raise VERSION, then record it here with the hash {hash:#x}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn commits(db: &Db) -> u64 {
        db.snapshot()
            .unwrap()
            .info("commits")
            .unwrap()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// The areas are replaced in one transaction: a query never sees the
    /// tables empty or half written, whatever their size.
    #[test]
    fn rebuild_is_one_transaction() {
        let (db, dir) = monaco("one-txn");
        make_areas(&db).unwrap();
        let full = stored(&db);
        assert!(full.0 > 20 && full.1 >= full.0, "{full:?}");
        // as if the area tables were larger than the checkpoint size of the appender (1 GiB)
        crate::bulk::CHECKPOINT_BYTES_TEST.set(Some(4096));
        let before = commits(&db);
        let stop = AtomicBool::new(false);
        let seen = std::thread::scope(|s| {
            let _stop = crate::exec::StopOnPanic(&stop);
            let reader = s.spawn(|| {
                let mut seen = std::collections::BTreeSet::new();
                while !stop.load(Ordering::Relaxed) {
                    seen.insert(stored(&db));
                }
                seen
            });
            for _ in 0..3 {
                make_areas(&db).unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            reader.join().unwrap()
        });
        crate::bulk::CHECKPOINT_BYTES_TEST.set(None);
        assert_eq!(stored(&db), full);
        assert_eq!(commits(&db) - before, 3, "commits of 3 rebuilds");
        assert_eq!(
            seen.into_iter().collect::<Vec<_>>(),
            vec![full],
            "what a reader saw during the rebuilds"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

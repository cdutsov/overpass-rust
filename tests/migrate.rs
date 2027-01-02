//! `examples/migrate.rs` against `data/format-4.mdb.gz`: `integration/made-up.osh` as version 0.4.0
//! imported it with `--history`, with its areas.

use heed::types::Bytes;
use overpass::import::{
    ImportOptions, ImportReport, import_file_with, set_base_timestamp, update_files,
};
use overpass::store::Db;
use overpass::update::areas;
use std::path::{Path, PathBuf};

#[path = "../examples/migrate.rs"]
#[allow(dead_code)]
mod script;
use script::migrate;

fn old_database(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("migrate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("old")).unwrap();
    let mut data = flate2::read::GzDecoder::new(&include_bytes!("data/format-4.mdb.gz")[..]);
    std::io::copy(
        &mut data,
        &mut std::fs::File::create(dir.join("old/data.mdb")).unwrap(),
    )
    .unwrap();
    dir
}

fn dump(db: &Db) -> String {
    let mut out = Vec::new();
    db.dump_logical(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn refused<T>(r: anyhow::Result<T>, why: &str) {
    let e = format!("{:#}", r.err().expect("an error"));
    assert!(e.contains(why), "{e}");
}

#[test]
fn the_copy_equals_an_import() {
    let dir = old_database("copy");
    let (old, new) = (dir.join("old"), dir.join("new"));
    refused(Db::open(&old), "examples/migrate.rs");
    refused(Db::open_read(&old, 8, 0), "examples/migrate.rs");
    migrate(&old, &new).unwrap();
    refused(migrate(&old, &new), "there is a database at");
    refused(
        migrate(&new, &dir.join("again")),
        "not a database of version 0.4",
    );

    let imported = Db::open(&dir.join("imported")).unwrap();
    let mut r = ImportReport::default();
    let opts = ImportOptions {
        attic: true,
        history: true,
        ..Default::default()
    };
    import_file_with(
        &imported,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/integration/made-up.osh"),
        &opts,
        &mut r,
    )
    .unwrap();
    set_base_timestamp(&imported, None, &r).unwrap();
    areas::make_areas(&imported).unwrap();

    let copy = Db::open(&new).unwrap();
    assert_eq!(dump(&copy), dump(&imported));

    let diff = dir.join("diff.osc");
    std::fs::write(&diff, r#"<osmChange version="0.6"><modify><node id="11" version="2" timestamp="2023-02-01T00:00:00Z" lat="50.41" lon="7.4"/></modify></osmChange>"#).unwrap();
    for db in [&copy, &imported] {
        update_files(
            db,
            std::slice::from_ref(&diff),
            None,
            &mut ImportReport::default(),
        )
        .unwrap();
    }
    assert_eq!(dump(&copy), dump(&imported));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_unfinished_copy_is_refused() {
    let dir = old_database("unfinished");
    let new = dir.join("new");
    // SAFETY: only this test uses the file.
    let old = unsafe {
        heed::EnvOpenOptions::new()
            .map_size(1 << 30)
            .max_dbs(48)
            .open(dir.join("old"))
    }
    .unwrap();
    let mut write = old.write_txn().unwrap();
    // the first table: before the change `Db::open` took such a copy for an empty database
    let table = old
        .open_database::<Bytes, Bytes>(&write, Some("a_data"))
        .unwrap()
        .unwrap();
    let key = table.first(&write).unwrap().unwrap().0.to_vec();
    table.put(&mut write, &key, b"\xff").unwrap();
    write.commit().unwrap();
    old.prepare_for_closing().wait();

    refused(migrate(&dir.join("old"), &new), "copying the table a_data");
    refused(Db::open_read(&new, 8, 0), "did not finish");
    refused(
        Db::open(&new).and_then(|db| db.check_complete(&new)),
        "did not finish",
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_copy_that_cannot_work_leaves_nothing_behind() {
    let dir = old_database("nothing");
    let new = dir.join("new");
    refused(migrate(&dir.join("none"), &new), "no database at");
    std::fs::create_dir_all(dir.join("other")).unwrap();
    Db::open(&dir.join("other")).unwrap();
    refused(
        migrate(&dir.join("other"), &new),
        "not a database of version 0.4",
    );
    assert!(!new.exists());
    assert!(script::enough_space(5 << 30, 5 << 30).is_ok());
    refused(
        script::enough_space(5 << 30, 4 << 30),
        "the copy needs up to 5.0 GiB, 4.0 GiB are free",
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

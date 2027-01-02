use super::*;
use crate::pii_scrub::{self, Action, PiiScrubPolicy};
use std::{fs, os::unix::fs::symlink, time::Instant};

fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let source = home.join("source");
    fs::create_dir(&source).unwrap();
    (dir, home, source)
}

fn export(home: &Path, source: &Path, id: &str) -> PathBuf {
    let output = home.join(id);
    let plan = pii_scrub::preview(&[source.to_owned()], &output, Default::default(), &[]).unwrap();
    let receipt = plan.run_catalogued(home, id.into(), None, &AtomicBool::new(false), &mut |_| {});
    assert_eq!(receipt.status, "done", "{receipt:?}");
    assert!(receipt.catalog_warning.is_none());
    output
}

#[test]
fn ai_stage_counts_only_include_recorded_issues() {
    let (_temp, home, source) = setup();
    let db = Catalog::open(&home).unwrap();
    assert_eq!(db.ai_stage_counts().unwrap(), (0, 0));
    fs::write(source.join("one.txt"), "fixture").unwrap();
    fs::write(source.join("unknown.bin"), "unsupported").unwrap();
    let output = export(&home, &source, "one");
    assert_eq!(db.ai_stage_counts().unwrap(), (1, 1));
    fs::remove_dir_all(output).unwrap();
    assert_eq!(db.ai_stage_counts().unwrap(), (1, 1));
    assert_eq!(
        db.files(None, Some("needs_attention"), &Page::default())
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn catalog_privacy_kept_columns_and_skips() {
    let (_temp, home, source) = setup();
    let mut db = Catalog::open(&home).unwrap();
    db.ai_action("Agent", "run", "run", "Review kept column", None)
        .unwrap();
    let output = home.join("clean");
    let header = "private_header_9f64";
    let cell = "private_cell_741c@example.org";
    let blocked = "private_block_7f62";
    let allowed = "private_allow_1ee2";
    let error = "private_error_4c68";
    fs::write(
        source.join("records.csv"),
        format!("{header},Details\n{cell},{blocked}\n"),
    )
    .unwrap();
    fs::write(
        source.join("bad.csv"),
        format!("name,value\n{error},bad,more\n"),
    )
    .unwrap();
    // The Office parser includes a duplicate ZIP member's name in its error.
    let mut archive = zip::ZipWriter::new(File::create(source.join("duplicate.docx")).unwrap());
    for name in [error.to_uppercase(), error.to_owned()] {
        archive
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
    }
    archive.finish().unwrap();
    fs::write(source.join("unknown.bin"), "unsupported").unwrap();
    symlink(source.join("records.csv"), source.join("link.csv")).unwrap();
    let policy = PiiScrubPolicy {
        blocklist_terms: vec![blocked.into()],
        allowlist_terms: vec![allowed.into()],
        column_actions: BTreeMap::from([(header.into(), Action::Keep)]),
        ..Default::default()
    };
    let plan = pii_scrub::preview(&[source], &output, policy, &[]).unwrap();
    let receipt = plan.run_catalogued(
        &home,
        "run".into(),
        Some("Agent"),
        &AtomicBool::new(false),
        &mut |_| {},
    );
    assert_eq!(receipt.status, "done", "{receipt:?}");
    assert_eq!(receipt.kept_columns_count, 1);
    assert_eq!(receipt.verification_scope, "passed_with_exclusions");
    let runs = db.runs(&Page::default()).unwrap();
    assert_eq!(runs[0]["kept_columns_count"], 1);
    assert_eq!(runs[0]["verification_scope"], "passed_with_exclusions");
    assert_eq!(runs[0]["actor"], "ai:Agent");
    assert_eq!(runs[0]["blocklist_count"], 1);
    assert_eq!(runs[0]["allowlist_count"], 1);
    let files = db.files(None, Some("cleaned"), &Page::default()).unwrap();
    assert_eq!(
        files[0]["kept_columns_coords_json"],
        json!([{"column":0,"output_index":0,"sheet":null}])
    );
    assert_eq!(files[0]["verification_scope"], "passed_with_exclusions");
    let skips = db.files(None, Some("skipped"), &Page::default()).unwrap();
    assert_eq!(skips.len(), 4);
    assert_eq!(db.ai_stage_counts().unwrap(), (1, 5));
    for code in [
        "unsupported_format",
        "symlink_refused",
        "malformed_csv",
        "inspection_failed",
    ] {
        assert!(skips.iter().any(|f| f["reason_code"] == code), "{skips:?}");
    }
    let history = db
        .history(files[0]["source_sha256"].as_str().unwrap())
        .unwrap();
    assert_eq!(history["notes"][0]["body"], "Review kept column");
    assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
    assert!(
        fs::read_to_string(files[0]["output_path"].as_str().unwrap())
            .unwrap()
            .contains(cell)
    );
    let private = home.join(".vectoraiz");
    assert_eq!(fs::metadata(&private).unwrap().mode() & 0o777, 0o700);
    for name in ["catalog.sqlite", "catalog.sqlite-wal", "catalog.sqlite-shm"] {
        let path = private.join(name);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let bytes = fs::read(path).unwrap();
        for secret in [header, cell, blocked, allowed, error] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
    }
}

#[test]
fn catalog_duplicate_names_and_history() {
    let (_temp, home, source) = setup();
    let a = source.join("same.csv");
    fs::write(&a, "email\na@example.org\n").unwrap();
    // Case-insensitive volumes need distinct inputs with identical basenames.
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    let b = other.join("same.csv");
    fs::write(&b, "email\nb@example.org\n").unwrap();
    fs::write(source.join("skip.bin"), "bad").unwrap();
    let output = home.join("out");
    let plan = pii_scrub::preview(&[source, other], &output, Default::default(), &[]).unwrap();
    let receipt = plan.run_catalogued(
        &home,
        "run".into(),
        None,
        &AtomicBool::new(false),
        &mut |_| {},
    );
    assert_eq!(receipt.files_processed, 2);
    let mut db = Catalog::open(&home).unwrap();
    let rows = db
        .files(Some("run"), Some("cleaned"), &Page::default())
        .unwrap();
    assert_ne!(rows[0]["output_path"], rows[1]["output_path"]);
    assert_ne!(rows[0]["source_sha256"], rows[1]["source_sha256"]);
    let key = rows[0]["source_sha256"].as_str().unwrap();
    let id = db.add_note("file", key, "First", None).unwrap();
    db.add_note("file", key, "Revised", Some(id)).unwrap();
    assert!(db.add_note("file", key, "Duplicate", Some(id)).is_err());
    db.set_tag("run", "run", "review", false).unwrap();
    let history = db.history(&rows[0]["id"].to_string()).unwrap();
    assert_eq!(history["notes"][0]["body"], "First");
    assert_eq!(history["notes"][1]["supersedes_id"], id);
    assert_eq!(history["tags"][0]["tag"], "review");
    assert_eq!(
        db.files(Some("run"), Some("skipped"), &Page::default())
            .unwrap()[0]["reason_code"],
        "unsupported_format"
    );
}

#[test]
fn catalog_cached_disk_state_matches_inventory() {
    let (_temp, home, root) = setup();
    let file = root.join("file");
    fs::write(&file, "sample").unwrap();
    let meta = fs::metadata(&file).unwrap();
    let size = meta.len();
    let modified = mtime(&meta);
    let link = root.join("link");
    symlink(&file, &link).unwrap();
    let parent_link = home.join("parent-link");
    symlink(&root, &parent_link).unwrap();
    let missing_root = home.join("missing");
    let missing_file = missing_root.join("file");
    let mut cache = ParentCache::default();
    for (base, path, len, time, expected) in [
        (&root, &file, size, modified, "present"),
        (&root, &file, size + 1, modified, "possibly_changed"),
        (&root, &file, size, modified + 1, "possibly_changed"),
        (&root, &link, size, modified, "unavailable"),
        (&root, &root, size, modified, "unavailable"),
        (
            &root,
            &parent_link.join("file"),
            size,
            modified,
            "unavailable",
        ),
        (
            &root,
            &root.join("../source/file"),
            size,
            modified,
            "unavailable",
        ),
        (&home, &missing_file, size, modified, "missing"),
        (&missing_root, &missing_file, size, modified, "unavailable"),
    ] {
        assert_eq!(disk_state(base, path, len, time), expected, "{path:?}");
        assert_eq!(
            cache.disk_state(base, path, len, time),
            expected,
            "{path:?}"
        );
    }
    fs::remove_file(&file).unwrap();
    assert_eq!(cache.disk_state(&root, &file, size, modified), "missing");
    fs::create_dir(&file).unwrap();
    assert_eq!(
        cache.disk_state(&root, &file, size, modified),
        "unavailable"
    );
}

#[test]
fn catalog_parent_cache_is_bounded() {
    let (_temp, home, _) = setup();
    let mut cache = ParentCache::default();
    for i in 0..=MAX_OPEN_PARENTS {
        let parent = home.join(i.to_string());
        fs::create_dir(&parent).unwrap();
        let file = parent.join("file");
        fs::write(&file, "data").unwrap();
        let meta = fs::metadata(&file).unwrap();
        assert_eq!(
            cache.disk_state(&home, &file, meta.len(), mtime(&meta)),
            "present"
        );
        assert!(cache.parents.len() <= MAX_OPEN_PARENTS);
    }
}

#[test]
fn catalog_attention_checks_last_row_and_reopens_parents() {
    let (_temp, home, source) = setup();
    fs::write(source.join("one.txt"), "fixture").unwrap();
    let folder = export(&home, &source, "one");
    let db = Catalog::open(&home).unwrap();
    db.db
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i+1 FROM n WHERE i<=1000)
        INSERT INTO run_files(run_id,source_path,outcome,entity_counts_json,dropped_columns_count,
        kept_columns_count,kept_columns_coords_json,metadata_stripped,verification_scope,
        output_path,output_size,output_mtime_ms,output_sha256)
        SELECT 'one','/source/'||i,'cleaned','{}',0,0,'[]',0,'readback_passed',
        f.output_path,f.output_size,f.output_mtime_ms,f.output_sha256
        FROM n JOIN run_files f ON f.id=1;",
        )
        .unwrap();
    let attention = || {
        db.files(None, Some("needs_attention"), &Page::default())
            .unwrap()
    };
    assert!(attention().is_empty());
    db.db
        .execute(
            "UPDATE run_files SET output_path=?1 WHERE id=1",
            [folder.join("missing").to_str().unwrap()],
        )
        .unwrap();
    let rows = attention();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["disk_state"], "missing");
    fs::rename(&folder, home.join("moved")).unwrap();
    assert_eq!(attention()[0]["disk_state"], "unavailable");
}

#[test]
fn catalog_hash_gate_and_disk_states() {
    let (_temp, home, source) = setup();
    fs::write(source.join("one.txt"), "hello world").unwrap();
    let folder = export(&home, &source, "one");
    let db = Catalog::open(&home).unwrap();
    assert!(db.index_gate(&home, &source).unwrap().is_none());
    assert!(db.index_gate(&home, &folder).unwrap().unwrap().verified);
    let file = folder.join("one-cleaned.txt");
    let times = fs::FileTimes::new().set_modified(fs::metadata(&file).unwrap().modified().unwrap());
    fs::write(&file, "hello earth").unwrap();
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(times)
        .unwrap();
    let cancel = AtomicBool::new(false);
    assert_eq!(db.sweep(None, &cancel).unwrap()["present"], 1);
    let check = db.verify_folder(&home, &folder).unwrap();
    assert!(!check.verified);
    assert_eq!(check.files[0].disk_state, "modified_since_verification");
    assert!(!db.index_gate(&home, &folder).unwrap().unwrap().verified);
    fs::remove_file(&file).unwrap();
    assert_eq!(db.sweep(None, &cancel).unwrap()["missing"], 1);
    assert_eq!(
        db.files(None, Some("needs_attention"), &Page::default())
            .unwrap()[0]["disk_state"],
        "missing"
    );
    assert!(!db.verify_folder(&home, &folder).unwrap().verified);
    symlink(source.join("one.txt"), &file).unwrap();
    assert!(!db.verify_folder(&home, &folder).unwrap().verified);
    fs::remove_file(&file).unwrap();
    fs::remove_dir(&folder).unwrap();
    assert_eq!(db.sweep(None, &cancel).unwrap()["unavailable"], 1);
    cancel.store(true, std::sync::atomic::Ordering::Release);
    assert!(db.sweep(None, &cancel).is_err());
}

#[test]
fn catalog_gate_ignores_nested_ds_store_and_protects_deleted_descendants() {
    let (_temp, home, source) = setup();
    fs::create_dir(source.join("nested")).unwrap();
    fs::write(source.join("nested/one.txt"), "hello world").unwrap();
    let folder = export(&home, &source, "clean");
    let db = Catalog::open(&home).unwrap();
    fs::write(folder.join("nested/.DS_Store"), "metadata").unwrap();
    let report = db.index_gate(&home, &home).unwrap().unwrap();
    assert!(report.verified);
    assert_eq!(report.outputs.digests.len(), 1);
    assert_eq!(
        report.outputs.digests[&folder.join("nested/one-cleaned.txt")],
        vz_core::pipeline::sha256(b"hello world")
    );
    fs::remove_dir_all(&folder).unwrap();
    let report = db.index_gate(&home, &home).unwrap().unwrap();
    assert!(report.verified);
    assert_eq!(report.outputs.roots, std::slice::from_ref(&folder));
    assert!(report.outputs.digests.is_empty());
    assert!(!db.verify_folder(&home, &folder).unwrap().verified);
}

#[test]
fn catalog_legacy_registry_manifest_gate() {
    let (_temp, home, source) = setup();
    fs::write(source.join("one.txt"), "fixture").unwrap();
    let output = home.join("clean");
    let plan = pii_scrub::preview(&[source], &output, Default::default(), &[]).unwrap();
    let roots = plan.preview.resolved_source_roots.clone();
    let receipt = plan.run("legacy".into(), &AtomicBool::new(false), &mut |_| {});
    pii_scrub::cleaned_outputs::record(&home, "legacy", output.clone(), roots, &receipt).unwrap();
    let db = Catalog::open(&home).unwrap();
    assert!(db.index_gate(&home, &output).unwrap().unwrap().verified);
    fs::write(output.join("one-cleaned.txt"), "changed").unwrap();
    assert!(!db.index_gate(&home, &output).unwrap().unwrap().verified);
    pii_scrub::cleaned_outputs::remove(&home, "legacy").unwrap();
    assert!(output.join("one-cleaned.txt").exists());
    assert!(db.index_gate(&home, &output).unwrap().is_none());
}

#[test]
fn catalog_mixed_relational_runs() {
    let (_temp, home, source) = setup();
    let input = source.join("one.txt");
    fs::write(&input, "hello alice@example.org").unwrap();
    let one = export(&home, &source, "one");
    fs::write(&input, "goodbye bob@example.org").unwrap();
    let two = export(&home, &source, "two");
    let db = Catalog::open(&home).unwrap();
    let combined = db.index_gate(&home, &home).unwrap().unwrap();
    assert!(combined.mixed_relational_runs);
    fs::copy(two.join("one-cleaned.txt"), one.join("second.txt")).unwrap();
    let result = db.verify_folder(&home, &one).unwrap();
    assert!(!result.verified && result.mixed_relational_runs);
    assert_eq!(result.run_ids, BTreeSet::from(["one".into(), "two".into()]));
}

#[test]
fn catalog_recovery_and_terminal_statuses() {
    let (_temp, home, source) = setup();
    let input = source.join("one.txt");
    fs::write(&input, "original").unwrap();
    let prepare = || {
        pii_scrub::preview(
            std::slice::from_ref(&source),
            &home.join("output"),
            Default::default(),
            &[],
        )
        .unwrap()
    };
    let mut live = Catalog::open(&home)
        .unwrap()
        .start(&prepare(), "orphan", "user")
        .unwrap();
    assert_eq!(Catalog::open(&home).unwrap().recover().unwrap(), 0);
    // Simulate exit before the worker's drop guard can close the run.
    live.closed = true;
    drop(live);
    let db = Catalog::open(&home).unwrap();
    assert_eq!(db.recover().unwrap(), 1);
    assert_eq!(db.recover().unwrap(), 0);
    prepare().run_catalogued(
        &home,
        "cancel".into(),
        None,
        &AtomicBool::new(true),
        &mut |_| {},
    );
    let plan = prepare();
    fs::write(&input, "replacement").unwrap();
    plan.run_catalogued(
        &home,
        "fail".into(),
        None,
        &AtomicBool::new(false),
        &mut |_| {},
    );
    let rows = db.runs(&Page::default()).unwrap();
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(rows[0]["error_code"], "source_changed");
    assert_eq!(rows[1]["status"], "cancelled");
    assert_eq!(rows[2]["status"], "interrupted");
    assert_eq!(
        db.files(None, Some("failed"), &Page::default())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn catalog_rejects_symlinks_and_preserves_published_files_on_failure() {
    let (_temp, home, source) = setup();
    let dir = home.join(".vectoraiz");
    symlink(&source, &dir).unwrap();
    assert!(Catalog::open(&home).is_err());
    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    let path = dir.join("catalog.sqlite");
    symlink(source.join("other"), &path).unwrap();
    assert!(Catalog::open(&home).is_err());
    fs::remove_file(&path).unwrap();
    let db = Catalog::open(&home).unwrap();
    db.db.execute_batch("CREATE TRIGGER reject_file BEFORE INSERT ON run_files BEGIN SELECT RAISE(FAIL,'private_error_4c68'); END;").unwrap();
    fs::write(source.join("one.txt"), "hello").unwrap();
    let output = home.join("output");
    let plan = pii_scrub::preview(&[source], &output, Default::default(), &[]).unwrap();
    let receipt = plan.run_catalogued(
        &home,
        "run".into(),
        None,
        &AtomicBool::new(false),
        &mut |_| {},
    );
    assert!(receipt.catalog_warning.is_some());
    assert!(output.join("one-cleaned.txt").exists());
    assert!(db.files(None, None, &Page::default()).unwrap().is_empty());
    assert!(!db.runs(&Page::default()).unwrap()[0]
        .to_string()
        .contains("private_error_4c68"));
}

#[test]
fn catalog_50k_paged_queries() {
    let (_temp, home, source) = setup();
    fs::write(source.join("one.txt"), "fixture").unwrap();
    export(&home, &source, "one");
    let db = Catalog::open(&home).unwrap();
    // Include stat checks in both file pages. Reuse one live output as a
    // synthetic measurement fixture instead of writing 50,000 customer files.
    db.db.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<50000)
        INSERT INTO run_files(run_id,source_path,outcome,reason_code,entity_counts_json,dropped_columns_count,
        kept_columns_count,kept_columns_coords_json,metadata_stripped,verification_scope,
        output_path,output_size,output_mtime_ms,output_sha256)
        SELECT 'one','/source/'||i,CASE WHEN i%4=0 THEN 'skipped' ELSE 'cleaned' END,
        CASE WHEN i%4=0 THEN 'unsupported_format' END,'{}',0,0,'[]',0,
        CASE WHEN i%4=0 THEN 'unchecked' ELSE 'readback_passed' END,
        CASE WHEN i%4<>0 THEN f.output_path END, f.output_size, f.output_mtime_ms, f.output_sha256
        FROM n JOIN run_files f ON f.id=1;").unwrap();
    let page = Page {
        offset: Some(100),
        limit: Some(50),
        search: None,
    };
    for name in ["runs", "files", "needs_attention"] {
        let start = Instant::now();
        let rows = match name {
            "runs" => db.runs(&Page::default()),
            "files" => db.files(None, None, &page),
            _ => db.files(None, Some(name), &page),
        }
        .unwrap();
        let elapsed = start.elapsed();
        println!("50k {name} {:.3} ms", elapsed.as_secs_f64() * 1000.);
        assert_eq!(rows.len(), if name == "runs" { 1 } else { 50 });
        assert!(elapsed < Duration::from_millis(100));
        if name == "needs_attention" {
            assert!(rows.iter().all(|row| row["outcome"] == "skipped"));
        }
    }
    assert_eq!(
        db.files(
            None,
            None,
            &Page {
                limit: Some(300),
                ..Default::default()
            }
        )
        .unwrap()
        .len(),
        200
    );
}

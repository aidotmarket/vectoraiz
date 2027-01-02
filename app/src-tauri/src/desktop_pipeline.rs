//! Read-only presentation helpers for the desktop query commands.
use std::{collections::HashMap, path::Path};
use vz_core::storage::State;

/// Keep engine model paths behind the desktop command boundary.
pub(crate) fn model_load_error(_: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "Re-index did not finish: search model unavailable; reinstall the search model and retry"
    )
}

pub(crate) fn reindex_error(error: anyhow::Error) -> String {
    let detail = error.to_string();
    let cause = detail
        .strip_prefix("Re-index did not finish: ")
        .unwrap_or(&detail);
    if cause.starts_with(vz_core::index::CATALOG_MISMATCH) {
        vz_core::index::CATALOG_MISMATCH.into()
    } else if detail.starts_with("Re-index did not finish")
        || detail.starts_with("Index published;")
    {
        detail
    } else {
        "Re-index did not finish: indexing unavailable; retry indexing".into()
    }
}

pub(crate) struct IndexOperation {
    pub cache: tokio::sync::OwnedMutexGuard<crate::models::EngineCache<vz_core::engine::Engines>>,
    pub cancel: tokio::sync::watch::Receiver<bool>,
    pub control: vz_core::active_index::ScanControl,
}

/// Shared command entry, including all request guards and cancellation setup.
pub(crate) fn begin_index(
    operations: &crate::models::Operations,
    folder: &str,
) -> Result<IndexOperation, String> {
    // Syntax only: availability belongs to the scanner's revocation decision.
    crate::models::validate_index_request(folder)?;
    let (cache, cancel, control) = operations.acquire_index()?;
    Ok(IndexOperation {
        cache,
        cancel,
        control,
    })
}

pub(crate) fn catalog_gate(
    home: &Path,
    folder: &Path,
) -> Result<Option<vz_core::index::VerifiedOutputs>, tauri::ipc::InvokeError> {
    // Let the scanner decide whether an unavailable source requires revocation.
    // If it reappears before the walk, no file has an approved digest.
    if !folder.is_dir() {
        return Ok(Some(vz_core::index::VerifiedOutputs {
            roots: vec![folder.to_owned()],
            ..Default::default()
        }));
    }
    let report = vz_pack::pii_scrub::catalog::Catalog::open(home)
        .and_then(|db| db.index_gate(home, folder))
        .map_err(|_| tauri::ipc::InvokeError::from("Catalog verification unavailable"))?;
    match report {
        Some(report) if !report.verified => Err(tauri::ipc::InvokeError::from(
            serde_json::json!({"error":"catalog_verification_failed","verification":report}),
        )),
        None => Ok(None),
        Some(mut report) => {
            if let Some(run) = report.verified_export {
                let export = vz_pack::pii_scrub::cleaned_outputs::verified_export_for_folder(
                    home,
                    &run.output_folder,
                );
                if export.as_ref() == Some(&run) {
                    report.outputs.verified_export =
                        Some(serde_json::to_string(&run).map_err(|_| {
                            tauri::ipc::InvokeError::from("Catalog verification unavailable")
                        })?);
                }
            }
            Ok(Some(report.outputs))
        }
    }
}

/// The desktop indexing command delegates source availability to the scanner:
/// missing current selections must revoke, while a missing different source must
/// preserve the published selection.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn index_command(
    data: &Path,
    folder: &Path,
    engines: &vz_core::engine::Engines,
    assets: &Path,
    progress: impl FnMut(&vz_core::index::Progress),
    control: &vz_core::active_index::ScanControl,
    include_files: Option<Vec<std::path::PathBuf>>,
    exclude_files: Vec<std::path::PathBuf>,
    verified: Option<vz_core::index::VerifiedOutputs>,
) -> anyhow::Result<vz_core::index::Progress> {
    vz_core::active_index::reindex_controlled(
        data,
        folder,
        engines,
        assets,
        progress,
        control,
        include_files,
        exclude_files,
        verified,
    )
    .await
}

/// Presentation only: keep canonical internal and source paths unchanged.
pub(crate) fn display_path(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    }
}

pub(crate) fn display_progress(value: &vz_core::index::Progress) -> vz_core::index::Progress {
    let mut display = value.clone();
    display.path = display_path(&display.path);
    display
}

pub(crate) fn require_index(root: &Path) -> Result<(), String> {
    require_index_with(root, |path| path.try_exists())
}

fn require_index_with(
    root: &Path,
    exists: impl FnOnce(&Path) -> std::io::Result<bool>,
) -> Result<(), String> {
    if matches!(exists(&root.join("recipe.json")), Ok(false))
        && matches!(State::has_persisted_documents(root), Ok(false))
    {
        return Err("Index a folder first.".into());
    }
    // Existing data, invalid recipes, and unknown filesystem/storage errors keep
    // the original pipeline diagnostic (including missing-recipe/re-index).
    Ok(())
}

pub(crate) fn file_names(state: &State) -> HashMap<String, String> {
    // The SQLite-selected generations are the visibility authority. A failed
    // optional name lookup must not replace a query result with a display error.
    state
        .documents()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|doc| {
            // Recognize both platforms' separators; never send a directory to UI.
            let name = doc.path.rsplit(['/', '\\']).next()?;
            if name.is_empty() {
                return None;
            }
            Some((doc.doc_id, name.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "vz-desktop-query-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn cleaned_output_index_enforces_catalog_and_revokes_missing_source() {
        use vz_pack::pii_scrub;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let assets = repo.join(".assets");
        let engines = vz_core::engine::Engines::load_embedding(
            &assets,
            &repo.join("spike/fixtures/models.json"),
            true,
        )
        .unwrap();
        let data = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let source = home.join("source");
        let output = home.join("clean");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested/a.txt"), "A searchable original.").unwrap();
        std::fs::write(source.join("nested/b.txt"), "A searchable document.").unwrap();
        let plan = pii_scrub::preview(
            std::slice::from_ref(&source),
            &output,
            Default::default(),
            &[],
        )
        .unwrap();
        let receipt =
            plan.run_catalogued(&home, "run".into(), None, &Default::default(), &mut |_| {});
        assert_eq!(receipt.status, "done");
        std::fs::write(output.join("nested/.DS_Store"), "metadata").unwrap();
        let scan = |folder: std::path::PathBuf, verified| {
            let (data, engines, assets) = (&data, &engines, &assets);
            async move {
                index_command(
                    data.path(),
                    &folder,
                    engines,
                    assets,
                    |_| {},
                    &Default::default(),
                    None,
                    vec![],
                    verified,
                )
                .await
            }
        };
        let docs =
            || State::review_documents(&vz_core::active_index::resolve_state(data.path())).unwrap();
        let approved = catalog_gate(&home, &output).unwrap();
        scan(output.clone(), approved).await.unwrap();
        assert_eq!(docs().len(), 2);
        let missing = home.join("missing");
        assert!(
            scan(missing.clone(), catalog_gate(&home, &missing).unwrap())
                .await
                .is_err()
        );
        assert_eq!(docs().len(), 2);
        let approved = catalog_gate(&home, &output).unwrap();
        let file = output.join("nested/b-cleaned.txt");
        std::fs::write(&file, "A searchable different").unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().len(),
            "A searchable document.".len() as u64
        );
        assert!(catalog_gate(&home, &output).is_err());
        let error = scan(output.clone(), approved).await.unwrap_err();
        assert!(
            error.to_string().contains("catalog verification"),
            "{error}"
        );
        let retained = docs();
        assert_eq!(retained.len(), 1);
        assert!(retained[0].path.ends_with("a-cleaned.txt"));
        std::fs::write(&file, "A searchable document.").unwrap();
        scan(output.clone(), catalog_gate(&home, &output).unwrap())
            .await
            .unwrap();
        assert_eq!(docs().len(), 2);
        std::fs::remove_dir_all(&output).unwrap();
        assert!(scan(output.clone(), catalog_gate(&home, &output).unwrap())
            .await
            .is_err());
        assert!(docs().is_empty());
        scan(home.clone(), catalog_gate(&home, &home).unwrap())
            .await
            .unwrap();
        assert_eq!(docs().len(), 2);

        scan(source.clone(), catalog_gate(&home, &source).unwrap())
            .await
            .unwrap();
        let active = vz_core::active_index::resolve(data.path());
        let approved = catalog_gate(&home, &home).unwrap();
        std::fs::create_dir(&output).unwrap();
        std::fs::write(output.join("new.txt"), "Unverified document.").unwrap();
        let error = scan(home.clone(), approved).await.unwrap_err();
        assert_eq!(reindex_error(error), vz_core::index::CATALOG_MISMATCH);
        assert_eq!(vz_core::active_index::resolve(data.path()), active);
        assert_eq!(docs().len(), 2);
    }

    #[tokio::test]
    async fn desktop_index_missing_source_and_startup_cancel() {
        use vz_core::{active_index, engine::Engines};
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let assets = repo.join(".assets");
        let engines =
            Engines::load_embedding(&assets, &repo.join("spike/fixtures/models.json"), true)
                .unwrap();
        let data = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let a = parent.path().join("A");
        std::fs::create_dir(&a).unwrap();
        std::fs::write(a.join("a.txt"), "Desktop searchable archive content.").unwrap();
        let operations = crate::models::Operations::default();
        async fn command(
            operations: &crate::models::Operations,
            data: &Path,
            folder: &Path,
            engines: &Engines,
            assets: &Path,
        ) -> anyhow::Result<()> {
            let IndexOperation {
                cache: _guard,
                cancel: _cancel,
                control,
            } = begin_index(operations, folder.to_str().unwrap()).map_err(anyhow::Error::msg)?;
            index_command(
                data,
                folder,
                engines,
                assets,
                |_| {},
                &control,
                None,
                vec![],
                None,
            )
            .await?;
            Ok(())
        }
        command(&operations, data.path(), &a, &engines, &assets)
            .await
            .unwrap();
        let root = active_index::resolve(data.path());
        let vector = engines.vector("archive", true).unwrap();
        let search = || async {
            State::open(&root)
                .unwrap()
                .search("archive", &vector, 5)
                .await
                .unwrap()
        };
        assert!(!search().await.is_empty());
        assert!(command(
            &operations,
            data.path(),
            &parent.path().join("missing-B"),
            &engines,
            &assets
        )
        .await
        .is_err());
        assert!(!search().await.is_empty());
        std::fs::write(a.join("new.txt"), "Cancelled startup must stay private.").unwrap();
        let before = std::fs::read(root.join("state.sqlite")).unwrap();
        let IndexOperation {
            cache: guard,
            cancel: _cancel,
            control,
        } = begin_index(&operations, a.to_str().unwrap()).unwrap();
        assert!(operations.request_cancel());
        assert!(control.is_cancelled());
        assert!(index_command(
            data.path(),
            &a,
            &engines,
            &assets,
            |_| {},
            &control,
            None,
            vec![],
            None,
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(root.join("state.sqlite")).unwrap(), before);
        drop(guard);
        std::fs::remove_dir_all(&a).unwrap();
        assert!(command(&operations, data.path(), &a, &engines, &assets)
            .await
            .is_err());
        assert!(search().await.is_empty());
    }

    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum SnapshotContents {
        Bytes(Vec<u8>),
        LockedFileSize(u64),
    }

    fn snapshot(root: &Path) -> Vec<(std::path::PathBuf, SnapshotContents)> {
        fn visit(path: &Path, out: &mut Vec<(std::path::PathBuf, SnapshotContents)>) {
            if !path.exists() {
                return;
            }
            if path.is_dir() {
                out.push((path.to_owned(), SnapshotContents::Bytes(Vec::new())));
                for entry in std::fs::read_dir(path).unwrap() {
                    visit(&entry.unwrap().path(), out);
                }
            } else {
                // Never byte-read SQLite files, even with the writer closed.
                // Metadata failures must fail the test, not compare None == None.
                let contents = if path.file_name().is_some_and(|name| {
                    name == "state.sqlite"
                        || name == "state.sqlite-wal"
                        || name == "state.sqlite-shm"
                        || name == "writer.lock"
                }) {
                    SnapshotContents::LockedFileSize(std::fs::metadata(path).unwrap().len())
                } else {
                    SnapshotContents::Bytes(std::fs::read(path).unwrap())
                };
                out.push((path.to_owned(), contents));
            }
        }
        let mut out = Vec::new();
        visit(root, &mut out);
        out.sort();
        out
    }

    type LogicalDatabase = Vec<(String, Vec<Vec<String>>)>;

    fn logical_snapshot(
        root: &Path,
        writer: Option<&State>,
    ) -> anyhow::Result<Option<LogicalDatabase>> {
        if !root.join("state.sqlite").try_exists()? {
            return Ok(None);
        }
        fn dump(state: &State, schema: &str) -> anyhow::Result<LogicalDatabase> {
            let mut tables = state.db.prepare(&format!(
                "SELECT name FROM {schema}.sqlite_schema WHERE type='table' ORDER BY name"
            ))?;
            let mut names = vec!["sqlite_schema".to_owned()];
            names.extend(
                tables
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?,
            );
            let mut result = Vec::new();
            for name in names {
                let quoted = name.replace('"', "\"\"");
                let mut stmt = state
                    .db
                    .prepare(&format!("SELECT * FROM {schema}.\"{quoted}\""))?;
                let columns = stmt.column_count();
                let mut rows = stmt
                    .query_map([], |row| {
                        // ValueRef's Debug preserves SQLite types and every byte of
                        // text/blob values, including NULL and embedded separators.
                        (0..columns)
                            .map(|i| row.get_ref(i).map(|v| format!("{v:?}")))
                            .collect::<Result<Vec<_>, _>>()
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.sort();
                result.push((name, rows));
            }
            Ok(result)
        }
        if let Some(state) = writer {
            return dump(state, "main").map(Some);
        }
        // Obtain an observer connection without opening/recovering the target
        // through State::open. ATTACH honors URI read-only flags; DETACH closes
        // the target before returning, so the snapshot holds no target locks.
        let observer_root = Temp::new();
        let observer = State::open(&observer_root.0)?;
        let path = root.join("state.sqlite");
        let path = path
            .to_str()
            .unwrap()
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let mode = if root.join("state.sqlite-wal").try_exists()? {
            "readonly_shm=1"
        } else {
            "immutable=1"
        };
        observer.db.execute(
            "ATTACH DATABASE ?1 AS observed",
            [format!("file:{path}?mode=ro&{mode}")],
        )?;
        let result = dump(&observer, "observed");
        observer.db.execute_batch("DETACH DATABASE observed")?;
        result.map(Some)
    }

    fn check_preflight(root: &Path, writer: Option<&State>, expected: Result<(), String>) {
        assert_storage_unchanged(root, writer, || assert_eq!(require_index(root), expected));
    }

    fn assert_storage_unchanged(root: &Path, writer: Option<&State>, action: impl FnOnce()) {
        let files = snapshot(root);
        let database = logical_snapshot(root, writer).unwrap();
        action();
        assert_eq!(
            logical_snapshot(root, writer).unwrap(),
            database,
            "preflight changed database contents"
        );
        assert_eq!(snapshot(root), files, "preflight changed files");
    }

    #[test]
    fn published_index_warning_preserves_outcome_without_private_cause() {
        for step in ["durability", "generation cleanup"] {
            let outcome = format!("Index published; {step} step must be retried");
            let error = anyhow::anyhow!("private filesystem cause /private/source")
                .context(outcome.clone());
            assert_eq!(reindex_error(error), outcome);
        }
    }

    #[test]
    fn catalog_mismatch_preserves_only_fixed_guidance() {
        let error = anyhow::anyhow!(
            "Re-index did not finish: {}; /private/source",
            vz_core::index::CATALOG_MISMATCH
        );
        assert_eq!(
            reindex_error(error),
            "File changed after catalog verification. Use Verify folder in Library."
        );
    }

    #[test]
    fn missing_model_reindex_error_is_path_free() {
        let temp = Temp::new();
        let pins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spike/fixtures/models.json");
        let error = vz_core::engine::Engines::load_embedding(&temp.0, &pins, true)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains(temp.0.to_str().unwrap()));
        let message = reindex_error(model_load_error(error));
        assert!(message.contains("search model unavailable"));
        assert!(!message.contains(temp.0.to_str().unwrap()));
    }

    #[test]
    #[should_panic(expected = "preflight changed database contents")]
    fn logical_comparison_rejects_same_size_persisted_value_change() {
        let temp = Temp::new();
        let state = State::open(&temp.0).unwrap();
        state
            .db
            .execute("INSERT INTO jobs VALUES (1, '/doc', 'ready', NULL)", [])
            .unwrap();
        // Seed one WAL frame for this page, then update it again so the WAL
        // frame count, as well as the main database size, remains unchanged.
        state
            .db
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        state
            .db
            .execute("UPDATE jobs SET status='other' WHERE id=1", [])
            .unwrap();
        state
            .db
            .execute_batch("PRAGMA wal_checkpoint(PASSIVE)")
            .unwrap();
        let files = snapshot(&temp.0);
        assert_storage_unchanged(&temp.0, Some(&state), || {
            state
                .db
                .execute("UPDATE jobs SET status='ready' WHERE id=1", [])
                .unwrap();
            assert_eq!(
                snapshot(&temp.0),
                files,
                "negative control must preserve file sizes"
            );
        });
    }

    #[test]
    fn preflight_releases_connections_on_empty_populated_and_query_error_paths() {
        for contents in ["empty", "populated", "query error"] {
            let temp = Temp::new();
            let state = State::open(&temp.0).unwrap();
            let expected = match contents {
                "empty" => Err("Index a folder first.".into()),
                "populated" => {
                    state.db.execute("INSERT INTO documents VALUES ('doc','/doc',1,'mtime','hash','generation')", []).unwrap();
                    Ok(())
                }
                _ => {
                    state.db.execute_batch("DROP TABLE documents").unwrap();
                    Ok(())
                }
            };
            let observer_root = Temp::new();
            let observer = State::open(&observer_root.0).unwrap();
            observer.db.busy_timeout(std::time::Duration::ZERO).unwrap();
            observer
                .db
                .execute(
                    "ATTACH DATABASE ?1 AS probe",
                    [temp.0.join("state.sqlite").to_str().unwrap()],
                )
                .unwrap();
            observer
                .db
                .execute_batch("PRAGMA probe.locking_mode=EXCLUSIVE")
                .unwrap();
            let exclusive = || {
                observer.db.execute_batch(
                    "BEGIN EXCLUSIVE; SELECT count(*) FROM probe.sqlite_schema; ROLLBACK;",
                )
            };
            // Negative control: a live WAL connection really blocks this probe
            // on every platform, even when it has no outstanding statement.
            assert!(
                exclusive().is_err(),
                "live State did not block exclusive access"
            );
            // Release the control probe before calling the gate.
            observer.db.execute_batch("DETACH DATABASE probe").unwrap();
            check_preflight(&temp.0, Some(&state), expected.clone());
            drop(state);
            observer
                .db
                .execute(
                    "ATTACH DATABASE ?1 AS probe",
                    [temp.0.join("state.sqlite").to_str().unwrap()],
                )
                .unwrap();
            observer
                .db
                .execute_batch("PRAGMA probe.locking_mode=EXCLUSIVE")
                .unwrap();
            exclusive().expect("preflight leaked a connection after State was dropped");
            observer.db.execute_batch("DETACH DATABASE probe").unwrap();

            check_preflight(&temp.0, None, expected);
            observer
                .db
                .execute(
                    "ATTACH DATABASE ?1 AS probe",
                    [temp.0.join("state.sqlite").to_str().unwrap()],
                )
                .unwrap();
            observer
                .db
                .execute_batch("PRAGMA probe.locking_mode=EXCLUSIVE")
                .unwrap();
            exclusive().expect("closed-writer preflight leaked a connection");
            observer.db.execute_batch("DETACH DATABASE probe").unwrap();
        }
    }

    #[test]
    fn shared_search_and_ask_preflight_preserves_storage_and_original_errors() {
        for _command in ["pipeline_search", "pipeline_ask"] {
            let temp = Temp::new();
            let root = temp.0.join("index");
            check_preflight(&root, None, Err("Index a folder first.".into()));
            std::fs::create_dir(&root).unwrap();
            check_preflight(&root, None, Err("Index a folder first.".into()));
            let state = State::open(&root).unwrap();
            check_preflight(&root, Some(&state), Err("Index a folder first.".into()));
            drop(state);
            check_preflight(&root, None, Err("Index a folder first.".into()));
            let state = State::open(&root).unwrap();
            // SQLite document rows remain authoritative even if generation files
            // and the recipe have been lost. Preserve the core recipe diagnostic.
            state
                .db
                .execute(
                    "INSERT INTO documents VALUES ('doc','/doc',1,'mtime','hash','generation')",
                    [],
                )
                .unwrap();
            check_preflight(&root, Some(&state), Ok(()));
            let recipe: vz_core::engine::Recipe = serde_json::from_value(serde_json::json!({
                "model":"test", "sha256":"hash", "dimensions":4,
                "dtype":"float32", "pooling":"cls", "normalization":"l2",
                "tokenizer":"embedded", "max_tokens":512, "document_prefix":"",
                "query_prefix":"", "chunker":{"version":"vz-1"},
                "llama_commit":vz_core::engine::LLAMA_COMMIT
            }))
            .unwrap();
            let original = state.validate_recipe(&recipe).unwrap_err();
            assert!(format!("{original:#}").contains("index recipe missing; re-index required"));
            // Checkpointed data must also be read without recreating WAL/SHM.
            drop(state);
            check_preflight(&root, None, Ok(()));
            std::fs::write(
                root.join("recipe.json"),
                serde_json::to_vec(&recipe).unwrap(),
            )
            .unwrap();
            check_preflight(&root, None, Ok(()));
            let state = State::open(&root).unwrap();
            assert!(state.validate_recipe(&recipe).is_ok());
            assert!(state.documents().is_err());
        }
    }

    #[test]
    fn filesystem_errors_pass_through_without_creating_state() {
        let temp = Temp::new();
        let root = temp.0.join("absent");
        let before = snapshot(&temp.0);
        assert_eq!(
            require_index_with(&root, |_| Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected denial"
            ))),
            Ok(())
        );
        assert_eq!(snapshot(&temp.0), before);
    }

    #[cfg(unix)]
    #[test]
    fn non_directory_root_matches_platform_filesystem_behavior() {
        let temp = Temp::new();
        let root = temp.0.join("file");
        std::fs::write(&root, b"not a directory").unwrap();
        let before = snapshot(&temp.0);
        let exists = root.join("recipe.json").try_exists();
        #[cfg(unix)]
        {
            assert_eq!(exists.unwrap_err().raw_os_error(), Some(20)); // ENOTDIR
            assert_eq!(require_index(&root), Ok(()));
        }
        assert_eq!(snapshot(&temp.0), before);
    }

    #[test]
    fn incomplete_wal_state_is_not_initialized_by_preflight() {
        let temp = Temp::new();
        drop(State::open(&temp.0).unwrap());
        std::fs::write(temp.0.join("state.sqlite-wal"), b"damaged WAL").unwrap();
        assert!(!temp.0.join("state.sqlite-shm").exists());
        let before = snapshot(&temp.0);
        assert!(logical_snapshot(&temp.0, None).is_err());
        assert_eq!(require_index(&temp.0), Ok(()));
        assert!(logical_snapshot(&temp.0, None).is_err());
        assert_eq!(snapshot(&temp.0), before);
    }

    #[test]
    fn surviving_generation_without_database_is_not_a_new_index() {
        let temp = Temp::new();
        std::fs::create_dir_all(temp.0.join("generations/active")).unwrap();
        std::fs::write(temp.0.join("generations/active/document.json"), b"{}").unwrap();
        let before = snapshot(&temp.0);
        check_preflight(&temp.0, None, Ok(()));
        assert_eq!(snapshot(&temp.0), before);
    }

    #[test]
    fn seeded_recipe_and_other_errors_are_left_to_core() {
        let temp = Temp::new();
        let state = State::open(&temp.0).unwrap();
        let recipe = state.root.join("recipe.json");
        std::fs::write(&recipe, b"invalid recipe").unwrap();
        // Existence, not parsing or error text, controls this display-only gate.
        check_preflight(&state.root, Some(&state), Ok(()));
        assert_eq!(std::fs::read(recipe).unwrap(), b"invalid recipe");
    }

    #[tokio::test]
    async fn seeded_index_search_is_unchanged_by_query_gate() {
        let temp = Temp::new();
        let mut state = State::open(&temp.0).unwrap();
        let recipe: vz_core::engine::Recipe = serde_json::from_value(serde_json::json!({
            "model":"test", "sha256":"hash", "dimensions":4,
            "dtype":"float32", "pooling":"cls", "normalization":"l2",
            "tokenizer":"embedded", "max_tokens":512, "document_prefix":"",
            "query_prefix":"query: ", "chunker":{"version":"vz-1"},
            "llama_commit":vz_core::engine::LLAMA_COMMIT
        }))
        .unwrap();
        let recipe_bytes = serde_json::to_vec(&recipe).unwrap();
        std::fs::write(state.root.join("recipe.json"), &recipe_bytes).unwrap();
        let doc: vz_core::pipeline::Document = serde_json::from_value(serde_json::json!({
            "doc_id":"seed", "path":"/docs/lighthouse.txt", "sha256":"hash", "bytes":10,
            "pages":1, "kind":"txt", "chunks":[{
                "chunk_id":"chunk", "doc_id":"seed", "text":"lighthouse cats",
                "page":1, "heading_path":[], "token_count":2, "embedding":[1.0,0.0,0.0,0.0]
            }]
        }))
        .unwrap();
        let generation = state.stage(&doc).await.unwrap();
        state.commit(&doc, "mtime", &generation).unwrap();
        let before = state
            .search("lighthouse", &[1.0, 0.0, 0.0, 0.0], 3)
            .await
            .unwrap();
        assert_eq!(before.len(), 1);
        for _ in 0..2 {
            // Search and Ask use the same gate and core retrieval.
            check_preflight(&state.root, Some(&state), Ok(()));
            let after = state
                .search("lighthouse", &[1.0, 0.0, 0.0, 0.0], 3)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
        }
        assert_eq!(
            std::fs::read(state.root.join("recipe.json")).unwrap(),
            recipe_bytes
        );
        assert_eq!(state.generations().unwrap(), vec![generation]);
        std::fs::remove_file(state.root.join("recipe.json")).unwrap();
        // Also exercise the gate after the writer has checkpointed and closed.
        drop(state);
        for _command in ["pipeline_search", "pipeline_ask"] {
            let before = snapshot(&temp.0);
            check_preflight(&temp.0, None, Ok(()));
            assert_eq!(snapshot(&temp.0), before);
            let state = State::open(&temp.0).unwrap();
            assert!(format!("{:#}", state.validate_recipe(&recipe).unwrap_err())
                .contains("index recipe missing; re-index required"));
            drop(state);
        }
    }

    #[test]
    fn resolves_only_active_documents_to_basenames_and_missing_ids_fall_back() {
        let temp = Temp::new();
        let mut state = State::open(&temp.0).unwrap();
        for (id, path) in [
            ("unix", "/private/docs/lighthouse.txt"),
            ("windows", "C:\\private\\docs\\budget.txt"),
        ] {
            let doc: vz_core::pipeline::Document = serde_json::from_value(serde_json::json!({
                "doc_id": id, "path": path, "sha256": "hash", "bytes": 1,
                "pages": 1, "kind": "txt", "chunks": []
            }))
            .unwrap();
            let generation = format!("active-{id}");
            let dir = state.root.join("generations").join(&generation);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("document.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
            state.commit(&doc, "mtime", &generation).unwrap();
        }
        let inactive = state.root.join("generations/inactive");
        std::fs::create_dir(&inactive).unwrap();
        std::fs::write(inactive.join("document.json"), br#"{"doc_id":"inactive","path":"/private/hidden.txt","sha256":"hash","bytes":1,"pages":1,"kind":"txt","chunks":[]}"#).unwrap();
        let names = file_names(&state);
        assert!(!names.contains_key("inactive"));
        assert_eq!(
            names.get("unix").map(String::as_str),
            Some("lighthouse.txt")
        );
        assert_eq!(names.get("windows").map(String::as_str), Some("budget.txt"));
        // No name serializes as null; the UI retains its Document <id> fallback.
        assert_eq!(
            serde_json::json!({"file_name": names.get("missing")})["file_name"],
            serde_json::Value::Null
        );
        std::fs::remove_file(state.root.join("generations/active-unix/document.json")).unwrap();
        assert!(file_names(&state).is_empty());
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;
    #[test]
    fn indexing_progress_only_normalizes_its_display_copy() {
        for (source, expected) in [
            (r"\\?\C:\Documents\a.docx", r"C:\Documents\a.docx"),
            (r"\\?\UNC\server\share\a.docx", r"\\server\share\a.docx"),
            ("/Users/max/a.docx", "/Users/max/a.docx"),
        ] {
            let original = vz_core::index::Progress {
                path: source.into(),
                completed: 3,
                ..Default::default()
            };
            let display = display_progress(&original);
            assert_eq!(display.path, expected);
            assert_eq!(display.completed, original.completed);
            assert_eq!(original.path, source);
        }
    }
}

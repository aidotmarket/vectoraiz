use crate::cleaned_outputs::registry_home;
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tauri::Runtime;
use vz_pack::pii_scrub::catalog::{Catalog, Page, Verification};

async fn query<R: Runtime, T: Send + 'static>(
    app: tauri::AppHandle<R>,
    f: impl FnOnce(Catalog, PathBuf) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    let home = registry_home(&app)?;
    tauri::async_runtime::spawn_blocking(move || f(Catalog::open(&home)?, home))
        .await
        .map_err(|_| "Catalog worker unavailable")?
        .map_err(|_| "Catalog request failed".into())
}

#[tauri::command]
pub(crate) async fn catalog_runs<R: Runtime>(
    app: tauri::AppHandle<R>,
    offset: Option<usize>,
    limit: Option<usize>,
    search: Option<String>,
) -> Result<Vec<Value>, String> {
    query(app, move |db, _| {
        db.runs(&Page {
            offset,
            limit,
            search,
        })
    })
    .await
}

#[tauri::command]
pub(crate) async fn catalog_files<R: Runtime>(
    app: tauri::AppHandle<R>,
    run_id: Option<String>,
    filter: Option<String>,
    search: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Vec<Value>, String> {
    query(app, move |db, _| {
        db.files(
            run_id.as_deref(),
            filter.as_deref(),
            &Page {
                offset,
                limit,
                search,
            },
        )
    })
    .await
}

#[tauri::command]
pub(crate) async fn catalog_file_history<R: Runtime>(
    app: tauri::AppHandle<R>,
    key: String,
) -> Result<Value, String> {
    query(app, move |db, _| db.history(&key)).await
}

#[tauri::command]
pub(crate) async fn catalog_add_note<R: Runtime>(
    app: tauri::AppHandle<R>,
    target_kind: String,
    target_key: String,
    body: String,
    supersedes_id: Option<i64>,
) -> Result<i64, String> {
    query(app, move |mut db, _| {
        db.add_note(&target_kind, &target_key, &body, supersedes_id)
    })
    .await
}

#[tauri::command]
pub(crate) async fn catalog_set_tag<R: Runtime>(
    app: tauri::AppHandle<R>,
    target_kind: String,
    target_key: String,
    tag: String,
    remove: Option<bool>,
) -> Result<(), String> {
    query(app, move |mut db, _| {
        db.set_tag(&target_kind, &target_key, &tag, remove.unwrap_or_default())
    })
    .await
}

#[derive(Default)]
pub(crate) struct Sweeps(Mutex<Option<Arc<AtomicBool>>>);

impl Sweeps {
    pub(crate) fn replace(&self, next: Option<Arc<AtomicBool>>) {
        if let Some(active) = std::mem::replace(&mut *self.0.lock().unwrap(), next) {
            active.store(true, Ordering::Release);
        }
    }
}

#[tauri::command]
pub(crate) async fn catalog_sweep<R: Runtime>(
    app: tauri::AppHandle<R>,
    sweeps: tauri::State<'_, Sweeps>,
    run_id: Option<String>,
) -> Result<Value, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    sweeps.replace(Some(cancel.clone()));
    query(app, move |db, _| db.sweep(run_id.as_deref(), &cancel)).await
}

#[tauri::command]
pub(crate) async fn catalog_verify_folder<R: Runtime>(
    app: tauri::AppHandle<R>,
    output_folder: PathBuf,
) -> Result<Verification, String> {
    query(app, move |db, home| db.verify_folder(&home, &output_folder)).await
}

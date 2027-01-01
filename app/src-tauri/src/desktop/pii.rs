use crate::cleaned_outputs::registry_home;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tauri::{Emitter, Manager, Runtime};
use vz_core::estate_inventory::canonicalize_user_root;
use vz_pack::pii_scrub::{self, PiiScrubPolicy, PiiScrubPreview, Prepared, ScrubProvenanceReceipt};

#[derive(Default)]
pub(super) struct PiiJobs(Mutex<Jobs>);

#[derive(Default)]
struct Jobs {
    roots: std::collections::BTreeSet<PathBuf>,
    preview: Option<Prepared>,
    active: Option<(String, Arc<AtomicBool>)>,
    receipt: Option<(String, ScrubProvenanceReceipt)>,
}

impl PiiJobs {
    pub(super) fn with_preview<T>(
        &self,
        id: &str,
        map: impl FnOnce(&PiiScrubPreview) -> T,
    ) -> Option<T> {
        let jobs = self.0.lock().unwrap();
        jobs.preview
            .as_ref()
            .filter(|plan| plan.preview.preview_id == id)
            .map(|plan| map(&plan.preview))
    }

    pub(super) fn remember(&self, roots: &[PathBuf]) {
        self.0.lock().unwrap().roots.extend(roots.iter().cloned());
    }

    pub(super) fn cancel_active(&self) {
        if let Some((_, cancel)) = &self.0.lock().unwrap().active {
            cancel.store(true, Ordering::Release);
        }
    }
}

pub(crate) fn private_paths<R: Runtime>(app: &tauri::AppHandle<R>) -> Result<Vec<PathBuf>, String> {
    let local = app
        .path()
        .app_local_data_dir()
        .map_err(|_| "Application storage unavailable")?;
    [
        local,
        super::data_root(app)?,
        registry_home(app)?.join(".vectoraiz"),
    ]
    .into_iter()
    .map(|path| {
        let ancestor = path
            .ancestors()
            .find(|p| p.exists())
            .ok_or("Application storage unavailable")?;
        let root = ancestor
            .canonicalize()
            .map_err(|_| "Application storage unavailable")?;
        Ok(root.join(path.strip_prefix(ancestor).unwrap()))
    })
    .collect()
}

#[derive(serde::Serialize)]
pub(super) struct Resolved {
    pub(super) resolved: Vec<PathBuf>,
    pub(super) rejected: Vec<PathBuf>,
    rejection_reasons: Vec<String>,
}

#[tauri::command]
pub(super) fn pii_resolve_paths<R: Runtime>(
    app: tauri::AppHandle<R>,
    paths: Vec<PathBuf>,
    validate_output: Option<bool>,
) -> Result<Resolved, String> {
    resolve_paths(&private_paths(&app)?, paths, validate_output)
}

pub(super) fn resolve_paths(
    private: &[PathBuf],
    paths: Vec<PathBuf>,
    validate_output: Option<bool>,
) -> Result<Resolved, String> {
    let mut result = Resolved {
        resolved: vec![],
        rejected: vec![],
        rejection_reasons: vec![],
    };
    for path in paths {
        match pii_scrub::resolve_source(&path, private) {
            Ok(valid) => result.resolved.push(valid),
            Err(error) => {
                result.rejected.push(path);
                result
                    .rejection_reasons
                    .push(pii_scrub::access_error(&error));
            }
        }
    }
    if validate_output == Some(true) && result.rejected.is_empty() {
        let (output, sources) = result.resolved.split_last().ok_or("invalid_output")?;
        pii_scrub::validate_selection(sources, output, private)
            .map_err(|error| pii_scrub::access_error(&error))?;
    }
    Ok(result)
}

#[tauri::command]
pub(super) async fn pii_prepare_ai_handoff<R: Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<pii_scrub::handoff::Guide, String> {
    let home = app.path().home_dir().map_err(|_| "ai_guide_unavailable")?;
    tauri::async_runtime::spawn_blocking(move || {
        pii_scrub::handoff::prepare(&home).map_err(|_| "ai_guide_unavailable".into())
    })
    .await
    .map_err(|_| "ai_guide_unavailable".to_owned())?
}

#[tauri::command]
pub(super) async fn pii_load_ai_handoff<R: Runtime>(
    app: tauri::AppHandle<R>,
    pasted_json: Option<String>,
) -> Result<pii_scrub::handoff::Loaded, String> {
    let home = app.path().home_dir().map_err(|_| "ai_config_unavailable")?;
    tauri::async_runtime::spawn_blocking(move || {
        pii_scrub::handoff::load(&home, pasted_json.as_deref()).map_err(|error| {
            match error.to_string().as_str() {
                code @ ("invalid_ai_config" | "ai_config_too_large" | "unsafe_ai_config") => {
                    code.to_owned()
                }
                _ => "ai_config_unavailable".into(),
            }
        })
    })
    .await
    .map_err(|_| "ai_config_unavailable".to_owned())?
}

#[tauri::command]
pub(super) async fn pii_list_sources<R: Runtime>(
    app: tauri::AppHandle<R>,
    paths: Vec<PathBuf>,
) -> Result<pii_scrub::SourceList, String> {
    let private = private_paths(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        pii_scrub::list_sources(&paths, &private).map_err(|error| pii_scrub::access_error(&error))
    })
    .await
    .map_err(|_| "access_unavailable".to_owned())?
}

#[derive(Clone, Copy)]
enum Picker {
    Folder,
    Files,
    Output,
}

#[cfg(target_os = "macos")]
fn pick(picker: Picker) -> Result<Vec<PathBuf>, String> {
    // The script is fixed. Reject line breaks before using line-delimited paths.
    let script = match picker {
        Picker::Folder => {
            r#"try
    set choices to {choose folder with prompt "Select a source folder"}
on error number -128
    return ""
end try"#
        }
        Picker::Output => {
            r#"try
    set choices to {choose folder with prompt "Select an empty output folder"}
on error number -128
    return ""
end try"#
        }
        Picker::Files => {
            r#"try
    set choices to choose file with multiple selections allowed
on error number -128
    return ""
end try"#
        }
    };
    let paths = r#"set resultPaths to {}
repeat with itemRef in choices
    set selectedPath to POSIX path of itemRef
    if selectedPath contains linefeed or selectedPath contains return then error "Unsupported filename"
    set end of resultPaths to selectedPath
end repeat
set AppleScript's text item delimiters to linefeed
return resultPaths as text"#;
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", script, "-e", paths])
        .output()
        .map_err(|_| "Could not open picker")?;
    if !output.status.success() {
        return Err("File selection failed".into());
    }
    let result = String::from_utf8(output.stdout).map_err(|_| "Invalid selection")?;
    result
        .lines()
        .filter(|s| !s.is_empty())
        .map(|s| canonicalize_user_root(Path::new(s)).map_err(|e| pii_scrub::access_error(&e)))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn pick(_: Picker) -> Result<Vec<PathBuf>, String> {
    Err("Native picker requires macOS".into())
}

async fn selection(picker: Picker) -> Result<Vec<PathBuf>, String> {
    tauri::async_runtime::spawn_blocking(move || pick(picker))
        .await
        .map_err(|_| "Picker unavailable")?
}

#[tauri::command]
pub(super) async fn pii_pick_folder<R: Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<Option<PathBuf>, String> {
    let roots = selection(Picker::Folder).await?;
    app.state::<PiiJobs>().remember(&roots);
    Ok(roots.into_iter().next())
}

#[tauri::command]
pub(super) async fn pii_pick_output_folder<R: Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<Option<PathBuf>, String> {
    let roots = selection(Picker::Output).await?;
    app.state::<PiiJobs>().remember(&roots);
    Ok(roots.into_iter().next())
}

#[tauri::command]
pub(super) async fn pii_pick_files<R: Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<Vec<PathBuf>, String> {
    let roots = selection(Picker::Files).await?;
    app.state::<PiiJobs>().remember(&roots);
    Ok(roots)
}

#[tauri::command]
pub(super) async fn pii_scrub_preview<R: Runtime>(
    app: tauri::AppHandle<R>,
    source_roots: Vec<PathBuf>,
    exclude_files: Option<Vec<PathBuf>>,
    output_dir: PathBuf,
    policy: PiiScrubPolicy,
) -> Result<PiiScrubPreview, String> {
    let private = private_paths(&app)?;
    let job_id = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    let state = app.state::<PiiJobs>();
    {
        let mut jobs = state.0.lock().unwrap();
        if jobs.active.is_some() {
            return Err("scrub_busy".into());
        }
        jobs.preview = None;
        jobs.active = Some((job_id.clone(), cancel.clone()));
    }
    let _ = app.emit_to("main", "pii-scrub-preview-started", Started { job_id });
    let token = cancel.clone();
    let prepared = tauri::async_runtime::spawn_blocking(move || {
        pii_scrub::preview_filtered(
            &source_roots,
            &output_dir,
            policy,
            &private,
            &token,
            exclude_files.unwrap_or_default(),
        )
    })
    .await;
    let mut jobs = state.0.lock().unwrap();
    jobs.active = None;
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let prepared = prepared
        .map_err(|_| "preview_failed")?
        .map_err(|error| pii_scrub::access_error(&error))?;
    let result = prepared.preview.clone();
    jobs.preview = Some(prepared);
    Ok(result)
}

#[derive(Clone, serde::Serialize)]
pub(super) struct Started {
    job_id: String,
}

#[tauri::command]
pub(super) fn pii_scrub_run<R: Runtime>(
    app: tauri::AppHandle<R>,
    preview_id: String,
    policy: Option<PiiScrubPolicy>,
    ai_action_id: Option<String>,
) -> Result<Started, String> {
    let state = app.state::<PiiJobs>();
    let mut jobs = state.0.lock().unwrap();
    if jobs.active.is_some() {
        return Err("An export is already running".into());
    }
    if jobs
        .preview
        .as_ref()
        .is_none_or(|p| p.preview.preview_id != preview_id)
    {
        return Err("Refresh the preview".into());
    }
    if let Some(policy) = policy {
        jobs.preview.as_ref().unwrap().check_policy(&policy)?;
    }
    let home = registry_home(&app)?;
    let (job_id, agent) = if let Some(id) = ai_action_id {
        let name = app
            .try_state::<super::AiControlState>()
            .and_then(|state| state.scrub_agent(&id))
            .ok_or("action_expired")?;
        (id, Some(name))
    } else {
        (uuid::Uuid::new_v4().to_string(), None)
    };
    let prepared = jobs.preview.take().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    jobs.active = Some((job_id.clone(), cancel.clone()));
    drop(jobs);
    let worker = Worker {
        app: app.clone(),
        progress: pii_scrub::ScrubProgress {
            job_id: job_id.clone(),
            phase: "failed",
            files_done: 0,
            files_total: prepared.preview.files_scanned,
            replacements_done: 0,
        },
        receipt: Some(prepared.panic_receipt()),
    };
    tauri::async_runtime::spawn_blocking(move || {
        worker.execute(|worker| {
            let preview = &prepared.preview;
            let roots = preview.resolved_source_roots.clone();
            let output = PathBuf::from(&preview.resolved_output_dir);
            let receipt = prepared.run_catalogued(
                &home,
                worker.progress.job_id.clone(),
                agent.as_deref(),
                &cancel,
                &mut |progress| {
                    worker.progress = progress.clone();
                    if !matches!(progress.phase, "done" | "failed" | "cancelled") {
                        let _ = worker.app.emit_to("main", "pii-scrub-progress", progress);
                    }
                },
            );
            if receipt.status == "done" && receipt.zero_leak_readback_passed {
                let saved = registry_home(&worker.app).and_then(|home| {
                    pii_scrub::cleaned_outputs::record(
                        &home,
                        &worker.progress.job_id,
                        output,
                        roots,
                        &receipt,
                    )
                    .map_err(|_| "Cleaned outputs registry unavailable".to_owned())
                });
                if saved.is_err() {
                    eprintln!("Could not save verified export to Cleaned outputs");
                }
            }
            worker.progress.phase = match receipt.status.as_str() {
                "done" => "done",
                "cancelled" => "cancelled",
                _ => "failed",
            };
            receipt
        })
    });
    Ok(Started { job_id })
}

struct Worker<R: Runtime> {
    app: tauri::AppHandle<R>,
    progress: pii_scrub::ScrubProgress,
    receipt: Option<ScrubProvenanceReceipt>,
}

impl<R: Runtime> Worker<R> {
    fn execute(mut self, run: impl FnOnce(&mut Self) -> ScrubProvenanceReceipt) {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut self))) {
            Ok(receipt) => self.receipt = Some(receipt),
            Err(_) => self.progress.phase = "failed",
        }
    }
}

impl<R: Runtime> Drop for Worker<R> {
    fn drop(&mut self) {
        let state = self.app.state::<PiiJobs>();
        let mut jobs = state.0.lock().unwrap_or_else(|e| e.into_inner());
        jobs.active = None;
        jobs.receipt = Some((self.progress.job_id.clone(), self.receipt.take().unwrap()));
        drop(jobs);
        let _ = self
            .app
            .emit_to("main", "pii-scrub-progress", &self.progress);
    }
}

#[tauri::command]
pub(super) fn pii_scrub_cancel(jobs: tauri::State<'_, PiiJobs>, job_id: String) -> bool {
    let state = jobs.0.lock().unwrap();
    if let Some((id, cancel)) = &state.active {
        if id == &job_id {
            cancel.store(true, Ordering::Release);
            return true;
        }
    }
    false
}

#[tauri::command]
pub(super) fn pii_scrub_receipt(
    jobs: tauri::State<'_, PiiJobs>,
    job_id: String,
) -> Option<ScrubProvenanceReceipt> {
    jobs.0
        .lock()
        .unwrap()
        .receipt
        .as_ref()
        .filter(|(id, _)| id == &job_id)
        .map(|(_, receipt)| receipt.clone())
}

#[tauri::command]
pub(super) async fn library_files<R: Runtime>(
    app: tauri::AppHandle<R>,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let root = super::data_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || pii_scrub::library_files(&root, offset, limit))
        .await
        .map_err(|_| "Library unavailable")?
        .map_err(|_| "Library unavailable".into())
}

#[tauri::command]
pub(super) async fn file_preview<R: Runtime>(
    app: tauri::AppHandle<R>,
    path: Option<PathBuf>,
    file_id: Option<String>,
    sheet: Option<String>,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let root = super::data_root(&app)?;
    let private = private_paths(&app)?;
    let roots = app
        .state::<PiiJobs>()
        .0
        .lock()
        .unwrap()
        .roots
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    tauri::async_runtime::spawn_blocking(move || {
        pii_scrub::file_preview(
            &root,
            &roots,
            &private,
            path.as_deref(),
            file_id.as_deref(),
            sheet.as_deref(),
            offset,
            limit,
        )
    })
    .await
    .map_err(|_| "Preview unavailable".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaned_outputs::TestHome;
    use tauri::Listener;

    #[test]
    fn pii_scrub_worker_refuses_changed_preview_policy() {
        let app = tauri::test::mock_builder()
            .manage(PiiJobs::default())
            .build(crate::test_context())
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("test.txt");
        std::fs::write(&file, "fixture").unwrap();
        let output = root.join("output");
        let plan = pii_scrub::preview(&[file], &output, Default::default(), &[]).unwrap();
        let id = plan.preview.preview_id.clone();
        let state = app.state::<PiiJobs>();
        state.0.lock().unwrap().preview = Some(plan);
        let changed = PiiScrubPolicy {
            blocklist_terms: vec!["fixture".into()],
            ..Default::default()
        };
        let result = pii_scrub_run(app.handle().clone(), id, Some(changed), None);
        assert_eq!(
            result.err().as_deref(),
            Some("policy_changed_refresh_preview")
        );
        let jobs = state.0.lock().unwrap();
        assert!(jobs.active.is_none());
        assert!(jobs
            .preview
            .as_ref()
            .unwrap()
            .check_policy(&Default::default())
            .is_ok());
        assert!(!output.exists());
    }

    #[test]
    fn pii_scrub_worker_resolution_does_not_authorize_preview() {
        let app = tauri::test::mock_builder()
            .manage(PiiJobs::default())
            .build(crate::test_context())
            .unwrap();
        let handle = app.handle().clone();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("unselected.txt");
        std::fs::write(&file, "fixture").unwrap();
        let resolved = pii_resolve_paths(handle.clone(), vec![file.clone()], None).unwrap();
        assert_eq!(resolved.resolved, vec![file.clone()]);
        tauri::async_runtime::block_on(pii_list_sources(handle.clone(), vec![file.clone()]))
            .unwrap();
        let json = serde_json::json!({
            "selected_sources": [file],
            "output_folder": dir.path().join("output"),
            "policy": PiiScrubPolicy::default(),
        });
        tauri::async_runtime::block_on(pii_load_ai_handoff(handle.clone(), Some(json.to_string())))
            .unwrap();
        let show = || {
            tauri::async_runtime::block_on(file_preview(
                handle.clone(),
                Some(file.clone()),
                None,
                None,
                0,
                100,
            ))
            .unwrap()
        };
        assert_eq!(show()["kind"], "none");
        app.state::<PiiJobs>().remember(&resolved.resolved);
        assert_eq!(show()["text"], "fixture");
    }

    #[test]
    fn pii_scrub_worker_panic_publishes_failure_and_releases_job() {
        let home = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .manage(TestHome(home.path().to_owned()))
            .manage(PiiJobs::default())
            .build(crate::test_context())
            .unwrap();
        let handle = app.handle().clone();
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let file = root.join("test.txt");
        std::fs::write(&file, "fixture").unwrap();
        let prepare = || {
            pii_scrub::preview(
                std::slice::from_ref(&file),
                &root.join("output"),
                Default::default(),
                &[],
            )
            .unwrap()
        };
        let state = app.state::<PiiJobs>();
        let cancel = Arc::new(AtomicBool::new(false));
        state.0.lock().unwrap().active = Some(("first".into(), cancel));
        let (sender, receiver) = std::sync::mpsc::channel();
        app.listen_any("pii-scrub-progress", move |event| {
            let _ = sender.send(event.payload().to_owned());
        });
        Worker {
            app: handle.clone(),
            progress: pii_scrub::ScrubProgress {
                job_id: "first".into(),
                phase: "copying",
                files_done: 0,
                files_total: 1,
                replacements_done: 0,
            },
            receipt: Some(prepare().panic_receipt()),
        }
        .execute(|_| panic!("synthetic worker failure"));
        let event = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&event).unwrap()["phase"],
            "failed"
        );
        let mut jobs = state.0.lock().unwrap();
        assert!(jobs.active.is_none());
        assert_eq!(jobs.receipt.as_ref().unwrap().1.status, "failed");
        let plan = prepare();
        let id = plan.preview.preview_id.clone();
        jobs.preview = Some(plan);
        drop(jobs);
        let next = pii_scrub_run(handle, id, None, None).unwrap();
        for _ in 0..10 {
            let event = receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            if serde_json::from_str::<serde_json::Value>(&event).unwrap()["phase"] == "done" {
                break;
            }
        }
        let jobs = state.0.lock().unwrap();
        assert!(jobs.active.is_none());
        assert_eq!(jobs.receipt.as_ref().unwrap().0, next.job_id);
        assert_eq!(jobs.receipt.as_ref().unwrap().1.status, "done");
        let outputs = pii_scrub::cleaned_outputs::list(home.path()).unwrap();
        assert_eq!(outputs[0].batch.id, next.job_id);
        assert_eq!(outputs[0].batch.output_folder, root.join("output"));
        let db = pii_scrub::catalog::Catalog::open(home.path()).unwrap();
        let runs = db.runs(&Default::default()).unwrap();
        assert_eq!(runs[0]["run_id"], next.job_id);
        assert_eq!(runs[0]["status"], "completed");
        assert_eq!(runs[0]["actor"], "user");
        assert!(
            db.index_gate(home.path(), &root.join("output"))
                .unwrap()
                .unwrap()
                .verified
        );
    }
}

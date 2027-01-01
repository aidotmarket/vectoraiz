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
    preview: Option<Prepared>,
    active: Option<(String, Arc<AtomicBool>)>,
    receipt: Option<(String, ScrubProvenanceReceipt)>,
}

impl PiiJobs {
    pub(super) fn cancel_active(&self) {
        if let Some((_, cancel)) = &self.0.lock().unwrap().active {
            cancel.store(true, Ordering::Release);
        }
    }
}

fn private_paths<R: Runtime>(app: &tauri::AppHandle<R>) -> Result<Vec<PathBuf>, String> {
    let local = app
        .path()
        .app_local_data_dir()
        .map_err(|_| "Application storage unavailable")?;
    [local, super::data_root(app)?]
        .into_iter()
        .map(|path| {
            let ancestor = path
                .ancestors()
                .find(|p| p.exists())
                .ok_or("Application storage unavailable")?;
            let root =
                canonicalize_user_root(ancestor).map_err(|_| "Application storage unavailable")?;
            Ok(root.join(path.strip_prefix(ancestor).unwrap()))
        })
        .collect()
}

#[derive(serde::Serialize)]
pub(super) struct Resolved {
    resolved: Vec<PathBuf>,
    rejected: Vec<PathBuf>,
}

#[tauri::command]
pub(super) fn pii_resolve_paths<R: Runtime>(
    app: tauri::AppHandle<R>,
    paths: Vec<PathBuf>,
) -> Result<Resolved, String> {
    let private = private_paths(&app)?;
    let mut result = Resolved {
        resolved: vec![],
        rejected: vec![],
    };
    for path in paths {
        match pii_scrub::resolve_source(&path, &private) {
            Ok(valid) => result.resolved.push(valid),
            Err(_) => result.rejected.push(path),
        }
    }
    Ok(result)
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
        .map(|s| {
            canonicalize_user_root(Path::new(s)).map_err(|_| "Selected path unavailable".into())
        })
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
pub(super) async fn pii_pick_folder() -> Result<Option<PathBuf>, String> {
    Ok(selection(Picker::Folder).await?.into_iter().next())
}

#[tauri::command]
pub(super) async fn pii_pick_output_folder() -> Result<Option<PathBuf>, String> {
    Ok(selection(Picker::Output).await?.into_iter().next())
}

#[tauri::command]
pub(super) async fn pii_pick_files() -> Result<Vec<PathBuf>, String> {
    selection(Picker::Files).await
}

#[tauri::command]
pub(super) async fn pii_scrub_preview<R: Runtime>(
    app: tauri::AppHandle<R>,
    source_roots: Vec<PathBuf>,
    output_dir: PathBuf,
    policy: PiiScrubPolicy,
) -> Result<PiiScrubPreview, String> {
    let private = private_paths(&app)?;
    let prepared = tauri::async_runtime::spawn_blocking(move || {
        pii_scrub::preview(&source_roots, &output_dir, policy, &private)
    })
    .await
    .map_err(|_| "Preview failed")?
    .map_err(|_| "Check source access and choose a separate empty output folder")?;
    let result = prepared.preview.clone();
    app.state::<PiiJobs>().0.lock().unwrap().preview = Some(prepared);
    Ok(result)
}

#[derive(serde::Serialize)]
pub(super) struct Started {
    job_id: String,
}

#[tauri::command]
pub(super) fn pii_scrub_run<R: Runtime>(
    app: tauri::AppHandle<R>,
    preview_id: String,
    policy: Option<PiiScrubPolicy>,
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
        jobs.preview.as_mut().unwrap().update_policy(policy)?;
    }
    let prepared = jobs.preview.take().unwrap();
    let job_id = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    jobs.active = Some((job_id.clone(), cancel.clone()));
    drop(jobs);
    let id = job_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut terminal = None;
        let receipt = prepared.run(id.clone(), &cancel, &mut |progress| {
            if matches!(progress.phase, "done" | "failed" | "cancelled") {
                terminal = Some(progress.clone());
            } else {
                let _ = app.emit_to("main", "pii-scrub-progress", progress);
            }
        });
        let state = app.state::<PiiJobs>();
        let mut jobs = state.0.lock().unwrap();
        jobs.receipt = Some((id, receipt));
        jobs.active = None;
        drop(jobs);
        if let Some(progress) = terminal {
            let _ = app.emit_to("main", "pii-scrub-progress", progress);
        }
    });
    Ok(Started { job_id })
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

use crate::catalog::*;
use crate::cleaned_outputs::*;
use crate::{cloud, desktop_pipeline, mcp_apps, mcp_channel, mcp_tools, models, settings};
use cloud::{cloud_failure, lifecycle_failure};
use vz_core::cloud_gate::{self, Provider, SendError};
mod ai_control;
use ai_control::*;
mod pii;
pub(crate) use pii::private_paths;
use pii::*;

// The overlap smoke test must not depend on Search being slower than its UI poll.
#[cfg(feature = "smoke-test")]
static HOLD_NEXT_SEARCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "smoke-test")]
static RELEASE_SEARCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(feature = "smoke-test")]
static FAIL_NEXT_TRANSFER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "smoke-test")]
static HOLD_NEXT_TRANSFER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "smoke-test")]
static RELEASE_TRANSFER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(feature = "smoke-test")]
static HOLD_NEXT_INDEX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "smoke-test")]
static RELEASE_INDEX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

// Keep the checked Update, including its version and signature, until consent.
#[derive(Default)]
struct PendingUpdate(tokio::sync::Mutex<Option<tauri_plugin_updater::Update>>);

#[derive(Default)]
struct EstateJobs {
    current: std::sync::Mutex<Option<EstateJob>>,
    #[cfg(test)]
    review_root: Option<std::path::PathBuf>,
    #[cfg(test)]
    scan_runtime: Option<std::path::PathBuf>,
    #[cfg(test)]
    review_policy: std::sync::Mutex<Option<vz_pack::listing_policy::ListingPolicy>>,
}

struct EstateJob {
    id: uuid::Uuid,
    generation: uuid::Uuid,
    cancel: tokio_util::sync::CancellationToken,
    kind: EstateJobKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EstateJobKind {
    Inventory,
    Scan,
    Stage,
}

struct EstateScanSlot<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    id: uuid::Uuid,
}

impl<R: tauri::Runtime> Drop for EstateScanSlot<R> {
    fn drop(&mut self) {
        use tauri::Manager;
        let jobs = self.app.state::<EstateJobs>();
        let mut current = jobs
            .current
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if current.as_ref().is_some_and(|job| job.id == self.id) {
            *current = None;
        }
    }
}

#[tauri::command]
async fn update_check<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pending: tauri::State<'_, PendingUpdate>,
    startup: Option<bool>,
) -> Result<serde_json::Value, String> {
    #[cfg(all(feature = "ui-test", debug_assertions))]
    if startup.unwrap_or(false) {
        return Ok(serde_json::json!({"available": false}));
    }
    use tauri_plugin_updater::UpdaterExt;
    if startup.unwrap_or(false)
        && std::env::args().any(|arg| {
            matches!(
                arg.as_str(),
                "--smoke-test"
                    | "--pipeline-smoke-test"
                    | "--update-test"
                    | "--single-instance-test"
            )
        })
    {
        return Ok(serde_json::json!({"available": false}));
    }
    let mut stored = pending.0.lock().await;
    *stored = None;
    let update = app
        .updater_builder()
        .restart_after_install(true)
        .build()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())?;
    let result = match &update {
        Some(update) => serde_json::json!({"available": true, "version": update.version}),
        None => serde_json::json!({"available": false}),
    };
    *stored = update;
    Ok(result)
}

#[tauri::command]
async fn update_install<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pending: tauri::State<'_, PendingUpdate>,
    progress: tauri::ipc::Channel<serde_json::Value>,
) -> Result<(), serde_json::Value> {
    // Serialize checks and installs so another check cannot replace this consented version.
    let stored = pending.0.lock().await;
    let update = stored.as_ref().ok_or_else(
        || serde_json::json!({"detail": "Check for updates again", "checkAgain": true}),
    )?;
    let mut downloaded = 0;
    let bytes = update
        .download(
            |chunk, total| {
                downloaded += chunk;
                let _ = progress.send(serde_json::json!({
                    "stage": "downloading", "downloaded": downloaded, "total": total
                }));
            },
            || {},
        )
        .await
        .map_err(|error| {
            // Download includes signature verification and has not replaced anything.
            serde_json::json!({"detail": error.to_string(), "currentVersionUnchanged": true})
        })?;
    let _ = progress.send(serde_json::json!({"stage": "installing"}));
    update.install(bytes).map_err(|error| {
        // A macOS replacement may already have happened, including PreviousAppNotRestored.
        // Do not claim that the installed app is unchanged for an install-stage error.
        serde_json::json!({"detail": error.to_string(), "currentVersionUnchanged": false})
    })?;
    #[cfg(target_os = "macos")]
    app.restart();
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Ok(())
    }
}

#[tauri::command]
fn self_test<R: tauri::Runtime>(
    _app: tauri::AppHandle<R>,
    checkpoint: Option<String>,
) -> vz_core::SelfTestResult {
    #[cfg(not(feature = "smoke-test"))]
    let _ = checkpoint;
    let result = vz_core::self_test();
    #[cfg(feature = "smoke-test")]
    if smoke_test_requested() {
        if let Some(checkpoint) = checkpoint {
            if let Some(probe) = checkpoint.strip_prefix("listing-probe:") {
                if let Some(report) = std::env::var_os("VZ_INSTALLED_SELF_TEST_REPORT") {
                    let path = std::path::PathBuf::from(report).with_extension("listing.json");
                    std::fs::write(path, probe).expect("installed desktop listing probe");
                }
            }
            if let Some(control) = std::env::var_os("VZ_A9_CONTROL_DIR") {
                let control = std::path::PathBuf::from(control);
                if let Some(id) = checkpoint.strip_prefix("m3-a9-ready:") {
                    std::fs::write(
                        control.join("ready.json"),
                        serde_json::json!({"pid":std::process::id(),"client":id}).to_string(),
                    )
                    .expect("A9 ready");
                    tauri::async_runtime::spawn(crate::a9_test_hook::pre_capture_control(
                        control.clone(),
                    ));
                }
                if checkpoint == "m3-a9-negative" {
                    let destination =
                        std::fs::read_to_string(control.join("target")).expect("A9 target");
                    tauri::async_runtime::spawn(async move {
                        use tokio::io::AsyncWriteExt;
                        let mut stream = tokio::net::TcpStream::connect(destination.trim())
                            .await
                            .expect("A9 negative connection");
                        stream
                            .write_all(b"M3 asynchronous negative control")
                            .await
                            .expect("A9 negative send");
                        drop(stream);
                        std::fs::write(control.join("negative.done"), b"done")
                            .expect("A9 negative marker");
                    });
                    return result;
                }
                if checkpoint == "m3-a9-removed" {
                    std::fs::write(control.join("removed"), b"removed").expect("A9 removed marker");
                }
                if checkpoint == "m3-a9-poll" {
                    return vz_core::SelfTestResult {
                        status: if control.join("done").exists() {
                            "A9_DONE"
                        } else if control.join("granted.done").exists() {
                            "A9_REMOVE"
                        } else if control.join("capture.started").exists() {
                            "A9_CAPTURE"
                        } else {
                            "A9_WAIT"
                        },
                        ..result
                    };
                }
            }
            println!("VECTORAIZ_SMOKE_STAGE: {checkpoint}");
            if checkpoint == "hold-next-search" {
                HOLD_NEXT_SEARCH.store(true, std::sync::atomic::Ordering::SeqCst);
            } else if checkpoint == "release-search" {
                RELEASE_SEARCH.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if checkpoint == "hold-next-index" {
                HOLD_NEXT_INDEX.store(true, std::sync::atomic::Ordering::SeqCst);
            } else if checkpoint == "release-index" {
                RELEASE_INDEX.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if checkpoint == "fail-next-transfer" {
                FAIL_NEXT_TRANSFER.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if checkpoint == "hold-next-transfer" {
                HOLD_NEXT_TRANSFER.store(true, std::sync::atomic::Ordering::SeqCst);
            } else if checkpoint == "release-transfer" {
                RELEASE_TRANSFER.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if matches!(checkpoint.as_str(), "guard-before" | "guard-after") {
                static BEFORE: std::sync::Mutex<Option<serde_json::Value>> =
                    std::sync::Mutex::new(None);
                let root = vz_core::active_index::resolve(&data_root(&_app).expect("data path"));
                let snapshot = models::index_snapshot(&root).expect("seeded index snapshot");
                let mut before = BEFORE.lock().unwrap();
                if checkpoint == "guard-before" {
                    *before = Some(snapshot);
                } else {
                    assert_eq!(
                        *before,
                        Some(snapshot),
                        "Invalid Folder changed document rows or generation files"
                    );
                }
            }
            if checkpoint.starts_with("ERROR:") {
                _app.exit(1);
            }
            return result;
        }
        assert_eq!(result.status, "OK");
        if let Some(report) = std::env::var_os("VZ_INSTALLED_SELF_TEST_REPORT") {
            use tauri::Manager;
            let resources = _app.path().resource_dir().expect("installed resources");
            assert!(resources.join("THIRD_PARTY_NOTICES").is_file());
            assert!(resources.join("models.json").is_file());
            assert!(resources.join("providers.json").is_file());
            assert!(resources.join("assets/pdfium").is_dir());
            assert!(!resources.join("assets/bge-small-f16.gguf").exists());
            assert!(!resources
                .join("assets/qwen2.5-0.5b-instruct-q4_k_m.gguf")
                .exists());
            assert!(vz_core::worker::executable()
                .expect("worker path")
                .is_file());
            let data = data_root(&_app).expect("data directory");
            std::fs::create_dir_all(&data).expect("create persistent data folder");
            std::fs::write(
                data.join("install-self-test.json"),
                serde_json::to_vec(&result).unwrap(),
            )
            .unwrap();
            let mut installed_result = serde_json::to_value(&result).unwrap();
            installed_result["version"] =
                serde_json::json!(_app.package_info().version.to_string());
            std::fs::write(report, serde_json::to_vec(&installed_result).unwrap())
                .expect("installed self-test report");
        }
        println!("VECTORAIZ_SMOKE_TEST_OK");
        if std::env::args().any(|arg| arg == "--pipeline-smoke-test") {
            println!("VECTORAIZ_PIPELINE_SMOKE_TEST_OK");
        }
        // Let the IPC response render before closing the smoke-test process.
        let app = _app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            app.exit(0);
        });
    }
    result
}

fn configure<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    #[cfg(all(feature = "ui-test", debug_assertions))]
    let builder = builder.plugin(tauri_plugin_wdio_webdriver::init()).plugin(
        tauri::plugin::Builder::<R>::new("ui-test-observer")
            .js_init_script(include_str!("../ui-test/observe.js").to_string())
            .build(),
    );
    let builder = builder
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            use tauri::Manager;
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let mut focus_request_accepted = window.set_focus().is_ok();
                // Restoration is asynchronous on macOS. Tao skips set_focus
                // while still minimized, so retry after the restore animation.
                std::thread::spawn(move || {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    loop {
                        let minimized = window.is_minimized().unwrap_or(true);
                        let focused = window.is_focused().unwrap_or(false);
                        #[cfg(feature = "smoke-test")]
                        let native_focus = serde_json::Value::Null;
                        let visible = window.is_visible().unwrap_or(false);
                        if (!minimized && visible && focused && focus_request_accepted)
                            || std::time::Instant::now() >= deadline
                        {
                            #[cfg(feature = "smoke-test")]
                            if std::env::args().any(|a| a == "--single-instance-test") {
                                let report = serde_json::json!({"pid": std::process::id(), "minimized": minimized, "visible": visible, "focused": focused, "focus_requested": true, "focus_request_accepted": focus_request_accepted, "native_focus": native_focus});
                                std::fs::write(std::env::var_os("VZ_SINGLE_INSTANCE_REPORT").expect("test report"), report.to_string()).expect("write focus report");
                            }
                            break;
                        }
                        if !minimized {
                            focus_request_accepted |= window.set_focus().is_ok();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                });
            }
        }))
        .manage(models::Operations::default())
        .manage(cloud::Cloud::default())
        .plugin(tauri_plugin_opener::init())
        .manage(mcp_apps::Apps::default())
        .manage(PendingUpdate::default())
        .manage(EstateJobs::default())
        .manage(AiControlState::default())
        .manage(PiiJobs::default())
        .manage(Sweeps::default())
        .on_window_event(|window, event| {
            use tauri::Manager;
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                let roots = paths.iter().filter_map(|path| {
                    vz_core::estate_inventory::canonicalize_user_root(path).ok()
                }).collect::<Vec<_>>();
                window.state::<PiiJobs>().remember(&roots);
            }
        })
        .plugin(tauri_plugin_updater::Builder::new().build());
    #[cfg(feature = "smoke-test")]
    let builder = builder.on_page_load(|webview, payload| {
        if payload.event() == tauri::webview::PageLoadEvent::Finished
            && std::env::args().any(|a| a == "--single-instance-test") {
            let window = webview.window();
            if std::env::var_os("VZ_SINGLE_INSTANCE_MINIMIZE").is_some() { window.minimize().expect("minimize test window"); }
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                std::fs::write(std::env::var_os("VZ_SINGLE_INSTANCE_READY").expect("test ready path"),
                    serde_json::json!({"pid":std::process::id(),"minimized":window.is_minimized().expect("minimized state")}).to_string()).expect("ready report");
            });
        }
        if smoke_test_requested() && payload.event() == tauri::webview::PageLoadEvent::Finished {
            if std::env::args().any(|arg|arg == "--pipeline-smoke-test") {
                let fixture = std::env::var("VZ_PIPELINE_FIXTURE").unwrap_or_else(|_| {
                    std::env::current_dir().expect("cwd").join("spike/fixtures/documents").to_string_lossy().into_owned()
                });
                let config = serde_json::json!({"fixture": fixture, "acquisition": std::env::var_os("VZ_ACQUISITION_SMOKE").is_some(), "a9":std::env::var_os("VZ_A9_CONTROL_DIR").is_some(), "migration": std::env::var("VZ_MIGRATION_SMOKE").ok(), "importFolder": std::env::var("VZ_SMOKE_IMPORT_FOLDER").ok()});
                webview.eval(format!("window.__VZ_SMOKE__ = {config};\n{}", include_str!("../../../scripts/pipeline-smoke.js"))).expect("pipeline smoke clicks");
            } else { webview.eval(
                include_str!("../../../scripts/self-test-smoke.js")
            ).expect("start smoke-test button click"); }
        }
    });
    let regular: fn(tauri::ipc::Invoke<R>) -> bool = tauri::generate_handler![
        open_product_page,
        third_party_notices,
        self_test,
        pipeline_index,
        pipeline_search,
        pipeline_ask,
        cloud_status,
        listing_status,
        listing_review,
        listing_sources,
        listing_rebuild,
        listing_invalidate,
        estate_inventory_start,
        estate_inventory_page,
        estate_inventory_cancel,
        pii_pick_folder,
        pii_pick_files,
        pii_pick_output_folder,
        pii_resolve_paths,
        pii_list_sources,
        ai_control_start,
        ai_control_status,
        ai_control_respond,
        ai_control_disconnect,
        ai_control_sync_state,
        ai_control_action_result,
        pii_prepare_ai_handoff,
        pii_load_ai_handoff,
        pii_scrub_preview,
        pii_scrub_run,
        pii_scrub_cancel,
        pii_scrub_receipt,
        library_files,
        file_preview,
        catalog_runs,
        catalog_files,
        catalog_file_history,
        catalog_add_note,
        catalog_set_tag,
        catalog_sweep,
        catalog_verify_folder,
        cleaned_outputs_list,
        cleaned_outputs_remove,
        clean_file_preview,
        reveal_in_finder,
        estate_scan_start,
        estate_scan_page,
        estate_scan_cancel,
        estate_authority_scope,
        estate_review_authority,
        estate_withdraw_authority,
        estate_stage_review,
        estate_stage_cancel,
        estate_review_preview,
        estate_review_accept,
        estate_review_load,
        estate_review_invalidate,
        estate_transfer,
        app_status,
        app_disclosure,
        app_connect_claude,
        app_connect_other,
        app_confirm,
        app_test_connection,
        app_disconnect,
        app_path_set,
        app_access_retry,
        app_show_extension,
        api_key_disclosure,
        api_key_confirm,
        api_key_set,
        api_key_stop,
        api_key_cleanup_retry,
        answer_path_set,
        update_check,
        update_install,
        models_status,
        models_download,
        models_cancel,
        models_import,
        answer_add,
        answer_switch,
        answer_turn_off,
        delete_unused_model
    ];
    let handoff: fn(tauri::ipc::Invoke<R>) -> bool = tauri::generate_handler![get_listing_handoff];
    builder.invoke_handler(move |invoke| {
        if invoke.message.command() != vz_mcp::protocol::LISTING_HANDOFF {
            return regular(invoke);
        }
        if !mcp_tools::listing_handoff_visible(
            vz_pack::listing_policy::process_preview_enabled(),
            invoke.message.webview().window().label(),
        ) {
            return false;
        }
        handoff(invoke)
    })
}

#[cfg(feature = "smoke-test")]
fn smoke_test_requested() -> bool {
    std::env::args().any(|arg| arg == "--smoke-test" || arg == "--pipeline-smoke-test")
}

#[cfg(not(test))]
pub(crate) fn run() {
    let _ = vz_core::credentials::init();
    let mut context = tauri::generate_context!();
    mcp_tools::allow_listing_handoff(
        &mut context,
        vz_pack::listing_policy::process_preview_enabled(),
    );
    #[cfg(all(feature = "ui-test", debug_assertions))]
    let context = {
        let mut context = context;
        context
            .runtime_authority_mut()
            .add_capability(include_str!("../ui-test/capability.json"))
            .expect("UI test capability");
        context
    };
    #[cfg(feature = "smoke-test")]
    let mut context = context;
    #[cfg(feature = "smoke-test")]
    if smoke_test_requested() {
        // Hosted/occluded WebViews must keep driving the real controls. Keep
        // this test-only setting out of normal desktop battery behavior.
        for window in &mut context.config_mut().app.windows {
            window.background_throttling =
                Some(tauri::utils::config::BackgroundThrottlingPolicy::Disabled);
        }
    }
    configure(tauri::Builder::default().setup(|app| {
        if registry_home(app.handle())
            .ok()
            .and_then(|home| vz_pack::pii_scrub::catalog::Catalog::open(&home).ok())
            .and_then(|db| db.recover().ok())
            .is_none()
        {
            eprintln!("Catalog recovery unavailable");
        }
        vz_pack::listing_policy::system().refresh();
        if let Ok(data) = data_root(app.handle()) {
            if data.is_dir() {
                if let Ok(_fence) = vz_core::active_index::selection_fence(&data, true) {
                    if let Err(error) = vz_core::active_index::cleanup_start(&data) {
                        eprintln!("Index cleanup deferred: {error:#}");
                    }
                }
            }
        }
        #[cfg(feature = "smoke-test")]
        if std::env::args().any(|arg| arg == "--update-test") {
            use tauri_plugin_updater::UpdaterExt;
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let result = async {
                    let update = handle
                        .updater_builder()
                        .restart_after_install(false)
                        .build()?
                        .check()
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("No update available"))?;
                    let expected = std::env::var("VZ_UPDATE_TO_VERSION")?;
                    anyhow::ensure!(update.version == expected, "Unexpected update version");
                    update.download_and_install(|_, _| {}, || {}).await?;
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Err(error) = result {
                    eprintln!("Update test failed: {error:#}");
                    handle.exit(1);
                } else {
                    handle.exit(0);
                }
            });
        }
        #[cfg(not(feature = "smoke-test"))]
        let _ = app;
        Ok(())
    }))
    .build(context)
    .expect("failed to build vectorAIz")
    .run(|app, event| {
        if matches!(
            event,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) {
            if let Ok(dir) = model_dir(app) {
                let _ = cloud::revoke(&dir, false);
            }
            use tauri::Manager;
            app.state::<models::Operations>().cancel();
            app.state::<models::Operations>().cancel_transfer();
            app.state::<mcp_apps::Apps>().channel.stop.cancel();
            app.state::<AiControlState>().stop();
            app.state::<Sweeps>().replace(None);
            app.state::<PiiJobs>().cancel_active();
            if let Some(job) = app.state::<EstateJobs>().current.lock().unwrap().as_ref() {
                job.cancel.cancel();
            }
            #[cfg(unix)]
            if matches!(event, tauri::RunEvent::Exit) {
                if let Ok(path) = vz_mcp::channel::path() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    });
}

fn installed_assets<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    let assets = model_dir(app)?;
    let resources = app.path().resource_dir().map_err(|e| e.to_string())?;
    let relative = "pdfium/lib/libpdfium.dylib";
    let library = assets.join(relative);
    crate::bundled_library::refresh(&resources.join("assets").join(relative), &library)
        .map_err(|e| e.to_string())?;
    Ok(assets)
}

fn pipeline_paths<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf), String> {
    let state = vz_core::active_index::resolve(&data_root(app)?);
    let (assets, selected) = pipeline_assets(app)?;
    Ok((state, assets, selected))
}

fn pipeline_assets<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    use tauri::Manager;
    let resources = app.path().resource_dir().map_err(|e| e.to_string())?;
    let selected = model_dir(app)?.join("models.selected.json");
    std::fs::create_dir_all(model_dir(app)?).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(&selected_model_pins(app)?).map_err(|e| e.to_string())?;
    if std::fs::read(&selected).ok().as_deref() != Some(bytes.as_slice()) {
        std::fs::write(&selected, bytes).map_err(|e| e.to_string())?;
    }
    if resources.join("models.json").is_file() {
        return Ok((installed_assets(app)?, selected));
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let assets = model_dir(app)?;
    let relative = "pdfium/lib/libpdfium.dylib";
    crate::bundled_library::refresh(&cwd.join(".assets").join(relative), &assets.join(relative))
        .map_err(|e| e.to_string())?;
    Ok((assets, selected))
}

fn pipeline_cpu_requested() -> bool {
    std::env::args().any(|arg| arg == "--cpu")
}

fn start_mcp<R: tauri::Runtime>(app: &tauri::AppHandle<R>, dir: &std::path::Path) {
    use tauri::Manager;
    let apps = app.state::<mcp_apps::Apps>();
    let handle = app.clone();
    *apps.activity.lock().unwrap() = Some(Box::new(move || {
        use tauri::Emitter;
        let _ = handle.emit("mcp-activity", ());
    }));
    let channel = apps.channel.clone();
    if !channel.try_start() {
        return;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn(mcp_channel::listen(
        channel,
        dir.to_owned(),
        move |request, cancel| {
            let handle = handle.clone();
            async move { mcp_call(handle, request, cancel).await }
        },
    ));
}
async fn mcp_call<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    request: mcp_channel::Request,
    cancel: tokio_util::sync::CancellationToken,
) -> serde_json::Value {
    use tauri::Manager;
    if request.v == 1 && request.tool == vz_mcp::protocol::LISTING_HANDOFF_AVAILABILITY {
        // Same-user discovery exposes only availability. It does not access a
        // library or return a successful tool result to the channel.
        return serde_json::json!({"listing_handoff_available":
            vz_pack::listing_policy::system().require_preview().is_ok()
        });
    }
    let dir = match model_dir(&app) {
        Ok(d) => d,
        Err(_) => return mcp_channel::refusal(cloud_gate::GateError::Revoked),
    };
    if request.tool == vz_mcp::protocol::LISTING_HANDOFF {
        let apps = app.state::<mcp_apps::Apps>();
        return mcp_tools::call_listing(
            &dir,
            &apps,
            request,
            cancel,
            vz_pack::listing_policy::process_preview_enabled(),
            || vz_pack::listing_policy::system().require_preview(),
            |arguments, cancel| {
                listing_handoff(app.clone(), arguments.current, arguments.request, cancel)
            },
        )
        .await;
    }
    let root = match data_root(&app) {
        Ok(r) => vz_core::active_index::resolve(&r),
        Err(_) => return mcp_channel::refusal(cloud_gate::GateError::Revoked),
    };
    let operations = app.state::<models::Operations>();
    let apps = app.state::<mcp_apps::Apps>();
    let handle = app.clone();
    mcp_tools::call(
        &dir,
        &root,
        &operations,
        &apps,
        request,
        cancel,
        move |cache, request| {
            let (root, assets, pins) = pipeline_paths(&handle)?;
            mcp_tools::execute(
                cache,
                &root,
                &assets,
                &pins,
                pipeline_cpu_requested(),
                &request.tool,
                &request.args,
            )
            .map_err(|e| e.to_string())
        },
    )
    .await
}

#[tauri::command]
fn app_status<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
) -> Result<serde_json::Value, String> {
    apps.status(&model_dir(&app)?)
}
#[tauri::command]
fn app_disclosure(app: String, name: Option<String>) -> serde_json::Value {
    mcp_apps::disclosure(&app, name.as_deref().unwrap_or("Your app"))
}
#[tauri::command]
async fn app_connect_claude<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
    disclosure_version: String,
) -> Result<serde_json::Value, String> {
    let mut result = apps
        .connect(
            &model_dir(&app)?,
            "claude_desktop",
            "Claude Desktop",
            &disclosure_version,
        )
        .await?;
    use tauri_plugin_opener::OpenerExt;
    let opened = mcp_apps::open_extension(
        &result,
        |path| {
            app.opener()
                .open_path(path, None::<&str>)
                .map_err(|e| e.to_string())
        },
        |path| reveal_extension(&app, std::path::Path::new(path)),
    );
    result["opened"] = serde_json::json!(opened);
    Ok(result)
}
#[tauri::command]
async fn app_connect_other<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
    name: String,
    disclosure_version: String,
) -> Result<serde_json::Value, String> {
    apps.connect(&model_dir(&app)?, "other", &name, &disclosure_version)
        .await
}
#[tauri::command]
async fn app_confirm<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
    client_id: String,
    disclosure_version: String,
) -> Result<(), String> {
    apps.confirm(&model_dir(&app)?, &client_id, &disclosure_version)
        .await
}
#[tauri::command]
async fn app_disconnect<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
    client_id: String,
) -> Result<serde_json::Value, String> {
    apps.disconnect(&model_dir(&app)?, &client_id).await
}
#[tauri::command]
async fn app_path_set<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    apps.path_set(&model_dir(&app)?, enabled).await
}
#[tauri::command]
async fn app_access_retry<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
) -> Result<serde_json::Value, String> {
    apps.retry(&model_dir(&app)?).await
}
#[tauri::command]
async fn app_test_connection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    apps: tauri::State<'_, mcp_apps::Apps>,
    client_id: String,
) -> Result<serde_json::Value, String> {
    apps.test_connection(&model_dir(&app)?, &client_id).await
}
fn reveal_extension<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    path: &std::path::Path,
) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|e| e.to_string())
}
// Fixed destinations only: no webview navigation or caller-supplied URL/path.
#[tauri::command]
fn open_product_page<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url("https://ai.market/vectoraiz", None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn third_party_notices<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<String, String> {
    use tauri::Manager;
    let path = app
        .path()
        .resource_dir()
        .map_err(|e| e.to_string())?
        .join("THIRD_PARTY_NOTICES");
    crate::notices::read(&path)
}

#[tauri::command]
fn app_show_extension<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<(), String> {
    reveal_extension(&app, &mcp_apps::bundle_path(&model_dir(&app)?))
}

#[tauri::command]
async fn pipeline_index<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    folder: String,
    include_files: Option<Vec<std::path::PathBuf>>,
    exclude_files: Option<Vec<std::path::PathBuf>>,
    progress: tauri::ipc::Channel<vz_core::index::Progress>,
) -> Result<serde_json::Value, tauri::ipc::InvokeError> {
    let _timer = vz_core::engine::PhaseTimer::new("pipeline_index_total");
    let desktop_pipeline::IndexOperation {
        cache: guard,
        cancel: _cancel,
        control: scan_control,
    } = desktop_pipeline::begin_index(&operations, &folder)?;
    #[cfg(feature = "smoke-test")]
    let hold =
        smoke_test_requested() && HOLD_NEXT_INDEX.swap(false, std::sync::atomic::Ordering::SeqCst);
    #[cfg(feature = "smoke-test")]
    if hold {
        RELEASE_INDEX.store(false, std::sync::atomic::Ordering::SeqCst);
        tauri::Manager::get_webview_window(&app, "main")
            .expect("main window")
            .eval("window.__VZ_SMOKE__.indexLocked = true")
            .map_err(|e| e.to_string())?;
    }
    let data = data_root(&app)?;
    let (_, assets, pins) = pipeline_paths(&app)?;
    let home = registry_home(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut cache = guard;
        #[cfg(feature = "smoke-test")]
        if hold {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !RELEASE_INDEX.load(std::sync::atomic::Ordering::SeqCst) && !*_cancel.borrow() {
                if std::time::Instant::now() >= deadline {
                    return Err("Smoke index release timed out".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        let verified = desktop_pipeline::catalog_gate(&home, std::path::Path::new(&folder))?;
        let run = || -> anyhow::Result<serde_json::Value> {
            let engines = cache.get_or_load(false, || {
                vz_core::engine::Engines::load_embedding(&assets, &pins, pipeline_cpu_requested())
                    .map_err(desktop_pipeline::model_load_error)
            })?;
            #[cfg(feature = "smoke-test")]
            record_loaded_models(&assets, &pins, engines.chat_loaded())?;
            let result =
                tokio::runtime::Runtime::new()?.block_on(desktop_pipeline::index_command(
                    &data,
                    std::path::Path::new(&folder),
                    engines,
                    &assets,
                    |value| {
                        let _ = progress.send(desktop_pipeline::display_progress(value));
                    },
                    &scan_control,
                    include_files,
                    exclude_files.unwrap_or_default(),
                    verified,
                ))?;
            Ok(serde_json::to_value(result)?)
        };
        run().map_err(|error| -> tauri::ipc::InvokeError {
            match error.downcast::<vz_core::active_index::IncompleteScan>() {
                Ok(report) => report.into(),
                Err(error) => desktop_pipeline::reindex_error(error).into(),
            }
        })
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn pipeline_search<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    query: String,
    expected_indexed_folder: Option<String>,
) -> Result<serde_json::Value, String> {
    let _timer = vz_core::engine::PhaseTimer::new("pipeline_search_total");
    let guard = operations.acquire()?;
    let data = data_root(&app)?;
    if expected_indexed_folder.is_none() {
        desktop_pipeline::require_index(&vz_core::active_index::resolve(&data))?;
    }
    #[cfg(feature = "smoke-test")]
    let hold =
        smoke_test_requested() && HOLD_NEXT_SEARCH.swap(false, std::sync::atomic::Ordering::SeqCst);
    #[cfg(feature = "smoke-test")]
    if hold {
        RELEASE_SEARCH.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    #[cfg(feature = "smoke-test")]
    if smoke_test_requested() {
        tauri::Manager::get_webview_window(&app, "main")
            .expect("main window")
            .eval("window.__VZ_SMOKE__.searchLocked = true")
            .map_err(|e| e.to_string())?;
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let mut cache = guard;
        let verified = expected_indexed_folder
            .as_deref()
            .map(|expected| {
                registry_home(&app)
                    .map(|home| (home, expected))
                    .map_err(|_| "unverified_index")
            })
            .transpose()?;
        pipeline_search_blocking(&data, &query, verified, || {
            let (assets, pins) = pipeline_assets(&app).map_err(anyhow::Error::msg)?;
            #[cfg(feature = "smoke-test")]
            if hold {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !RELEASE_SEARCH.load(std::sync::atomic::Ordering::SeqCst) {
                    if std::time::Instant::now() >= deadline {
                        anyhow::bail!("Smoke Search release timed out");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            let engines = cache.get_or_load(false, || {
                vz_core::engine::Engines::load_embedding(&assets, &pins, pipeline_cpu_requested())
            })?;
            #[cfg(feature = "smoke-test")]
            record_loaded_models(&assets, &pins, engines.chat_loaded())?;
            Ok(engines)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn pipeline_search_blocking<'a>(
    data: &std::path::Path,
    query: &str,
    verified: Option<(std::path::PathBuf, &str)>,
    load: impl FnOnce() -> anyhow::Result<&'a vz_core::engine::Engines>,
) -> Result<serde_json::Value, String> {
    use vz_core::{active_index, storage::State};
    let _fence = verified
        .as_ref()
        .map(|_| active_index::existing_selection_fence(data).map_err(|_| "unverified_index"))
        .transpose()?;
    let root = active_index::resolve(data);
    if let Some((home, expected)) = &verified {
        if active_index::needs_pointer_repair(data)
            || ai_control::validate_verified_index_at_root(home, &root, Some(expected)).is_none()
        {
            return Err("unverified_index".into());
        }
    }
    let run = || -> anyhow::Result<serde_json::Value> {
        let engines = load()?;
        let (state, _) = if let Some((home, expected)) = &verified {
            let opened = State::open_index_at_root(&root, &engines.recipe)
                .map_err(|_| anyhow::anyhow!("unverified_index"))?;
            ai_control::validate_verified_index_at_root(home, &opened.0.root, Some(expected))
                .ok_or_else(|| anyhow::anyhow!("unverified_index"))?;
            opened
        } else {
            State::open_index(&root, &engines.recipe)?
        };
        let report = tokio::runtime::Runtime::new()?.block_on(state.search_with_availability(
            query,
            &engines.vector(query, true)?,
            5,
        ))?;
        let hits: Vec<_> = report.hits.into_iter().map(|hit| serde_json::json!({
                "file_name": report.paths.get(&hit.chunk.doc_id).and_then(|path| path.rsplit(['/', '\\']).next()),
                "chunk":{"chunk_id":hit.chunk.chunk_id,"doc_id":hit.chunk.doc_id,"text":hit.chunk.text,"page":hit.chunk.page},"score":hit.score
            })).collect();
        let unavailable: Vec<_> = report
            .unavailable
            .iter()
            .map(|item| {
                item.path
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&item.generation)
            })
            .collect();
        Ok(serde_json::json!({
            "hits": hits,
            "unavailable": unavailable,
            "lexical_degraded": !report.lexical_degraded.is_empty(),
        }))
    };
    run().map_err(|e| format!("{e:#}"))
}
#[tauri::command]
async fn pipeline_ask<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    question: String,
    tokens: tauri::ipc::Channel<String>,
) -> Result<serde_json::Value, String> {
    let _timer = vz_core::engine::PhaseTimer::new("pipeline_ask_total");
    let settings = manifest_selection(&app)?.1;
    if question.chars().count() > 2000 {
        return Ok(cloud_failure(
            SendError::QuestionTooLong,
            Provider::Anthropic,
        ));
    }
    if settings.default_path() == Some("api_key") {
        return pipeline_ask_cloud(&app, &operations, &question, tokens).await;
    }
    if settings.default_path().is_none() {
        return Ok(serde_json::json!({"kind":"no_answer","answered_by":null}));
    }
    let guard = operations.acquire()?;
    #[cfg(feature = "smoke-test")]
    if smoke_test_requested() {
        tauri::Manager::get_webview_window(&app, "main")
            .expect("main window")
            .eval("window.__VZ_SMOKE__.askLocked = true")
            .map_err(|e| e.to_string())?;
    }
    let (manifest, settings) = manifest_selection(&app)?;
    let answers = manifest.answers().map_err(|e| e.to_string())?;
    let Some(pin) = answers
        .iter()
        .find(|pin| Some(pin.sha256.as_str()) == settings.selected())
    else {
        return Ok(serde_json::json!({"kind":"no_answer","answered_by":null}));
    };
    match answer_state(&app, &operations, pin).as_str() {
        "checking" => return Ok(serde_json::json!({"kind":"checking","answered_by":null})),
        "ready" => {}
        state => return Ok(serde_json::json!({"kind":"failed","state":state,"answered_by":null})),
    }

    desktop_pipeline::require_index(&vz_core::active_index::resolve(&data_root(&app)?))?;
    let (root, assets, pins) = pipeline_paths(&app)?;
    tauri::async_runtime::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let mut cache = guard;
        let mut run = || -> anyhow::Result<serde_json::Value> {
            let engines = cache.get_or_load(true, || {
                vz_core::engine::Engines::load_embedding(&assets, &pins, pipeline_cpu_requested())
            })?;
            #[cfg(feature = "smoke-test")]
            record_loaded_models(&assets, &pins, engines.chat_loaded())?;
            let (state, _) = vz_core::storage::State::open_index(&root, &engines.recipe)?;
            let hits = tokio::runtime::Runtime::new()?.block_on(state.search(
                &question,
                &engines.vector(&question, true)?,
                3,
            ))?;
            let answer = vz_core::index::ask(engines, &question, &hits, |token| {
                let _ = tokens.send(token.to_owned());
            })?;
            let names = desktop_pipeline::file_names(&state);
            let mut value = serde_json::to_value(answer)?;
            value["kind"] = serde_json::json!("answer");
            value["answered_by"] = serde_json::json!("local");
            if let Some(citations) = value["citations"].as_array_mut() {
                for citation in citations {
                    citation["file_name"] = citation["doc_id"]
                        .as_str()
                        .and_then(|id| names.get(id))
                        .map_or(serde_json::Value::Null, |name| serde_json::json!(name));
                }
            }
            Ok(value)
        };
        run().map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn data_root<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<std::path::PathBuf, String> {
    #[cfg(all(feature = "ui-test", debug_assertions))]
    {
        let _ = app;
        let root = std::path::PathBuf::from(
            std::env::var_os("VZ_UI_TEST_DATA_ROOT").ok_or("UI test data root is required")?,
        );
        if !root.is_absolute() {
            return Err("UI test data root must be absolute".into());
        }
        Ok(root)
    }
    #[cfg(not(all(feature = "ui-test", debug_assertions)))]
    {
        use tauri::Manager;
        #[cfg(feature = "smoke-test")]
        if smoke_test_requested() || std::env::args().any(|a| a == "--single-instance-test") {
            if let Some(root) = std::env::var_os("VZ_SMOKE_DATA_ROOT") {
                let root = std::path::PathBuf::from(root);
                if !root.is_absolute() {
                    return Err("Smoke data root must be absolute".into());
                }
                return Ok(root);
            }
        }
        Ok(app
            .path()
            .home_dir()
            .map_err(|e| e.to_string())?
            .join("vectorAIz"))
    }
}
fn model_dir<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<std::path::PathBuf, String> {
    Ok(data_root(app)?.join("models"))
}
fn model_pin_path<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    #[cfg(all(feature = "smoke-test", debug_assertions))]
    if smoke_test_requested() {
        if let Some(path) = std::env::var_os("VZ_SMOKE_MODELS") {
            let path = std::path::PathBuf::from(path);
            if !path.is_absolute() {
                return Err("Smoke model pins must be absolute".into());
            }
            return Ok(path);
        }
    }
    let resources = app.path().resource_dir().map_err(|e| e.to_string())?;
    Ok(if resources.join("models.json").is_file() {
        resources.join("models.json")
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join("spike/fixtures/models.json")
    })
}
fn manifest_selection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(models::Manifest, settings::Settings), String> {
    let manifest = models::Manifest::read(&model_pin_path(app)?).map_err(|e| format!("{e:#}"))?;
    let settings = settings::migrate(
        &model_dir(app)?,
        &manifest.embedding,
        &manifest.answers().map_err(|e| e.to_string())?,
        models::total_ram_bytes().map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("{e:#}"))?;
    Ok((manifest, settings))
}
fn selected_model_pins<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<serde_json::Value, String> {
    let (manifest, settings) = manifest_selection(app)?;
    manifest
        .selected(settings.selected())
        .map_err(|e| e.to_string())
}

fn answer_state<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    operations: &models::Operations,
    pin: &models::Pin,
) -> String {
    let Ok(dir) = model_dir(app) else {
        return "failed".into();
    };
    let path = dir.join(&pin.file);
    let Ok(stamp) = vz_core::verification::stamp(&path) else {
        return "missing".into();
    };
    if vz_core::verification::recorded(&path, &pin.sha256, pin.size) {
        return "ready".into();
    }
    let mut checks = operations.checks.lock().unwrap();
    if let Some((checked_stamp, state)) = checks.get(&pin.sha256) {
        if *checked_stamp == stamp {
            return state.clone();
        }
    }
    checks.insert(pin.sha256.clone(), (stamp.clone(), "checking".into()));
    drop(checks);
    let checks = operations.checks.clone();
    let pin = pin.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Emitter;
        let verified = models::verified(&dir, &pin);
        let mut checks = checks.lock().unwrap();
        if vz_core::verification::stamp(&path).ok().as_ref() == Some(&stamp)
            && checks
                .get(&pin.sha256)
                .is_some_and(|(current, _)| *current == stamp)
        {
            checks.insert(
                pin.sha256,
                (stamp, if verified { "ready" } else { "failed" }.into()),
            );
        }
        drop(checks);
        let _ = app.emit("models_changed", ());
    });
    "checking".into()
}

#[tauri::command]
async fn models_status<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
) -> Result<serde_json::Value, String> {
    let dir = model_dir(&app)?;
    let (manifest, settings) = manifest_selection(&app)?;
    let selected = manifest
        .selected(settings.selected())
        .map_err(|e| e.to_string())?;
    let root = vz_core::active_index::resolve(&data_root(&app)?);
    let search = manifest.embedding.clone();
    let search_dir = dir.clone();
    let verified =
        tauri::async_runtime::spawn_blocking(move || models::verified(&search_dir, &search))
            .await
            .map_err(|e| e.to_string())?;
    let answers = manifest.answers().map_err(|e| e.to_string())?;
    let active = answers
        .iter()
        .find(|pin| Some(pin.sha256.as_str()) == settings.selected());
    let answer = match active {
        Some(pin) => {
            serde_json::json!({"state":answer_state(&app, &operations, pin),"pin":pin.metadata})
        }
        None => serde_json::json!({"state":"none"}),
    };
    let files: Vec<_> = std::iter::once(&manifest.embedding)
        .chain(answers.iter())
        .map(|pin| {
            let mut value = pin.metadata.clone();
            value["verified"] = serde_json::json!(vz_core::verification::recorded(
                &dir.join(&pin.file),
                &pin.sha256,
                pin.size
            ));
            value["installed_bytes"] =
                serde_json::json!(models::regular(&dir.join(&pin.file), false)
                    .and_then(|file| Ok(file.metadata()?.len()))
                    .unwrap_or(0));
            value["partial_bytes"] = serde_json::json!(models::regular(
                &dir.join(format!("{}.partial", pin.file)),
                false
            )
            .and_then(|file| Ok(file.metadata()?.len()))
            .unwrap_or(0));
            value
        })
        .collect();
    let ram = models::total_ram_bytes().map_err(|e| e.to_string())?;
    start_mcp(&app, &dir);
    Ok(
        serde_json::json!({"ready":verified,"search":{"pin":manifest.embedding.metadata,"verified":verified},"answer":answer,
        "target":operations.target.read().unwrap().clone(),"offer":manifest.offer(ram),"ram_bytes":ram,"files":files,
        "last_indexed_folder":vz_core::active_index::last_indexed_folder(&root),
        "needs_reindex":vz_core::active_index::needs_pointer_repair(&data_root(&app)?) || models::needs_reindex(&root,&selected).map_err(|e| e.to_string())?}),
    )
}

fn transfer_target<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    operations: &models::Operations,
    pin: &models::Pin,
    state: &str,
    progress: Option<serde_json::Value>,
) {
    use tauri::Emitter;
    if operations.set_target(pin, state, progress) {
        let _ = app.emit("models_changed", ());
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_pin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    operations: &models::Operations,
    pin: &models::Pin,
    cancel: tokio::sync::watch::Receiver<bool>,
    source: Option<std::fs::File>,
    progress: &mut (impl FnMut(serde_json::Value) + Send),
    protects_in_use: bool,
) -> Result<(), String> {
    // Exercise the real downloader's connection-failure path in installed smoke.
    #[cfg(feature = "smoke-test")]
    let failed_pin = if smoke_test_requested()
        && FAIL_NEXT_TRANSFER.swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        let mut failed = pin.clone();
        failed.metadata["url"] = serde_json::json!("https://127.0.0.1:1/unreachable.gguf");
        Some(failed)
    } else {
        None
    };
    #[cfg(feature = "smoke-test")]
    let pin = failed_pin.as_ref().unwrap_or(pin);
    let result = async {
        let dir = model_dir(app)?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let settings = settings::read(&dir)?;
        if !settings.initialised() {
            settings::update(&dir, |state| {
                state.settings.select(None);
                Ok::<(), String>(())
            })?;
        }
        #[cfg(feature = "smoke-test")]
        if smoke_test_requested()
            && HOLD_NEXT_TRANSFER.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            transfer_target(app, operations, pin, "downloading", None);
            RELEASE_TRANSFER.store(false, std::sync::atomic::Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !RELEASE_TRANSFER.load(std::sync::atomic::Ordering::SeqCst) {
                if *cancel.borrow() {
                    return Err(
                        "Download paused. vectorAIz kept the partial download and can resume it."
                            .into(),
                    );
                }
                if std::time::Instant::now() >= deadline {
                    return Err("Smoke transfer release timed out".into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            // Release and Cancel can arrive in the same scheduler turn.
            if *cancel.borrow() {
                return Err(
                    "Download paused. vectorAIz kept the partial download and can resume it."
                        .into(),
                );
            }
        }
        transfer_target(app, operations, pin, "checking", None);
        let check_dir = dir.clone();
        let check_pin = pin.clone();
        let verified =
            tauri::async_runtime::spawn_blocking(move || models::verified(&check_dir, &check_pin))
                .await
                .map_err(|e| e.to_string())?;
        if !verified {
            let needed = if source.is_some() {
                pin.size.saturating_add(pin.size.div_ceil(10))
            } else {
                models::space_needed(&dir, std::slice::from_ref(pin), false)
                    .map_err(|e| e.to_string())?
            };
            if let Err(error) = models::check_space(&dir, needed) {
                transfer_target(app, operations, pin, "failed", None);
                return Err(error.to_string());
            }
            transfer_target(app, operations, pin, "downloading", None);
            let client = models::client().map_err(|e| e.to_string())?;
            let source = match source {
                Some(file) => models::Source::Import(file),
                None => models::Source::Download(&client),
            };
            let result = models::stage_verify_promote_guarded(
                &dir,
                pin,
                source,
                cancel.clone(),
                &mut |value| {
                    let state = value["stage"].as_str().unwrap_or("downloading");
                    transfer_target(app, operations, pin, state, Some(value.clone()));
                    #[cfg(feature = "smoke-test")]
                    if smoke_test_requested()
                        && (value["stage"].is_string() || value["downloaded"] == 0)
                    {
                        println!("VECTORAIZ_MODEL_TRANSFER: {value}");
                    }
                    progress(value);
                },
                if protects_in_use {
                    Some(operations.promotion_lock())
                } else {
                    None
                },
            )
            .await;
            if let Err(error) = result {
                return Err(format!("{error:#}"));
            }
        }
        transfer_target(app, operations, pin, "verified", None);
        Ok(())
    }
    .await;
    if result.is_err() {
        transfer_target(
            app,
            operations,
            pin,
            if *cancel.borrow() { "paused" } else { "failed" },
            None,
        );
    }
    result
}

#[tauri::command]
async fn models_download<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    progress: tauri::ipc::Channel<serde_json::Value>,
) -> Result<(), String> {
    use tauri::Emitter;
    let _transfer = operations.acquire_transfer()?;
    let cancel = operations.start_transfer();
    let (manifest, _) = manifest_selection(&app)?;
    acquire_pin(
        &app,
        &operations,
        &manifest.embedding,
        cancel,
        None,
        &mut |value| {
            let _ = progress.send(value);
        },
        true,
    )
    .await?;
    *operations.target.write().unwrap() = None;
    let _ = app.emit("models_changed", ());
    Ok(())
}

async fn answer_acquire<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    tier_index: usize,
    switch: bool,
) -> Result<(), String> {
    use tauri::Emitter;
    let _transfer = operations.acquire_transfer()?;
    let cancel = operations.start_transfer();
    let (manifest, settings) = manifest_selection(&app)?;
    if !manifest
        .offer(models::total_ram_bytes().map_err(|e| e.to_string())?)
        .iter()
        .any(|tier| tier["tier_index"] == tier_index)
    {
        return Err("Answer tier unavailable for this computer".into());
    }
    let pin = manifest
        .answers()
        .map_err(|e| e.to_string())?
        .get(tier_index)
        .cloned()
        .ok_or("Unknown answer tier")?;
    if !switch && settings.selected() == Some(pin.sha256.as_str()) {
        return Ok(());
    }
    acquire_pin(
        &app,
        &operations,
        &pin,
        cancel.clone(),
        None,
        &mut |_| {},
        settings.selected() == Some(pin.sha256.as_str()),
    )
    .await?;
    operations
        .activate_answer(
            cancel,
            switch,
            |cache| {
                let dir = model_dir(&app)?;
                let settings = settings::read(&dir)?;
                if switch || settings.selected().is_none() {
                    settings::update(&dir, |state| {
                        state.settings.select(Some(&pin.sha256));
                        Ok::<(), String>(())
                    })?;
                    cache
                        .set_chat(Some(pin.metadata))
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            },
            || {
                let _ = app.emit("models_changed", ());
            },
        )
        .await
}
#[tauri::command]
async fn answer_add<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    tier_index: usize,
) -> Result<(), String> {
    answer_acquire(app, operations, tier_index, false).await
}
#[tauri::command]
async fn answer_switch<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    tier_index: usize,
) -> Result<(), String> {
    answer_acquire(app, operations, tier_index, true).await
}
#[tauri::command]
async fn answer_turn_off<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
) -> Result<(), String> {
    use tauri::Emitter;
    let cache = operations.wait_inference().await;
    let dir = model_dir(&app)?;
    settings::update(&dir, |state| {
        state.settings.select(None);
        Ok::<(), String>(())
    })?;
    cache.set_chat(None).map_err(|e| e.to_string())?;
    let _ = app.emit("models_changed", ());
    Ok(())
}
#[tauri::command]
fn models_cancel<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    kind: String,
) -> Result<(), String> {
    match kind.as_str() {
        "transfer" => operations.cancel_transfer(),
        "pipeline" => {
            if !operations.request_cancel() {
                return Err("Index publication already started; wait for its result".into());
            }
        }
        "cloud" | "cloud_setup" => return cloud::cancel(&model_dir(&app)?, &kind),
        _ => return Err("Unknown operation kind".into()),
    }
    Ok(())
}
#[tauri::command]
async fn models_import<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    folder: String,
) -> Result<Vec<serde_json::Value>, String> {
    use tauri::Emitter;
    models::validate_import_folder(std::path::Path::new(&folder)).map_err(|e| e.to_string())?;
    let _transfer = operations.acquire_transfer()?;
    let cancel = operations.start_transfer();
    let (manifest, settings) = manifest_selection(&app)?;
    let mut pins = manifest.answers().map_err(|e| e.to_string())?;
    pins.insert(0, manifest.embedding.clone());
    let mut results = Vec::new();
    for pin in pins {
        if *cancel.borrow() {
            break;
        }
        let check_dir = model_dir(&app)?;
        let check_pin = pin.clone();
        if tauri::async_runtime::spawn_blocking(move || models::verified(&check_dir, &check_pin))
            .await
            .map_err(|e| e.to_string())?
        {
            results.push(serde_json::json!({"file":pin.file,"result":"already installed"}));
            continue;
        }
        let result = match models::regular(&std::path::Path::new(&folder).join(&pin.file), false) {
            Ok(file) => {
                if vz_core::verification::recorded(
                    &model_dir(&app)?.join(&pin.file),
                    &pin.sha256,
                    pin.size,
                ) {
                    Ok("already installed")
                } else {
                    acquire_pin(
                        &app,
                        &operations,
                        &pin,
                        cancel.clone(),
                        Some(file),
                        &mut |_| {},
                        pin.sha256 == manifest.embedding.sha256
                            || Some(pin.sha256.as_str()) == settings.selected(),
                    )
                    .await
                    .map(|()| "imported")
                }
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok("missing")
            }
            Err(error) => Err(format!("{error:#}")),
        };
        results.push(serde_json::json!({"file":pin.file,"result":match result {Ok(message)=>message.into(),Err(error)=>error}}));
    }
    *operations.target.write().unwrap() = None;
    let _ = app.emit("models_changed", ());
    Ok(results)
}
#[tauri::command]
async fn delete_unused_model<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    operations: tauri::State<'_, models::Operations>,
    sha256: String,
) -> Result<u64, String> {
    use tauri::Emitter;
    let _transfer = operations
        .acquire_transfer()
        .map_err(|_| "A download is running".to_owned())?;
    let mut cancel = operations.start_transfer();
    let _cache = tokio::select! { cache = operations.wait_inference() => cache, _ = cancel.changed() => return Err("Delete cancelled".into()) };
    let (manifest, settings) = manifest_selection(&app)?;
    if sha256 == manifest.embedding.sha256 {
        return Err("The search model cannot be deleted".into());
    }
    if Some(sha256.as_str()) == settings.selected() {
        return Err("Turn off or switch the answer model before deleting it".into());
    }
    let pin = manifest
        .answers()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|pin| pin.sha256 == sha256)
        .ok_or("Unknown model")?;
    let dir = model_dir(&app)?;
    let mut freed = 0;
    for path in [
        dir.join(&pin.file),
        dir.join(format!("{}.partial", pin.file)),
    ] {
        match models::regular(&path, false) {
            Ok(file) => {
                let size = file.metadata().map_err(|e| e.to_string())?.len();
                drop(file);
                std::fs::remove_file(&path).map_err(|e| e.to_string())?;
                freed += size;
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(format!("{error:#}")),
        }
    }
    vz_core::verification::forget(&dir.join(&pin.file)).map_err(|e| e.to_string())?;
    operations.checks.lock().unwrap().remove(&sha256);
    {
        let mut target = operations.target.write().unwrap();
        if target
            .as_ref()
            .is_some_and(|target| target["pin"]["sha256"].as_str() == Some(sha256.as_str()))
        {
            *target = None;
        }
    }
    let _ = app.emit("models_changed", ());
    Ok(freed)
}
#[cfg(feature = "smoke-test")]
fn record_loaded_models(
    assets: &std::path::Path,
    pins: &std::path::Path,
    chat_loaded: bool,
) -> anyhow::Result<()> {
    if let Some(report) = std::env::var_os("VZ_LOADED_MODELS_REPORT") {
        let mut pins = models::pins(pins)?;
        if !chat_loaded {
            pins.truncate(1); // Embedding only until Ask first loads chat.
        }
        anyhow::ensure!(
            pins.iter()
                .all(|p| models::regular(&assets.join(&p.file), false)
                    .and_then(|file| Ok(file.metadata()?.len() == p.size))
                    .unwrap_or(false)),
            "Loaded model sizes must match acquisition pins"
        );
        // These paths were hash-verified when this cache generation loaded.
        // Mutation drops the cache before any file can be replaced. Report only
        // actually loaded models, including chat retained after an earlier Ask.
        // The install harness independently hashes the files after exit.
        let files: Vec<_> = pins
            .iter()
            .map(|p| {
                serde_json::json!({
                    "path": assets.join(&p.file), "size": p.size, "sha256": p.sha256
                })
            })
            .collect();
        std::fs::write(report, serde_json::to_vec(&files)?)?;
    }
    Ok(())
}

#[tauri::command]
fn cloud_status<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<serde_json::Value, String> {
    cloud::status(&model_dir(&app)?)
}
#[tauri::command]
fn api_key_disclosure(provider: Provider) -> serde_json::Value {
    cloud_gate::disclosure(provider)
}
#[tauri::command]
async fn api_key_confirm<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    cloud: tauri::State<'_, cloud::Cloud>,
    provider: Provider,
    disclosure_version: String,
) -> Result<serde_json::Value, String> {
    let dir = model_dir(&app)?;
    cloud.confirm(&dir, provider, disclosure_version).await
}
#[tauri::command]
async fn api_key_set<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    cloud: tauri::State<'_, cloud::Cloud>,
    provider: Provider,
    key: String,
) -> Result<serde_json::Value, String> {
    Ok(cloud
        .set(
            &model_dir(&app)?,
            provider,
            vz_core::credentials::Secret::new(key.trim().to_owned()),
        )
        .await
        .unwrap_or_else(|e| lifecycle_failure(e, provider)))
}
#[tauri::command]
async fn api_key_stop<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    cloud: tauri::State<'_, cloud::Cloud>,
) -> Result<serde_json::Value, String> {
    cloud.stop(&model_dir(&app)?).await
}
#[tauri::command]
async fn api_key_cleanup_retry<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    cloud: tauri::State<'_, cloud::Cloud>,
) -> Result<serde_json::Value, String> {
    cloud.retry(&model_dir(&app)?).await
}
#[tauri::command]
fn answer_path_set<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    path: String,
) -> Result<serde_json::Value, String> {
    cloud::path_set(&model_dir(&app)?, &path)
}
async fn pipeline_ask_cloud<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    operations: &models::Operations,
    question: &str,
    tokens: tauri::ipc::Channel<String>,
) -> Result<serde_json::Value, String> {
    use tauri::Manager;
    let dir = model_dir(app)?;
    let cloud = app.state::<cloud::Cloud>();
    cloud
        .ask(
            &dir,
            question,
            async {
                let guard = operations.acquire()?;
                desktop_pipeline::require_index(&vz_core::active_index::resolve(&data_root(app)?))?;
                let (root, assets, pins) = pipeline_paths(app)?;
                let question_owned = question.to_owned();
                let (context, citations, names) =
                    tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
                        let mut cache = guard;
                        let engines = cache
                            .get_or_load(false, || {
                                vz_core::engine::Engines::load_embedding(
                                    &assets,
                                    &pins,
                                    pipeline_cpu_requested(),
                                )
                            })
                            .map_err(|e| e.to_string())?;
                        let (state, _) =
                            vz_core::storage::State::open_index(&root, &engines.recipe)
                                .map_err(|e| e.to_string())?;
                        let hits = tokio::runtime::Runtime::new()
                            .map_err(|e| e.to_string())?
                            .block_on(
                                state.search(
                                    &question_owned,
                                    &engines
                                        .vector(&question_owned, true)
                                        .map_err(|e| e.to_string())?,
                                    3,
                                ),
                            )
                            .map_err(|e| e.to_string())?;
                        let (context, citations) = vz_core::index::cloud_passages(&hits);
                        Ok((context, citations, desktop_pipeline::file_names(&state)))
                    })
                    .await
                    .map_err(|e| e.to_string())??;
                Ok((context, citations, names))
            },
            |token| {
                let _ = tokens.send(token.to_owned());
            },
        )
        .await
}

#[tauri::command]
fn listing_status() -> DesktopListingStatus {
    let policy = vz_pack::listing_policy::system();
    let listing = policy.status();
    DesktopListingStatus {
        estate_broker_preview_v1: listing.code
            == vz_pack::listing_policy::ListingError::ReviewRequired
            && estate_policy(policy).is_ok(),
        listing,
    }
}

#[derive(serde::Serialize)]
struct DesktopListingStatus {
    #[serde(flatten)]
    listing: vz_pack::listing_policy::ListingStatus,
    estate_broker_preview_v1: bool,
}

fn estate_policy(
    policy: &vz_pack::listing_policy::ListingPolicy,
) -> Result<vz_pack::listing_policy::PolicyLease, vz_pack::listing_policy::ListingError> {
    vz_pack::listing_commands::require_estate(policy)
}

fn estate_failure(error: anyhow::Error) -> vz_pack::listing_commands::ListingFailure {
    use vz_pack::listing_policy::ListingError;
    let code = error
        .downcast_ref::<ListingError>()
        .copied()
        .unwrap_or(ListingError::OperationFailed);
    vz_pack::listing_commands::ListingFailure {
        code,
        reason: code.to_string(),
    }
}

fn estate_store<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    create: bool,
) -> anyhow::Result<vz_pack::review_store::ReviewStore> {
    use tauri::Manager;
    #[cfg(test)]
    if let Some(root) = &app.state::<EstateJobs>().review_root {
        return vz_pack::review_store::ReviewStore::open_estate(root, create);
    }
    let parent = app.path().app_local_data_dir()?;
    if create {
        std::fs::create_dir_all(&parent)?;
    }
    vz_pack::review_store::ReviewStore::open_estate(&parent.join("listing-reviews"), create)
}

#[derive(serde::Serialize)]
struct EstateStart {
    job: String,
    generation: String,
}

#[tauri::command]
fn estate_inventory_start<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    jobs: tauri::State<'_, EstateJobs>,
    roots: Vec<std::path::PathBuf>,
) -> Result<EstateStart, vz_pack::listing_commands::ListingFailure> {
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    let roots = roots
        .iter()
        .map(|root| vz_core::estate_inventory::canonicalize_user_root(root))
        .collect::<anyhow::Result<Vec<_>>>()
        .map_err(vz_pack::listing_commands::ListingFailure::from)?;
    vz_core::estate_inventory::validate_inventory_roots(&roots, None)
        .map_err(vz_pack::listing_commands::ListingFailure::from)?;
    let run = || -> anyhow::Result<EstateStart> {
        use tauri::Manager;
        let worker = vz_core::worker::executable()?;
        let pdfium = app
            .path()
            .resource_dir()
            .ok()
            .map(|dir| dir.join("assets/pdfium/lib/libpdfium.dylib"));
        let mut current = jobs.current.lock().unwrap();
        anyhow::ensure!(current.is_none(), "An estate inventory is already running");
        lease.check(policy)?;
        let store = estate_store(&app, true)?;
        let generation = uuid::Uuid::new_v4();
        store.begin_estate_inventory(generation, &roots)?;
        app.state::<PiiJobs>().remember(&roots);
        let id = uuid::Uuid::new_v4();
        let cancel = tokio_util::sync::CancellationToken::new();
        *current = Some(EstateJob {
            id,
            generation,
            cancel: cancel.clone(),
            kind: EstateJobKind::Inventory,
        });
        drop(current);
        tauri::async_runtime::spawn(async move {
            let _ = tauri::async_runtime::spawn_blocking(move || {
                let check = || -> anyhow::Result<()> {
                    lease.check(policy)?;
                    anyhow::ensure!(!cancel.is_cancelled(), "Estate inventory cancelled");
                    Ok(())
                };
                store.run_estate_inventory(generation, &roots, worker, pdfium, &check)
            })
            .await;
            *app.state::<EstateJobs>().current.lock().unwrap() = None;
        });
        Ok(EstateStart {
            job: id.to_string(),
            generation: generation.to_string(),
        })
    };
    run().map_err(estate_failure)
}

#[tauri::command]
async fn estate_inventory_page<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: String,
    cursor: Option<i64>,
    filters: Option<vz_pack::review_store::EstateFilters>,
) -> Result<vz_pack::review_store::EstatePage, vz_pack::listing_commands::ListingFailure> {
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let result = (|| -> anyhow::Result<_> {
            let generation = generation.parse()?;
            let jobs = app.state::<EstateJobs>();
            let active = jobs.current.lock().unwrap().as_ref().is_some_and(|job| {
                job.generation == generation && job.kind == EstateJobKind::Inventory
            });
            let page = estate_store(&app, false)?.estate_inventory_page(
                generation,
                cursor,
                filters.unwrap_or_default(),
                active,
            )?;
            lease.check(policy)?;
            Ok(page)
        })();
        result.map_err(estate_failure)
    })
    .await
    .map_err(|error| estate_failure(error.into()))?
}

#[tauri::command]
fn estate_inventory_cancel(
    jobs: tauri::State<'_, EstateJobs>,
    job: String,
) -> Result<bool, vz_pack::listing_commands::ListingFailure> {
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    let job = job
        .parse::<uuid::Uuid>()
        .map_err(|error| estate_failure(error.into()))?;
    let current = jobs.current.lock().unwrap();
    lease
        .check(policy)
        .map_err(|error| estate_failure(error.into()))?;
    Ok(current.as_ref().is_some_and(|current| {
        if current.id != job || current.kind != EstateJobKind::Inventory {
            return false;
        }
        current.cancel.cancel();
        true
    }))
}

fn estate_scan_runtime<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> anyhow::Result<std::path::PathBuf> {
    use tauri::Manager;
    #[cfg(test)]
    if let Some(runtime) = &app.state::<EstateJobs>().scan_runtime {
        return Ok(runtime.clone());
    }
    Ok(app.path().resource_dir()?.join("assets/estate-presidio"))
}

#[tauri::command]
fn estate_scan_start<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    jobs: tauri::State<'_, EstateJobs>,
    generation: String,
    locale: vz_core::estate_scan::Locale,
) -> Result<EstateStart, vz_pack::listing_commands::ListingFailure> {
    use tauri::Manager;
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    let run = || -> anyhow::Result<EstateStart> {
        let generation = generation.parse()?;
        let id = uuid::Uuid::new_v4();
        let runtime = estate_scan_runtime(&app)?;
        let run = vz_pack::review_store::EstateScanRun {
            generation,
            run: id,
            locale,
            worker: vz_core::worker::executable()?,
            runtime,
            pdfium: app
                .path()
                .resource_dir()
                .ok()
                .map(|dir| dir.join("assets/pdfium/lib/libpdfium.dylib")),
        };
        let mut current = jobs.current.lock().unwrap();
        anyhow::ensure!(current.is_none(), "An estate job is already running");
        lease.check(policy)?;
        let store = estate_store(&app, false)?;
        store.begin_estate_scan(generation, id, locale)?;
        let cancel = tokio_util::sync::CancellationToken::new();
        *current = Some(EstateJob {
            id,
            generation,
            cancel: cancel.clone(),
            kind: EstateJobKind::Scan,
        });
        drop(current);
        let slot = EstateScanSlot { app, id };
        tauri::async_runtime::spawn_blocking(move || {
            let _slot = slot;
            let check = || -> anyhow::Result<()> {
                lease.check(policy)?;
                anyhow::ensure!(!cancel.is_cancelled(), "Estate scan cancelled");
                Ok(())
            };
            let _ = store.run_estate_scan(run, &check);
        });
        Ok(EstateStart {
            job: id.to_string(),
            generation: generation.to_string(),
        })
    };
    run().map_err(estate_failure)
}

#[tauri::command]
async fn estate_scan_page<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: String,
    cursor: Option<i64>,
) -> Result<vz_pack::review_store::EstateScanPage, vz_pack::listing_commands::ListingFailure> {
    use tauri::Manager;
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    tauri::async_runtime::spawn_blocking(move || {
        let result = (|| -> anyhow::Result<_> {
            let generation = generation.parse()?;
            anyhow::ensure!(
                cursor.is_none_or(|value| value >= 0),
                "Invalid report cursor"
            );
            let jobs = app.state::<EstateJobs>();
            let current = jobs.current.lock().unwrap();
            let active = current
                .as_ref()
                .filter(|job| job.kind == EstateJobKind::Scan && job.generation == generation)
                .map(|job| job.id);
            let runtime = estate_scan_runtime(&app)?;
            let page = estate_store(&app, false)?
                .estate_scan_page(generation, cursor, active, &runtime)?;
            lease.check(policy)?;
            Ok(page)
        })();
        result.map_err(estate_failure)
    })
    .await
    .map_err(|error| estate_failure(error.into()))?
}

#[tauri::command]
fn estate_scan_cancel(
    jobs: tauri::State<'_, EstateJobs>,
    job: String,
) -> Result<bool, vz_pack::listing_commands::ListingFailure> {
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    let job = job
        .parse::<uuid::Uuid>()
        .map_err(|error| estate_failure(error.into()))?;
    let current = jobs.current.lock().unwrap();
    lease
        .check(policy)
        .map_err(|error| estate_failure(error.into()))?;
    Ok(current.as_ref().is_some_and(|current| {
        if current.id != job || current.kind != EstateJobKind::Scan {
            return false;
        }
        current.cancel.cancel();
        true
    }))
}

fn listing_context<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    use tauri::Manager;
    vz_pack::listing_policy::system().require_preview()?;
    let library = data_root(app).map_err(anyhow::Error::msg)?;
    let index = vz_core::active_index::resolve_state(&library);
    let source = vz_core::active_index::last_indexed_folder(&index)
        .ok_or_else(|| anyhow::anyhow!("Index a folder before preparing a listing review"))?;
    let parent = app.path().app_local_data_dir()?;
    std::fs::create_dir_all(&parent)?;
    Ok((parent.join("listing-reviews"), library, source.into()))
}

#[tauri::command]
async fn listing_sources<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<serde_json::Value, vz_pack::listing_commands::ListingFailure> {
    let (_, library, source) = listing_context(&app)?;
    let pdfium = model_dir(&app)
        .map_err(|e| vz_pack::listing_commands::ListingFailure::from(anyhow::anyhow!(e)))?
        .join("pdfium/lib/libpdfium.dylib");
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let pack_id = uuid::Uuid::new_v4();
        let sources = vz_pack::review_build::candidates_with_pdfium(&library, &source, Some(&pdfium))?;
        Ok(serde_json::json!({"pack_id":pack_id,"sources":sources,"protected_columns":vz_pack::sanitize::PROTECTED_COLUMNS}))
    })
    .await
    .map_err(|e| vz_pack::listing_commands::ListingFailure::from(anyhow::Error::from(e)))?
    .map_err(Into::into)
}

#[tauri::command]
async fn listing_rebuild<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pack_id: String,
    changes: vz_pack::sanitize::Changes,
) -> Result<serde_json::Value, vz_pack::listing_commands::ListingFailure> {
    let (store, library, source) = listing_context(&app)?;
    let (_, assets, pins) = pipeline_paths(&app)
        .map_err(|e| vz_pack::listing_commands::ListingFailure::from(anyhow::anyhow!(e)))?;
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let engines =
            vz_core::engine::Engines::load_embedding(&assets, &pins, pipeline_cpu_requested())?;
        let current = vz_pack::review_build::rebuild(
            &store,
            &library,
            &source,
            pack_id.parse()?,
            &engines,
            "What information does this collection contain?",
            &changes,
        )?;
        let review = vz_pack::listing_commands::review(
            vz_pack::listing_policy::system(),
            &store,
            &library,
            &current,
            false,
        )?;
        let reviews = vz_pack::review_store::ReviewStore::open(&store)?;
        let guard =
            reviews.lock_native_current(vz_pack::listing_policy::system(), &current, &library)?;
        let source_mapping = guard.source_mapping(&current)?;
        Ok(serde_json::json!({"current":current,"review":review,"source_mapping":source_mapping}))
    })
    .await
    .map_err(|e| vz_pack::listing_commands::ListingFailure::from(anyhow::Error::from(e)))?
    .map_err(Into::into)
}

#[tauri::command]
async fn listing_invalidate<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
) -> Result<(), vz_pack::listing_commands::ListingFailure> {
    let (store, library, _) = listing_context(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        vz_pack::listing_commands::invalidate(
            vz_pack::listing_policy::system(),
            &vz_pack::listing_commands::ListingReference {
                store,
                library,
                current,
            },
        )
    })
    .await
    .map_err(|e| vz_pack::listing_commands::ListingFailure::from(anyhow::Error::from(e)))?
}

#[tauri::command]
async fn listing_review<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
    accept: bool,
) -> Result<vz_pack::review::ListingReview, vz_pack::listing_commands::ListingFailure> {
    use tauri::Manager;
    use vz_pack::listing_commands::ListingFailure;
    let policy = vz_pack::listing_policy::system();
    policy
        .require_preview()
        .map_err(|error| ListingFailure::from(anyhow::Error::from(error)))?;
    let library = data_root(&app).map_err(|error| ListingFailure::from(anyhow::anyhow!(error)))?;
    let parent = app
        .path()
        .app_local_data_dir()
        .map_err(|error| ListingFailure::from(anyhow::Error::from(error)))?;
    // No private bytes are written in the parent; the store itself is created
    // atomically with owner-only permissions by the shared Rust boundary.
    std::fs::create_dir_all(&parent)
        .map_err(|error| ListingFailure::from(anyhow::Error::from(error)))?;
    tauri::async_runtime::spawn_blocking(move || {
        vz_pack::listing_commands::review(
            policy,
            &parent.join("listing-reviews"),
            &library,
            &current,
            accept,
        )
    })
    .await
    .map_err(|error| ListingFailure::from(anyhow::Error::from(error)))?
}

#[tauri::command]
async fn get_listing_handoff<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
    request: vz_pack::handoff::HandoffRequest,
) -> Result<vz_pack::handoff::ListingHandoff, vz_pack::listing_commands::ListingFailure> {
    let cancel = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    listing_handoff(app, current, request, cancel).await
}

async fn listing_handoff<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
    request: vz_pack::handoff::HandoffRequest,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<vz_pack::handoff::ListingHandoff, vz_pack::listing_commands::ListingFailure> {
    use tauri::Manager;
    use vz_pack::listing_commands::{ListingFailure, ListingReference};
    let policy = vz_pack::listing_policy::system();
    policy.require_preview().map_err(anyhow::Error::from)?;
    let library = data_root(&app).map_err(anyhow::Error::msg)?;
    let parent = app
        .path()
        .app_local_data_dir()
        .map_err(anyhow::Error::from)?;
    let reference = ListingReference {
        store: parent.join("listing-reviews"),
        library,
        current,
    };
    tauri::async_runtime::spawn_blocking(move || {
        vz_pack::handoff::get_listing_handoff_with_cancel(policy, &reference, request, &cancel)
    })
    .await
    .map_err(|error| ListingFailure::from(anyhow::Error::from(error)))?
}

#[cfg(test)]
mod estate_tests {
    use super::*;
    use serde_json::{json, Value};
    use tauri::{
        test::{self, MockRuntime},
        Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    };
    use vz_pack::listing_policy::{ListingError, ListingPolicy, ManagedPolicy, PolicySource};

    include!("../../../crates/vz-core/tests/support/image_only_pdf.rs");

    fn invoke(
        window: &WebviewWindow<MockRuntime>,
        command: &str,
        body: Value,
        origin: &str,
    ) -> Result<Value, Value> {
        test::get_ipc_response(
            window,
            tauri::webview::InvokeRequest {
                cmd: command.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: origin.parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: test::INVOKE_KEY.into(),
            },
        )
        .map(|body| body.deserialize().unwrap())
    }

    #[test]
    fn estate_gate_checks_managed_policy_before_stage_one_switch() {
        struct Managed(ManagedPolicy);
        impl PolicySource for Managed {
            fn read(&self) -> ManagedPolicy {
                self.0
            }
        }
        for (policy, expected) in [
            (ManagedPolicy::Denied, ListingError::PolicyDenied),
            (ManagedPolicy::Invalid, ListingError::PolicyUnreadable),
        ] {
            let policy = ListingPolicy::new(std::sync::Arc::new(Managed(policy)));
            assert_eq!(estate_policy(&policy).err(), Some(expected));
        }
    }

    fn assert_estate_pdf_ocr_readback(
        base: &std::path::Path,
        store: &vz_pack::review_store::ReviewStore,
        worker: std::path::PathBuf,
    ) {
        use vz_core::{estate_inventory::Status, office::projection};

        let library = std::env::var_os("VZ_TEST_PDFIUM")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../.assets/pdfium/lib/libpdfium.dylib")
            });
        let library = library
            .canonicalize()
            .expect("PDFium for the estate PDF regression");
        let image_only = image_only_pdf();
        let error = projection::extract_with_pdfium("pdf", &image_only, Some(&library))
            .err()
            .expect("vector projection refuses an image-only PDF");
        assert!(error.to_string().contains("PROJECTION_PDF_NEEDS_OCR"));

        let root = base.join("pdf-fixture");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("image-only.pdf"), image_only).unwrap();
        std::fs::write(root.join("malformed.pdf"), b"%PDF-1.4\nbroken").unwrap();
        let generation = uuid::Uuid::new_v4();
        let roots = [root];
        store.begin_estate_inventory(generation, &roots).unwrap();
        store
            .run_estate_inventory(
                generation,
                &roots,
                worker.clone(),
                Some(library.clone()),
                &|| Ok(()),
            )
            .unwrap();
        let page = serde_json::to_value(
            store
                .estate_inventory_page(generation, None, Default::default(), false)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(page["roots"][0]["state"], "complete");
        let rows = page["rows"].as_array().unwrap();
        let scanned = rows
            .iter()
            .find(|row| row["relative_path"] == "image-only.pdf")
            .unwrap();
        assert_eq!(scanned["status"], "needs_ocr");
        let readback = store
            .estate_item_projection(
                generation,
                scanned["item_id"].as_i64().unwrap(),
                scanned["source_revision"].as_str().unwrap(),
                worker,
                Some(library),
                &|| Ok(()),
            )
            .unwrap();
        assert_eq!(readback.status, Status::NeedsOcr);
        assert!(readback.units.is_empty());
        let malformed = rows
            .iter()
            .find(|row| row["relative_path"] == "malformed.pdf")
            .unwrap();
        assert_eq!(malformed["status"], "malformed");
    }

    #[test]
    fn estate_ipc_uses_real_handlers_and_restricted_capability() {
        let fixtures = tempfile::tempdir().unwrap();
        let base = fixtures.path().canonicalize().unwrap();
        let source = base.join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("message.EML"),
            concat!(
                "From: fixture@example.com\r\nSubject: the box is empty.\r\n",
                "Content-Type: multipart/mixed; boundary=fixture\r\n\r\n",
                "--fixture\r\n\r\nBody\r\n",
                "--fixture\r\nContent-Type: text/plain; name=first.txt\r\n",
                "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
                "private=20document=20fixture\r\n",
                "--fixture\r\nContent-Type: text/plain; name=second.txt\r\n",
                "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
                "the=20box=20is=20empty.\r\n",
                "--fixture\r\nContent-Type: text/plain; name=third.txt\r\n\r\n",
                "The floor is dry.\r\n--fixture--\r\n",
            ),
        )
        .unwrap();
        std::fs::write(source.join("empty.csv"), "").unwrap();
        std::fs::write(
            source.join("reviewed.csv"),
            "year,quantity\r\n\"42, \"\"7\"\"\",0001\r\n\" =2+2\",\"\r5\"\r\n",
        )
        .unwrap();
        std::fs::write(source.join("excluded.png"), b"requires image coverage").unwrap();
        let canary = source.join("clean.txt");
        let canary_bytes = b"the box is empty.";
        std::fs::write(&canary, canary_bytes).unwrap();
        let review_root = base.join("reviews");
        let fixture_runtime = std::env::var_os("VZ_ESTATE_RUNTIME").map(std::path::PathBuf::from);
        let context = crate::test_context();
        let app = test::mock_builder()
            .manage(PiiJobs::default())
            .manage(EstateJobs {
                review_root: Some(review_root.clone()),
                scan_runtime: Some(
                    fixture_runtime
                        .clone()
                        .unwrap_or_else(|| base.join("missing-runtime")),
                ),
                ..Default::default()
            })
            .invoke_handler(tauri::generate_handler![
                listing_status,
                estate_inventory_start,
                estate_inventory_page,
                estate_inventory_cancel,
                estate_scan_start,
                estate_scan_page,
                estate_scan_cancel,
                estate_authority_scope,
                estate_review_authority,
                estate_withdraw_authority,
                estate_stage_review,
                estate_stage_cancel,
                estate_review_preview,
                estate_review_accept,
                estate_review_load,
                estate_review_invalidate,
                estate_transfer,
            ])
            .build(context)
            .unwrap();
        let main = app.get_webview_window("main").unwrap_or_else(|| {
            WebviewWindowBuilder::new(&app, "main", WebviewUrl::default())
                .build()
                .unwrap()
        });
        let other = WebviewWindowBuilder::new(&app, "estate-other", WebviewUrl::default())
            .build()
            .unwrap();
        let local = "tauri://localhost";
        let remote = "https://example.test";
        let missing = uuid::Uuid::new_v4().to_string();
        let status = invoke(&main, "listing_status", json!({}), local).unwrap();
        let enabled = status["estate_broker_preview_v1"] == true;
        let arguments = [
            ("estate_inventory_start", json!({ "roots": [&source] })),
            (
                "estate_inventory_page",
                json!({ "generation": missing, "cursor": null, "filters": {} }),
            ),
            ("estate_inventory_cancel", json!({ "job": missing })),
            (
                "estate_scan_start",
                json!({ "generation": missing, "locale": "en-GB" }),
            ),
            ("estate_scan_page", json!({ "generation": missing })),
            ("estate_scan_cancel", json!({ "job": missing })),
            (
                "estate_authority_scope",
                json!({
                    "generation":missing, "itemIds":[1], "documentRef": &source,
                }),
            ),
            (
                "estate_review_authority",
                json!({
                    "generation":missing, "mandate": {
                        "role":"broker", "authority_statement":"Reviewed mandate.", "estate_id":"fixture-id",
                        "estate_name":"Fixture Estate", "seller_name":"Fixture Seller", "scope":missing,
                        "valid_from":"2020-01-01", "last_valid_day":null,
                        "document_ref":&source,"document_sha256":"a".repeat(64),"scope_and_basis_attested":true
                    },
                    "custodyRecords":[], "inputs":{
                        "selection":{"item_ids":[1]}, "card_edits":{"description":"","source_description":""},
                        "sample_choice":{"mode":"none"}
                    }
                }),
            ),
            (
                "estate_withdraw_authority",
                json!({"generation":missing, "revision":"a".repeat(64)}),
            ),
            (
                "estate_stage_review",
                json!({
                    "generation": missing, "selection": {"item_ids": [1]},
                    "cardEdits": {"description": "", "source_description": ""},
                    "sampleChoice": {"mode": "none"}
                }),
            ),
            ("estate_stage_cancel", json!({"generation": missing})),
            (
                "estate_review_preview",
                json!({
                    "current": {"pack_id": missing, "generation": missing, "review_hash": "0".repeat(64)},
                    "member": 0, "sample": false
                }),
            ),
            (
                "estate_review_load",
                json!({"current": {"pack_id": missing, "generation": missing, "review_hash": "0".repeat(64)}}),
            ),
            (
                "estate_review_accept",
                json!({
                    "current": {"pack_id": missing, "generation": missing, "review_hash": "0".repeat(64)}
                }),
            ),
            (
                "estate_review_invalidate",
                json!({
                    "current": {"pack_id": missing, "generation": missing, "review_hash": "0".repeat(64)}
                }),
            ),
            (
                "estate_transfer",
                json!({
                    "current": {"pack_id": missing, "generation": missing, "review_hash": "0".repeat(64)},
                    "target": {"kind": "package", "directory": &source}
                }),
            ),
        ];
        for (command, args) in &arguments {
            assert!(
                invoke(&other, command, args.clone(), local)
                    .unwrap_err()
                    .is_string(),
                "{command} must be blocked by window ACL"
            );
            assert!(
                invoke(&main, command, args.clone(), remote)
                    .unwrap_err()
                    .is_string(),
                "{command} must be blocked by origin ACL"
            );
            if !enabled {
                let refusal = invoke(&main, command, args.clone(), local).unwrap_err();
                assert!(
                    matches!(
                        refusal["code"].as_str(),
                        Some("PREVIEW_DISABLED" | "POLICY_DENIED" | "POLICY_UNREADABLE")
                    ),
                    "{command}: {refusal}"
                );
            }
        }
        {
            use vz_pack::listing_policy::{ListingPolicy, ManagedPolicy, PolicySource};
            struct Fixed(ManagedPolicy);
            impl PolicySource for Fixed {
                fn read(&self) -> ManagedPolicy {
                    self.0
                }
            }
            let jobs = app.state::<EstateJobs>();
            for (managed, expected) in [
                (ManagedPolicy::Denied, "POLICY_DENIED"),
                (ManagedPolicy::Invalid, "POLICY_UNREADABLE"),
            ] {
                *jobs.review_policy.lock().unwrap() =
                    Some(ListingPolicy::new(std::sync::Arc::new(Fixed(managed))));
                for (command, args) in arguments.iter().filter(|(command, _)| {
                    matches!(
                        *command,
                        "estate_authority_scope"
                            | "estate_review_authority"
                            | "estate_withdraw_authority"
                    )
                }) {
                    assert_eq!(
                        invoke(&main, command, args.clone(), local).unwrap_err()["code"],
                        expected
                    );
                }
            }
            *jobs.review_policy.lock().unwrap() = None;
        }
        assert!(!review_root.exists());
        if !cfg!(feature = "listing-preview-test-switch")
            || std::env::var("VZ_LISTING_PREVIEW_TEST").as_deref() != Ok("1")
        {
            assert!(!enabled);
            return;
        }
        assert!(enabled, "{status}");
        let start = invoke(&main, arguments[0].0, arguments[0].1.clone(), local).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let page = invoke(
                &main,
                "estate_inventory_page",
                json!({
                    "generation": start["generation"], "cursor": null, "filters": {},
                }),
                local,
            )
            .unwrap();
            if page["roots"][0]["state"] != "pending" {
                assert_eq!(page["roots"][0]["state"], "complete", "{page}");
                assert_eq!(page["totals"]["physical_files"], 5);
                assert_eq!(page["totals"]["messages"], 1);
                assert_eq!(page["totals"]["attachments"], 3);
                assert!(page["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["kind"] == "message" && row["status"] == "extracted"));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "inventory did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            invoke(
                &main,
                "estate_inventory_cancel",
                json!({ "job": missing }),
                local
            )
            .unwrap(),
            false
        );
        while app.state::<EstateJobs>().current.lock().unwrap().is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let report_args = json!({ "generation": start["generation"], "cursor": null });
        let initial_scan = invoke(&main, "estate_scan_page", report_args.clone(), local).unwrap();
        assert_eq!(initial_scan["run"], serde_json::Value::Null);
        let scan = invoke(
            &main,
            "estate_scan_start",
            json!({
                "generation": start["generation"], "locale": "en-GB",
            }),
            local,
        )
        .unwrap();
        // The real scanner starts a worker for each selected document and attachment.
        let scan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        loop {
            let report = invoke(&main, "estate_scan_page", report_args.clone(), local).unwrap();
            assert_eq!(report["run"], scan["job"]);
            if report["state"] != "pending" {
                assert_eq!(report["state"], "complete", "{report}");
                assert!(
                    report["findings"].as_u64().unwrap() + report["exclusions"].as_u64().unwrap()
                        > 0
                );
                assert!(!report.to_string().contains("value_sha256"));
                assert!(!report.to_string().contains("fixture@example.com"));
                if fixture_runtime.is_some() {
                    assert!(report["rows"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["entity"] == "email"
                            && row["location"] == "mail/header/From/1"));
                }
                break;
            }
            assert!(std::time::Instant::now() < scan_deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        while app.state::<EstateJobs>().current.lock().unwrap().is_some() {
            assert!(std::time::Instant::now() < scan_deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        if let Some(runtime) = &fixture_runtime {
            let generation = &start["generation"];
            let inventory = invoke(
                &main,
                "estate_inventory_page",
                json!({"generation": generation}),
                local,
            )
            .unwrap();
            let rows = inventory["rows"].as_array().unwrap();
            let item = |name| {
                rows.iter()
                    .find(|row| row["relative_path"] == name)
                    .unwrap()["item_id"]
                    .clone()
            };
            let stage = |id: Value| {
                json!({
                    "generation": generation,
                    "selection": {"item_ids": [id]},
                    "cardEdits": {"description": "", "source_description": ""},
                    "sampleChoice": {"mode": "standalone", "item_id": id}
                })
            };
            let document = base.join("mandate-private-papers.bin");
            let mandate_bytes = b"private document fixture";
            std::fs::write(&document, mandate_bytes).unwrap();
            let review_with = |args: &Value,
                               id: &str,
                               doc: &std::path::Path,
                               evidence: &[std::path::PathBuf]| {
                let scope = invoke(&main, "estate_authority_scope", json!({
                    "generation":generation, "itemIds":args["selection"]["item_ids"], "documentRef":doc,
                }), local).unwrap();
                assert_eq!(
                    scope["document_sha256"],
                    vz_core::pipeline::sha256(&std::fs::read(doc).unwrap())
                );
                assert_eq!(
                    scope
                        .as_object()
                        .unwrap()
                        .keys()
                        .map(String::as_str)
                        .collect::<std::collections::BTreeSet<_>>(),
                    [
                        "scope_ref",
                        "source_count",
                        "item_count",
                        "child_count",
                        "document_sha256"
                    ]
                    .into_iter()
                    .collect()
                );
                assert!(scope["scope_ref"]
                    .as_str()
                    .unwrap()
                    .parse::<uuid::Uuid>()
                    .is_ok());
                assert_eq!(scope["source_count"], 1);
                let custody = (0..scope["source_count"].as_u64().unwrap())
                    .map(|entry| {
                        json!({"source":entry, "received_on":"2020-01-01", "action":"received",
                        "actor":"private-custody-actor", "recorded_at":"2020-01-01T00:00:00Z"})
                    })
                    .collect::<Vec<_>>();
                invoke(
                    &main,
                    "estate_review_authority",
                    json!({
                        "generation":generation, "mandate": {
                            "role":"administrator", "authority_statement":"Reviewed mandate.",
                            "estate_id":id, "estate_name":"private-estate-name",
                            "seller_name":"private-seller-name", "scope":scope["scope_ref"],
                            "valid_from":"2020-01-01", "last_valid_day":null,
                            "document_ref":doc, "document_sha256":scope["document_sha256"],
                            "evidence_refs":evidence,
                            "scope_and_basis_attested":true
                        },
                        "custodyRecords":custody, "inputs":{
                            "selection":args["selection"], "card_edits":args["cardEdits"], "sample_choice":args["sampleChoice"],
                        }
                    }),
                    local,
                )
            };
            let review_authority =
                |args: &Value| review_with(args, "private-estate-id", &document, &[]);
            let bind = |mut args: Value| {
                args["authorityRevision"] =
                    review_authority(&args).unwrap()["stamp"]["revision"].clone();
                args
            };
            let excluded = item("excluded.png");
            let mut mixed = stage(item("reviewed.csv"));
            mixed["selection"]["item_ids"] = json!([item("reviewed.csv"), excluded]);
            let failure = review_authority(&mixed).unwrap_err();
            assert!(failure["reason"]
                .as_str()
                .unwrap()
                .contains(&format!("item {excluded}")));
            let clean_args = stage(item("clean.txt"));
            let copy = base.join("private-evidence.txt");
            std::fs::write(&copy, canary_bytes).unwrap();
            let alias = source.join(".").join("clean.txt");
            let attachment = |ordinal| {
                rows.iter()
                    .find(|row| row["kind"] == "attachment" && row["ordinal"] == ordinal)
                    .unwrap()["item_id"]
                    .clone()
            };
            let mandate_sample = stage(attachment(1));
            let mut mandate_member = mandate_sample.clone();
            mandate_member["sampleChoice"] = json!({"mode": "none"});
            let mut evidence_member = stage(attachment(2));
            evidence_member["sampleChoice"] = json!({"mode": "none"});
            for refusal in [
                review_with(&clean_args, "1", &alias, &[]).unwrap_err(),
                review_with(&clean_args, "1", &document, std::slice::from_ref(&copy)).unwrap_err(),
                review_with(&mandate_member, "1", &document, &[]).unwrap_err(),
                review_with(&mandate_sample, "1", &document, &[]).unwrap_err(),
                review_with(
                    &evidence_member,
                    "1",
                    &document,
                    std::slice::from_ref(&copy),
                )
                .unwrap_err(),
            ] {
                assert!(refusal["reason"].as_str().unwrap().contains(
                    "Private authority or evidence file overlaps the selected package or sample"
                ));
            }
            assert!(std::fs::read_dir(&review_root).unwrap().all(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .parse::<uuid::Uuid>()
                    .is_err()
            }));
            let mut unrelated = stage(attachment(3));
            unrelated["authorityRevision"] =
                review_with(&unrelated, "1", &document, std::slice::from_ref(&copy)).unwrap()
                    ["stamp"]["revision"]
                    .clone();
            std::fs::write(&copy, b"The floor is dry.").unwrap();
            let refusal =
                invoke(&main, "estate_stage_review", unrelated.clone(), local).unwrap_err();
            assert!(refusal["reason"].as_str().unwrap().contains(
                "Private authority or evidence file overlaps the selected package or sample"
            ));
            std::fs::write(&copy, canary_bytes).unwrap();
            let staged_attachment = invoke(&main, "estate_stage_review", unrelated, local).unwrap();
            assert_eq!(
                staged_attachment["member_index"]["members"][0]["name"],
                "member-000001.txt"
            );
            assert_eq!(
                staged_attachment["review"]["estate"]["sample"]["name"],
                "sample.txt"
            );
            std::fs::write(&copy, b"The floor is dry.").unwrap();
            let refusal = invoke(
                &main,
                "estate_review_accept",
                json!({"current": staged_attachment["current"]}),
                local,
            )
            .unwrap_err();
            assert_eq!(refusal["code"], "STALE_GENERATION");
            let mut short_args = clean_args.clone();
            short_args["authorityRevision"] =
                review_with(&short_args, "1", &document, &[]).unwrap()["stamp"]["revision"].clone();
            let short = invoke(&main, "estate_stage_review", short_args, local).unwrap();
            assert_eq!(
                short["member_index"]["members"][0]["name"],
                "member-000001.txt"
            );
            assert_eq!(short["review"]["estate"]["sample"]["name"], "sample.txt");
            let mut authored = clean_args;
            authored["cardEdits"]["description"] = json!("review contains private-estate-id.");
            let refusal = invoke(&main, "estate_stage_review", bind(authored), local).unwrap_err();
            assert!(refusal["reason"]
                .as_str()
                .unwrap()
                .contains("Private name found in reviewed estate output"));
            let staged_args = bind(stage(item("reviewed.csv")));
            let accepted_zip =
                invoke(&main, "estate_stage_review", staged_args.clone(), local).unwrap();
            let current = &accepted_zip["current"];
            assert_eq!(
                invoke(
                    &main,
                    "estate_review_accept",
                    json!({"current":short["current"]}),
                    local
                )
                .unwrap_err()["code"],
                "STALE_GENERATION"
            );
            let profile = &accepted_zip["review"]["estate"];
            assert_eq!(profile["card"]["role"], "administrator");
            assert_eq!(
                profile["card"]["authority_document_sha256"],
                vz_core::pipeline::sha256(mandate_bytes)
            );
            assert_eq!(
                profile["authority_validity"]["valid_from"],
                "2020-01-01T00:00:00Z"
            );
            assert!(profile["authority_validity"]["valid_until"].is_null());
            assert_eq!(
                profile["authority_validity"]["scope_review_sha256"],
                profile["authority_revision"]
            );
            let public_result = accepted_zip.to_string();
            for private in [
                "private-estate-id",
                "private-estate-name",
                "private-seller-name",
                "private-custody-actor",
                "mandate-private-papers.bin",
                "private document fixture",
            ] {
                assert!(!public_result.contains(private));
            }
            assert_eq!(profile["card"]["table_count"], 1);
            assert_eq!(profile["card"]["exclusions"], 0);
            assert_eq!(profile["card"]["scan_outcome"], "no_findings");
            assert_eq!(profile["card"]["csv_transform_count"], 2);
            assert_eq!(profile["sample"]["name"], "sample.csv");
            let sample = invoke(
                &main,
                "estate_review_preview",
                json!({"current":current, "member":0,"sample":true}),
                local,
            )
            .unwrap();
            assert_eq!(sample["sample_transform_count"], 2);
            assert!(sample["value"].as_str().unwrap().contains("0001"));
            assert!(sample["value"].as_str().unwrap().contains("'\r5"));
            assert!(sample["value"].as_str().unwrap().contains(r#"42, ""7"""#));
            let gateway = base.join("gateway");
            let second_root = base.join("second-gateway");
            std::fs::create_dir(&gateway).unwrap();
            std::fs::create_dir(&second_root).unwrap();
            let exercise_retention = || {
                let store =
                    vz_pack::review_store::ReviewStore::open_estate(&review_root, false).unwrap();
                let inventory_id = generation.as_str().unwrap().parse().unwrap();
                let mail_id = rows.iter().find(|row| row["kind"] == "message").unwrap()["item_id"]
                    .as_i64()
                    .unwrap();
                let scan = store
                    .estate_item_scan(inventory_id, mail_id, runtime)
                    .unwrap();
                let projection = store
                    .estate_item_projection(
                        inventory_id,
                        mail_id,
                        &scan.revision.source_revision,
                        vz_core::worker::executable().unwrap(),
                        None,
                        &|| Ok(()),
                    )
                    .unwrap();
                let finding = scan
                    .findings
                    .iter()
                    .find(|finding| {
                        finding.location == "mail/header/From/1"
                            && finding.entity == vz_core::estate_scan::Entity::Email
                    })
                    .unwrap();
                let unit = projection
                    .units
                    .iter()
                    .find(|unit| unit.location == finding.location)
                    .unwrap();
                let scope = format!("gateway:{}", gateway.display());
                let release_target = vz_pack::sanitize::EstateReleaseTarget {
                    surface: vz_pack::sanitize::EstateSurface::DerivedPackage,
                    output_id: uuid::Uuid::new_v4(),
                    destination_scope: Some(scope.clone()),
                };
                let decision = vz_pack::sanitize::EstateReviewDecision {
                    generation: inventory_id,
                    scan_run: scan.run,
                    revision: scan.revision,
                    target: release_target.clone(),
                    finding: finding.clone(),
                    expected_output_sha256: Some(vz_core::estate_scan::hash(unit.value.as_bytes())),
                    disposition: vz_pack::sanitize::EstateDisposition::Retain {
                        actor: "Fixture reviewer".into(),
                        approved_at: chrono::Utc::now(),
                        exact_value: "fixture@example.com".into(),
                        destination_scope: scope.clone(),
                        disclosure_basis: "Fixture consent".into(),
                    },
                };
                store
                    .record_estate_scan_decision(
                        &decision,
                        &release_target,
                        unit,
                        Some(&unit.value),
                        None,
                        runtime,
                    )
                    .unwrap();
                let mut retained_args = stage(json!(mail_id));
                retained_args["selection"]["destination_scope"] =
                    json!(format!("gateway:{}", second_root.display()));
                assert!(review_authority(&retained_args).is_err());
                retained_args["selection"]["destination_scope"] = json!(scope);
                let retained =
                    invoke(&main, "estate_stage_review", bind(retained_args), local).unwrap();
                let retained_current = &retained["current"];
                assert_eq!(retained["review"]["estate"]["card"]["retentions"], 1);
                let preview = |sample| {
                    invoke(
                        &main,
                        "estate_review_preview",
                        json!({"current":retained_current, "member":0,"sample":sample}),
                        local,
                    )
                    .unwrap()["value"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                };
                assert!(preview(false).contains("fixture@example.com"));
                assert!(preview(true).contains("[redacted]"));
                assert!(!preview(true).contains("fixture@example.com"));
                invoke(
                    &main,
                    "estate_review_accept",
                    json!({"current":retained_current}),
                    local,
                )
                .unwrap();
                let retained_transfer = |root| json!({"current":retained_current,"target":{"kind":"gateway","gateway_source":root}});
                assert!(invoke(
                    &main,
                    "estate_transfer",
                    retained_transfer(&second_root),
                    local
                )
                .is_err());
                invoke(&main, "estate_transfer", retained_transfer(&gateway), local).unwrap();
            };
            let target =
                |root| json!({"current":current,"target":{"kind":"gateway","gateway_source":root}});
            assert_eq!(
                invoke(&main, "estate_transfer", target(&gateway), local).unwrap_err()["code"],
                "REVIEW_REQUIRED",
            );
            let accepted = invoke(
                &main,
                "estate_review_accept",
                json!({"current":current}),
                local,
            )
            .unwrap();
            assert_eq!(accepted["accepted_review_hash"], current["review_hash"]);
            let refusal = review_with(&staged_args, "another-estate", &document, &[]).unwrap_err();
            assert!(refusal["reason"]
                .as_str()
                .unwrap()
                .contains("already bound to another estate"));
            let resumed = invoke(
                &main,
                "estate_review_load",
                json!({"current":current}),
                local,
            )
            .unwrap();
            assert_eq!(
                resumed["review"]["accepted_review_hash"],
                current["review_hash"]
            );
            assert_eq!(resumed["member_index"], accepted_zip["member_index"]);
            let stored = invoke(&main, "estate_transfer", target(&gateway), local).unwrap();
            let pack_id = current["pack_id"].as_str().unwrap();
            let zip = gateway.join("vz").join(pack_id).join("estate.zip");
            let original = std::fs::read(&zip).unwrap();
            assert_eq!(
                vz_core::pipeline::sha256(&original),
                profile["zip"]["sha256"]
            );
            let private_stage = review_root
                .join(pack_id)
                .join(current["generation"].as_str().unwrap());
            for entry in std::fs::read_dir(&private_stage).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("completed-") || name.starts_with("estate-receipt-") {
                    std::fs::remove_file(entry.path()).unwrap();
                }
            }
            // An orphaned intent and already promoted bytes must reconcile
            // against the same location and cannot be redirected.
            assert!(invoke(&main, "estate_transfer", target(&second_root), local).is_err());
            assert_eq!(
                invoke(&main, "estate_transfer", target(&gateway), local).unwrap(),
                stored
            );
            assert_eq!(std::fs::read(&zip).unwrap(), original);
            let pack2 = invoke(&main, "estate_stage_review", staged_args, local).unwrap();
            assert_ne!(pack2["current"]["pack_id"], current["pack_id"]);
            invoke(
                &main,
                "estate_review_accept",
                json!({"current":pack2["current"]}),
                local,
            )
            .unwrap();
            let pack2_target = json!({
                "current":pack2["current"], "target":{"kind":"gateway","gateway_source":&gateway}
            });
            let pack2_private = review_root
                .join(pack2["current"]["pack_id"].as_str().unwrap())
                .join(pack2["current"]["generation"].as_str().unwrap());
            let pack2_zip = gateway
                .join("vz")
                .join(pack2["current"]["pack_id"].as_str().unwrap())
                .join("estate.zip");
            std::fs::create_dir(pack2_zip.parent().unwrap()).unwrap();
            let pack2_bytes = std::fs::read(pack2_private.join("payload/estate.zip")).unwrap();
            std::fs::write(&pack2_zip, &pack2_bytes).unwrap();
            for _ in 0..2 {
                assert!(invoke(&main, "estate_transfer", pack2_target.clone(), local).is_err());
                assert_eq!(std::fs::read(&pack2_zip).unwrap(), pack2_bytes);
            }
            std::fs::remove_file(&pack2_zip).unwrap();
            invoke(&main, "estate_transfer", pack2_target, local).unwrap();
            assert!(pack2_zip.is_file());
            assert_eq!(std::fs::read(&zip).unwrap(), original);
            std::fs::write(&zip, b"tampered seller destination").unwrap();
            assert!(invoke(&main, "estate_transfer", target(&gateway), local).is_err());
            assert_eq!(std::fs::read(&zip).unwrap(), b"tampered seller destination");
            let staged_zip = private_stage.join("payload/estate.zip");
            std::fs::write(&staged_zip, b"tampered reviewed ZIP").unwrap();
            assert_eq!(
                invoke(&main, "estate_transfer", target(&gateway), local).unwrap_err()["code"],
                "STALE_GENERATION"
            );
            std::fs::write(staged_zip, original).unwrap();
            assert_eq!(
                invoke(
                    &main,
                    "estate_review_accept",
                    json!({"current":current}),
                    local
                )
                .unwrap_err()["code"],
                "STALE_GENERATION"
            );
            exercise_retention();
            if let Ok(endpoint) = std::env::var("VZ_ESTATE_BUCKET_TEST_ENDPOINT") {
                assert!(endpoint.starts_with("http://127.0.0.1:"));
                let mut args = stage(item("reviewed.csv"));
                args["sampleChoice"] = json!({"mode":"none"});
                let bucket_pack = invoke(&main, "estate_stage_review", bind(args), local).unwrap();
                let bucket_current = &bucket_pack["current"];
                invoke(
                    &main,
                    "estate_review_accept",
                    json!({"current":bucket_current}),
                    local,
                )
                .unwrap();
                let args = json!({
                    "current":bucket_current,
                    "target":{"kind":"bucket","endpoint":endpoint,"bucket":"estate-c3-fixture","region":"us-east-1"},
                });
                let pack_id = bucket_current["pack_id"].as_str().unwrap();
                let private = review_root
                    .join(pack_id)
                    .join(bucket_current["generation"].as_str().unwrap());
                if std::env::var_os("VZ_ESTATE_BUCKET_PRESEED_FIXTURE").is_some() {
                    let key = format!("{endpoint}/estate-c3-fixture/vz/{pack_id}/estate.zip");
                    let bytes = std::fs::read(private.join("payload/estate.zip")).unwrap();
                    let hash = bucket_pack["review"]["estate"]["zip"]["sha256"]
                        .as_str()
                        .unwrap();
                    vz_pack::with_preseeded_bucket_fixture(&key, hash, bytes, || {
                        for _ in 0..2 {
                            assert!(invoke(&main, "estate_transfer", args.clone(), local).is_err());
                        }
                    });
                }
                let receipt = invoke(&main, "estate_transfer", args.clone(), local).unwrap();
                assert_eq!(
                    receipt["key"].as_str().unwrap(),
                    format!(
                        "vz/{}/estate.zip",
                        bucket_current["pack_id"].as_str().unwrap()
                    )
                );
                assert_eq!(
                    receipt["sha256"],
                    bucket_pack["review"]["estate"]["zip"]["sha256"]
                );
                for entry in std::fs::read_dir(&private)
                    .unwrap()
                    .map(|entry| entry.unwrap())
                {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("completed-") || name.starts_with("estate-receipt-") {
                        std::fs::remove_file(entry.path()).unwrap();
                    }
                }
                assert_eq!(
                    invoke(&main, "estate_transfer", args, local).unwrap(),
                    receipt
                );
            }
            let args = bind(stage(item("reviewed.csv")));
            let withdrawn = invoke(&main, "estate_stage_review", args.clone(), local).unwrap();
            let current = &withdrawn["current"];
            invoke(
                &main,
                "estate_review_accept",
                json!({"current":current}),
                local,
            )
            .unwrap();
            invoke(
                &main,
                "estate_withdraw_authority",
                json!({
                    "generation":generation, "revision":args["authorityRevision"],
                }),
                local,
            )
            .unwrap();
            assert!(review_authority(&args).is_err());
            assert_eq!(
                invoke(
                    &main,
                    "estate_transfer",
                    json!({
                        "current":current, "target":{"kind":"gateway","gateway_source":&gateway},
                    }),
                    local
                )
                .unwrap_err()["code"],
                "STALE_GENERATION"
            );
        }
        assert_eq!(
            invoke(
                &main,
                "estate_scan_cancel",
                json!({ "job": missing }),
                local
            )
            .unwrap(),
            false
        );
        std::fs::write(source.join("empty.csv"), "name,value").unwrap();
        let changed = invoke(
            &main,
            "estate_inventory_page",
            json!({ "generation": start["generation"], "cursor": null, "filters": {} }),
            local,
        )
        .unwrap();
        assert_eq!(changed["roots"][0]["state"], "incomplete");
        assert_eq!(changed["roots"][0]["reason"], "source_changed");
        assert_eq!(
            invoke(&main, "estate_scan_page", report_args, local).unwrap()["state"],
            "stale"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let archive_root = base.join("archive-fixture");
        std::fs::create_dir(&archive_root).unwrap();
        std::fs::write(archive_root.join("note.txt"), "Unrelated note").unwrap();
        std::fs::write(
            archive_root.join("malformed.mbox"),
            b"From a@example.test Sat Dec  5 10:00:00 2026\nSubject: First\n\nBody\n\nFrom a@example.test Sat Dec  5 11:00:00 2026\nSubject: Invalid UTF-8\n\n\xff\n\nFrom a@example.test Sat Dec  5 12:00:00 2026\nSubject: Last\n\nBody\n",
        )
        .unwrap();
        {
            use std::io::Write;
            let mut archive = std::fs::File::create(archive_root.join("mail.MBOX")).unwrap();
            archive.write_all(b"From a@example.test Sat Dec  5 10:00:00 2026\nSubject: First\n\nBody\n\nFrom a@example.test Sat Dec  5 11:00:00 2026\nSubject: Oversized\n\n").unwrap();
            for _ in 0..=vz_core::estate_mail::MAX_MESSAGE_BYTES / 65536 {
                archive.write_all(&[b'x'; 65536]).unwrap();
            }
            archive
                .write_all(
                    b"\n\nFrom a@example.test Sat Dec  5 12:00:00 2026\nSubject: Last\n\nBody\n",
                )
                .unwrap();
        }
        let archive = invoke(
            &main,
            "estate_inventory_start",
            json!({ "roots": [&archive_root] }),
            local,
        )
        .unwrap();
        let archive_page = loop {
            let page = invoke(
                &main,
                "estate_inventory_page",
                json!({
                    "generation": archive["generation"], "cursor": null, "filters": {},
                }),
                local,
            )
            .unwrap();
            if page["roots"][0]["state"] != "pending"
                && app.state::<EstateJobs>().current.lock().unwrap().is_none()
            {
                assert_eq!(page["roots"][0]["state"], "complete");
                assert_eq!(page["roots"][0]["walk"], "complete");
                assert_eq!(page["totals"]["physical_files"], 3);
                assert_eq!(
                    page["totals"]["physical_bytes"],
                    std::fs::read_dir(&archive_root)
                        .unwrap()
                        .map(|entry| entry.unwrap().metadata().unwrap().len())
                        .sum::<u64>()
                );
                assert_eq!(page["totals"]["messages"], 6);
                break page;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let store = vz_pack::review_store::ReviewStore::open_estate(&review_root, false).unwrap();
        let worker = vz_core::worker::executable().unwrap();
        let generation = archive["generation"].as_str().unwrap().parse().unwrap();
        let project = |row: &Value| {
            store.estate_item_projection(
                generation,
                row["item_id"].as_i64().unwrap(),
                row["source_revision"].as_str().unwrap(),
                worker.clone(),
                None,
                &|| Ok(()),
            )
        };
        let rows = archive_page["rows"].as_array().unwrap();
        for (file, excluded_status) in [("mail.MBOX", "limit"), ("malformed.mbox", "malformed")] {
            let messages: Vec<_> = rows
                .iter()
                .filter(|row| row["kind"] == "message" && row["source_path"] == file)
                .collect();
            assert_eq!(messages.len(), 3);
            assert_eq!(messages[0]["status"], "extracted");
            assert_eq!(messages[1]["status"], excluded_status);
            assert_eq!(messages[2]["status"], "extracted");
            for (index, subject) in [(0, "First"), (2, "Last")] {
                assert!(project(messages[index]).unwrap().units.iter().any(|unit| {
                    unit.location == "mail/header/Subject/1" && unit.value == subject
                }));
            }
            assert_eq!(
                project(messages[1]).unwrap_err().to_string(),
                "Inventory item is excluded"
            );
            assert!(archive_page["traversals"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| {
                    part["item_id"] == messages[1]["item_id"] && part["walk"] == "incomplete"
                }));
        }
        let note = rows
            .iter()
            .find(|row| row["relative_path"] == "note.txt")
            .unwrap();
        assert_eq!(project(note).unwrap().units[0].value, "Unrelated note");
        std::fs::write(
            archive_root.join("note.txt"),
            "Replaced note in the same root",
        )
        .unwrap();
        assert_eq!(
            project(note).unwrap_err().downcast_ref::<ListingError>(),
            Some(&ListingError::StaleGeneration)
        );
        let message = rows
            .iter()
            .find(|row| row["kind"] == "message" && row["status"] == "extracted")
            .unwrap();
        assert_eq!(
            project(message).unwrap_err().downcast_ref::<ListingError>(),
            Some(&ListingError::StaleGeneration)
        );

        assert_estate_pdf_ocr_readback(&base, &store, worker);
        let more = base.join("cancel-fixture");
        std::fs::create_dir(&more).unwrap();
        for index in 0..64 {
            std::fs::write(
                more.join(format!("{index}.eml")),
                "Subject: Fixture\n\nBody\n",
            )
            .unwrap();
        }
        let started = loop {
            if app.state::<EstateJobs>().current.lock().unwrap().is_none() {
                break invoke(
                    &main,
                    "estate_inventory_start",
                    json!({ "roots": [&more] }),
                    local,
                )
                .unwrap();
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            invoke(
                &main,
                "estate_inventory_cancel",
                json!({ "job": started["job"] }),
                local
            )
            .unwrap(),
            true
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let page = invoke(
                &main,
                "estate_inventory_page",
                json!({
                    "generation": started["generation"], "cursor": null, "filters": {},
                }),
                local,
            )
            .unwrap();
            if page["roots"][0]["state"] != "pending" {
                assert_eq!(page["roots"][0]["state"], "incomplete");
                assert_eq!(page["roots"][0]["reason"], "interrupted");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cancelled inventory did not stop"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

#[tauri::command]
async fn estate_authority_scope<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: uuid::Uuid,
    item_ids: std::collections::BTreeSet<i64>,
    document_ref: std::path::PathBuf,
) -> Result<
    vz_pack::estate_authority::EstateAuthorityScope,
    vz_pack::listing_commands::ListingFailure,
> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_authority_scope(
            policy,
            store,
            generation,
            &item_ids,
            &document_ref,
        )
    })
    .await
}

#[tauri::command]
async fn estate_review_authority<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: uuid::Uuid,
    mandate: vz_pack::estate_authority::EstateMandateV1<uuid::Uuid>,
    custody_records: Vec<vz_pack::estate_authority::EstateCustodyEntry<usize>>,
    inputs: vz_pack::estate_authority::EstateReviewInputs,
) -> Result<
    vz_pack::estate_authority::EstateAuthorityReview,
    vz_pack::listing_commands::ListingFailure,
> {
    with_estate_review(app.clone(), move |policy, store| {
        let runtime = estate_scan_runtime(&app)?;
        vz_pack::listing_commands::estate_review_authority(
            policy,
            store,
            generation,
            mandate,
            custody_records,
            &inputs,
            &runtime,
        )
    })
    .await
}

#[tauri::command]
async fn estate_withdraw_authority<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: uuid::Uuid,
    revision: vz_pack::review::Sha256,
) -> Result<(), vz_pack::listing_commands::ListingFailure> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_withdraw_authority(policy, store, generation, &revision)
    })
    .await
}

#[tauri::command]
async fn estate_stage_review<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: uuid::Uuid,
    selection: vz_pack::estate_pack::EstateSelection,
    card_edits: vz_pack::estate_pack::CardEdits,
    sample_choice: Option<vz_pack::estate_pack::SampleChoice>,
    authority_revision: Option<vz_pack::review::Sha256>,
) -> Result<
    vz_pack::listing_commands::EstateReviewReference,
    vz_pack::listing_commands::ListingFailure,
> {
    use tauri::Manager;
    use vz_pack::listing_commands;
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    let store = estate_store(&app, false).map_err(estate_failure)?;
    let context = (|| -> anyhow::Result<_> {
        Ok(vz_pack::review_build::EstateBuildContext {
            worker: vz_core::worker::executable()?,
            scanner_resource: estate_scan_runtime(&app)?,
            pdfium: app
                .path()
                .resource_dir()
                .ok()
                .map(|dir| dir.join("assets/pdfium/lib/libpdfium.dylib")),
        })
    })()
    .map_err(estate_failure)?;
    let jobs = app.state::<EstateJobs>();
    let cancel = tokio_util::sync::CancellationToken::new();
    let id = uuid::Uuid::new_v4();
    {
        let mut current = jobs.current.lock().unwrap();
        if current.is_some() {
            return Err(listing_commands::ListingFailure::from(anyhow::anyhow!(
                "An estate job is already running"
            )));
        }
        *current = Some(EstateJob {
            id,
            generation,
            cancel: cancel.clone(),
            kind: EstateJobKind::Stage,
        });
    }
    let cleanup = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        struct Reset<R: tauri::Runtime>(tauri::AppHandle<R>, uuid::Uuid);
        impl<R: tauri::Runtime> Drop for Reset<R> {
            fn drop(&mut self) {
                let jobs = self.0.state::<EstateJobs>();
                let mut current = jobs.current.lock().unwrap();
                if current.as_ref().is_some_and(|job| job.id == self.1) {
                    *current = None;
                }
            }
        }
        let _reset = Reset(cleanup, id);
        let check = || -> anyhow::Result<()> {
            lease.check(policy)?;
            anyhow::ensure!(
                !cancel.is_cancelled(),
                "Estate review preparation cancelled"
            );
            Ok(())
        };
        listing_commands::estate_stage_review(
            policy,
            &store,
            generation,
            vz_pack::estate_authority::EstateReviewInputs {
                selection,
                card_edits,
                sample_choice: sample_choice.unwrap_or_default(),
            },
            authority_revision,
            context,
            &check,
        )
        .map_err(listing_commands::ListingFailure::from)
    })
    .await
    .map_err(|error| estate_failure(error.into()))?
}

#[tauri::command]
fn estate_stage_cancel(
    jobs: tauri::State<'_, EstateJobs>,
    generation: uuid::Uuid,
) -> Result<bool, vz_pack::listing_commands::ListingFailure> {
    let policy = vz_pack::listing_policy::system();
    let lease = estate_policy(policy).map_err(|error| estate_failure(error.into()))?;
    let jobs = jobs.current.lock().unwrap();
    lease
        .check(policy)
        .map_err(|error| estate_failure(error.into()))?;
    if let Some(job) = jobs
        .as_ref()
        .filter(|job| job.generation == generation && job.kind == EstateJobKind::Stage)
    {
        job.cancel.cancel();
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
async fn estate_review_preview<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
    member: usize,
    sample: bool,
) -> Result<vz_pack::listing_commands::EstatePreview, vz_pack::listing_commands::ListingFailure> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_preview(policy, store, &current, member, sample)
    })
    .await
}

#[tauri::command]
async fn estate_review_load<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
) -> Result<
    vz_pack::listing_commands::EstateReviewReference,
    vz_pack::listing_commands::ListingFailure,
> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_load(policy, store, &current)
    })
    .await
}

#[tauri::command]
async fn estate_review_accept<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
) -> Result<vz_pack::review::ListingReview, vz_pack::listing_commands::ListingFailure> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_accept(policy, store, &current)
    })
    .await
}

#[tauri::command]
async fn estate_review_invalidate<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
) -> Result<(), vz_pack::listing_commands::ListingFailure> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_invalidate(policy, store, &current)
    })
    .await
}

#[tauri::command]
async fn estate_transfer<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    current: vz_pack::review_store::CurrentReview,
    target: vz_pack::listing_commands::EstateDestination,
) -> Result<serde_json::Value, vz_pack::listing_commands::ListingFailure> {
    with_estate_review(app, move |policy, store| {
        vz_pack::listing_commands::estate_transfer(policy, store, &current, target)
    })
    .await
}

async fn with_estate_review<R: tauri::Runtime, T: Send + 'static>(
    app: tauri::AppHandle<R>,
    run: impl FnOnce(
            &vz_pack::listing_policy::ListingPolicy,
            &vz_pack::review_store::ReviewStore,
        ) -> anyhow::Result<T>
        + Send
        + 'static,
) -> Result<T, vz_pack::listing_commands::ListingFailure> {
    tauri::async_runtime::spawn_blocking(move || {
        let use_review = || -> anyhow::Result<T> {
            let policy = vz_pack::listing_policy::system();
            #[cfg(test)]
            let state = tauri::Manager::state::<EstateJobs>(&app);
            #[cfg(test)]
            let override_policy = state.review_policy.lock().unwrap();
            #[cfg(test)]
            let policy = override_policy.as_ref().unwrap_or(policy);
            let lease = estate_policy(policy)?;
            lease.check(policy)?;
            let store = estate_store(&app, false)?;
            run(policy, &store)
        };
        use_review().map_err(vz_pack::listing_commands::ListingFailure::from)
    })
    .await
    .map_err(|error| estate_failure(error.into()))?
}

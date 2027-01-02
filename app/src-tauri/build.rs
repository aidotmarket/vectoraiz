const COMMANDS: &[&str] = &[
    "open_product_page",
    "third_party_notices",
    "self_test",
    "models_status",
    "models_download",
    "models_cancel",
    "models_import",
    "answer_add",
    "answer_switch",
    "answer_turn_off",
    "delete_unused_model",
    "pipeline_index",
    "pipeline_search",
    "pipeline_ask",
    "cloud_status",
    "listing_status",
    "listing_review",
    "listing_sources",
    "listing_rebuild",
    "listing_invalidate",
    "estate_inventory_start",
    "estate_inventory_page",
    "estate_inventory_cancel",
    "pii_pick_folder",
    "pii_pick_files",
    "pii_pick_output_folder",
    "pii_resolve_paths",
    "pii_list_sources",
    "ai_control_start",
    "ai_control_status",
    "ai_control_respond",
    "ai_control_disconnect",
    "ai_control_sync_state",
    "ai_control_action_result",
    "pii_prepare_ai_handoff",
    "pii_load_ai_handoff",
    "pii_scrub_preview",
    "pii_scrub_run",
    "pii_scrub_cancel",
    "pii_scrub_receipt",
    "library_files",
    "file_preview",
    "catalog_runs",
    "catalog_files",
    "catalog_file_history",
    "catalog_add_note",
    "catalog_set_tag",
    "catalog_sweep",
    "catalog_verify_folder",
    "cleaned_outputs_list",
    "cleaned_outputs_remove",
    "clean_file_preview",
    "reveal_in_finder",
    "estate_scan_start",
    "estate_scan_page",
    "estate_scan_cancel",
    "estate_authority_scope",
    "estate_review_authority",
    "estate_withdraw_authority",
    "estate_stage_review",
    "estate_stage_cancel",
    "estate_review_preview",
    "estate_review_accept",
    "estate_review_load",
    "estate_review_invalidate",
    "estate_transfer",
    "app_status",
    "app_disclosure",
    "app_connect_claude",
    "app_connect_other",
    "app_confirm",
    "app_test_connection",
    "app_disconnect",
    "app_path_set",
    "app_access_retry",
    "app_show_extension",
    "api_key_disclosure",
    "api_key_confirm",
    "api_key_set",
    "api_key_stop",
    "api_key_cleanup_retry",
    "answer_path_set",
    "update_check",
    "update_install",
];

// Generate Tauri's required placeholder icon as a build input only.
// No image asset or installer is published by the scaffold.
fn main() {
    let png: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 32, 8,
        6, 0, 0, 0, 115, 122, 122, 244, 0, 0, 0, 47, 73, 68, 65, 84, 120, 156, 237, 206, 33, 1, 0,
        0, 8, 3, 48, 146, 146, 154, 20, 148, 128, 24, 55, 19, 243, 171, 222, 185, 164, 18, 16, 16,
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 72, 7, 30, 20, 135, 108, 181, 23, 26, 90,
        52, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let generated = std::path::Path::new("gen");
    std::fs::create_dir_all(generated).expect("create generated assets");
    std::fs::write(generated.join("icon.png"), png).expect("write build icon");
    // Keep the real invoke handler, generated permissions and enabled capability
    // aligned. Frontend mocks cannot detect a command rejected by Tauri's ACL.
    let desktop = include_str!("src/desktop.rs");
    let capability: serde_json::Value =
        serde_json::from_str(include_str!("capabilities/self-test.json")).expect("capability JSON");
    let handler = desktop
        .split("tauri::generate_handler![")
        .nth(1)
        .expect("desktop invoke handler")
        .split(']')
        .next()
        .unwrap();
    for command in handler.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        assert!(
            COMMANDS.contains(&command),
            "registered command {command} missing from AppManifest"
        );
        let permission = format!("allow-{}", command.replace('_', "-"));
        assert!(
            capability["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == &permission),
            "registered command {command} missing capability {permission}"
        );
    }
    println!("cargo:rerun-if-changed=src/desktop.rs");
    println!("cargo:rerun-if-changed=capabilities/self-test.json");
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("failed to build Tauri app");
}

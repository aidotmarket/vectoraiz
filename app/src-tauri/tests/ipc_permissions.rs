pub(crate) fn test_context() -> tauri::Context<tauri::test::MockRuntime> {
    tauri::generate_context!()
}

#[test]
fn ipc_permissions_allow_only_pipeline_commands_in_the_local_main_window() {
    // Resolve the production, build-generated ACL directly. Even MockRuntime
    // window construction and get_ipc_response can wait on runtime callbacks;
    // permission checks need neither a window nor an unbounded channel receive.
    let mut context = test_context();
    let authority = context.runtime_authority_mut();
    let local = tauri::ipc::Origin::Local;
    let remote = tauri::ipc::Origin::Remote {
        url: "https://example.com".parse().unwrap(),
    };
    for command in [
        "open_product_page",
        "third_party_notices",
        "self_test",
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
        "models_status",
        "models_download",
        "models_cancel",
        "models_import",
        "answer_add",
        "answer_switch",
        "answer_turn_off",
        "delete_unused_model",
    ] {
        assert!(
            authority
                .resolve_access(command, "main", "main", &local)
                .is_some(),
            "{command} must be allowed in the local main window"
        );
        assert!(
            authority
                .resolve_access(command, "other", "other", &local)
                .is_none(),
            "{command} must be denied in other windows"
        );
        assert!(
            authority
                .resolve_access(command, "main", "main", &remote)
                .is_none(),
            "{command} must be denied for remote origins"
        );
    }
    for command in [
        "plugin:app|version",
        "plugin:fs|read_file",
        "unknown_command",
    ] {
        assert!(
            authority
                .resolve_access(command, "main", "main", &local)
                .is_none(),
            "{command} must not acquire a permission"
        );
    }
    assert_eq!(vz_core::self_test().status, "OK");
}

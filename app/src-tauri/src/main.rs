#[cfg(all(feature = "ui-test", not(debug_assertions)))]
compile_error!("ui-test is restricted to debug builds");

#[cfg(any(test, feature = "smoke-test"))]
mod a9_test_hook;
mod bundled_library;
#[cfg_attr(test, allow(dead_code))]
mod cloud;
mod desktop_pipeline;
mod local_time;
#[cfg_attr(test, allow(dead_code))]
mod mcp_apps;
#[cfg_attr(test, allow(dead_code))]
mod mcp_channel;
#[cfg(test)]
mod mcp_tests;
#[cfg_attr(test, allow(dead_code))]
mod mcp_tools;
#[cfg_attr(test, allow(dead_code))]
mod models;
mod notices;
#[cfg_attr(test, allow(dead_code))]
mod settings;

#[cfg(any(not(test), target_os = "macos"))]
#[cfg_attr(test, allow(dead_code))]
mod desktop;

#[cfg(not(test))]
fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--build-info")
    {
        let features = [
            ("custom-protocol", cfg!(feature = "custom-protocol")),
            (
                "listing-preview-test-switch",
                cfg!(feature = "listing-preview-test-switch"),
            ),
            ("smoke-test", cfg!(feature = "smoke-test")),
            ("ui-test", cfg!(feature = "ui-test")),
        ]
        .into_iter()
        .filter_map(|(name, enabled)| enabled.then_some(name))
        .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "debug_assertions": cfg!(debug_assertions),
                "features": features,
            })
        );
        return;
    }
    desktop::run();
}

#[cfg(test)]
fn test_context() -> tauri::Context<tauri::test::MockRuntime> {
    tauri::generate_context!()
}

#[cfg(test)]
mod tests {
    #[test]
    fn ipc_permissions_allow_only_pipeline_commands_in_the_local_main_window() {
        // Resolve the production, build-generated ACL directly. Even MockRuntime
        // window construction and get_ipc_response can wait on runtime callbacks;
        // permission checks need neither a window nor an unbounded channel receive.
        let mut context = super::test_context();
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
            "pii_prepare_ai_handoff",
            "pii_load_ai_handoff",
            "pii_scrub_preview",
            "pii_scrub_run",
            "pii_scrub_cancel",
            "pii_scrub_receipt",
            "library_files",
            "file_preview",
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
}

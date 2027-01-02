#[cfg(all(feature = "ui-test", not(debug_assertions)))]
compile_error!("ui-test is restricted to debug builds");

#[cfg(any(test, feature = "smoke-test"))]
mod a9_test_hook;
mod bundled_library;
#[cfg(any(not(test), target_os = "macos"))]
mod catalog;
#[cfg(any(not(test), target_os = "macos"))]
mod cleaned_outputs;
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
#[path = "../tests/ipc_permissions.rs"]
mod tests;
#[cfg(test)]
use tests::test_context;

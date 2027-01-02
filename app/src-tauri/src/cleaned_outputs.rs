use crate::desktop::private_paths;
use std::path::{Path, PathBuf};
use tauri::{Manager, Runtime};
use vz_pack::pii_scrub::cleaned_outputs as registry;

pub(crate) fn registry_home<R: Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(home) = app.try_state::<TestHome>() {
        return Ok(home.0.clone());
    }
    app.path()
        .home_dir()
        .map_err(|_| "Home directory unavailable".into())
}

#[cfg(test)]
pub(crate) struct TestHome(pub PathBuf);

const UNAVAILABLE: &str = "Cleaned outputs unavailable";

#[tauri::command]
pub(crate) fn cleaned_outputs_list<R: Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<Vec<registry::Tracked>, String> {
    registry::list(&registry_home(&app)?).map_err(|_| UNAVAILABLE.into())
}

#[tauri::command]
pub(crate) fn cleaned_outputs_remove<R: Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
) -> Result<(), String> {
    registry::remove(&registry_home(&app)?, &id).map_err(|_| UNAVAILABLE.into())
}

#[tauri::command]
pub(crate) async fn clean_file_preview<R: Runtime>(
    app: tauri::AppHandle<R>,
    batch_id: String,
    relative_path: PathBuf,
    sheet: Option<usize>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<serde_json::Value, String> {
    let home = registry_home(&app)?;
    let private = private_paths(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        registry::preview(
            &home,
            &batch_id,
            &relative_path,
            &private,
            sheet,
            offset.unwrap_or_default(),
            limit.unwrap_or(50_000),
        )
    })
    .await
    .map_err(|_| "Preview unavailable")?
    .map_err(|_| "Cleaned file unavailable".into())
}

#[tauri::command]
pub(crate) fn reveal_in_finder<R: Runtime>(
    app: tauri::AppHandle<R>,
    batch_id: String,
) -> Result<(), String> {
    reveal(&registry_home(&app)?, &batch_id)
}

fn reveal(home: &Path, id: &str) -> Result<(), String> {
    let folder = registry::folder(home, id).map_err(|_| "Cleaned output unavailable")?;
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/open")
            .arg("-a")
            .arg("Finder")
            .arg(folder)
            .status()
            .map_err(|_| "Could not open Finder")?;
        if status.success() {
            Ok(())
        } else {
            Err("Could not open Finder".into())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = folder;
        Err("Finder is unavailable on this platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, MetadataExt},
        sync::atomic::AtomicBool,
    };
    use vz_pack::pii_scrub::{self, PiiScrubPolicy};

    fn fixture(home: &Path) -> PathBuf {
        let input = home.join("source");
        fs::create_dir(&input).unwrap();
        fs::write(
            input.join("notes.txt"),
            "hello private@example.org confidential",
        )
        .unwrap();
        let output = home.join("clean");
        let policy = PiiScrubPolicy {
            blocklist_terms: vec!["confidential".into()],
            ..Default::default()
        };
        let plan = pii_scrub::preview(&[input], &output, policy, &[]).unwrap();
        let roots = plan.preview.resolved_source_roots.clone();
        let receipt = plan.run("batch".into(), &AtomicBool::new(false), &mut |_| {});
        assert!(receipt.zero_leak_readback_passed);
        registry::record(home, "batch", output.clone(), roots, &receipt).unwrap();
        output
    }

    #[test]
    fn cleaned_output_persists_only_metadata_and_removal_preserves_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let output = fixture(&home);
        let dir = home.join(".vectoraiz");
        let file = dir.join("cleaned-outputs.json");
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&file), 0o600);
        let json = fs::read_to_string(&file).unwrap();
        for secret in [
            "private@example.org",
            "confidential",
            "blocklist_terms",
            "sample_diffs",
            "exists",
        ] {
            assert!(!json.contains(secret));
        }
        let batches = registry::list(&home).unwrap();
        assert_eq!(batches.len(), 1);
        assert!(batches[0].exists);
        assert_eq!(batches[0].batch.output_folder, output);
        let inode = fs::metadata(&file).unwrap().ino();
        registry::remove(&home, "batch").unwrap();
        assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
        assert!(registry::list(&home).unwrap().is_empty());
        assert!(output.join("notes-cleaned.txt").is_file());
    }

    #[test]
    fn cleaned_output_rejects_unsafe_registry() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        fixture(&home);
        let file = home.join(".vectoraiz/cleaned-outputs.json");
        let other = home.join("other");
        fs::rename(&file, &other).unwrap();
        symlink(&other, &file).unwrap();
        assert!(registry::list(&home).is_err());
        assert!(registry::remove(&home, "batch").is_err());
        fs::remove_file(&file).unwrap();
        fs::rename(&other, &file).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(1_048_577)
            .unwrap();
        assert!(registry::list(&home).is_err());
    }

    #[test]
    fn cleaned_output_preview_and_finder_require_live_tracked_paths() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let output = fixture(&home);
        let preview =
            |id: &str, path: &str| registry::preview(&home, id, Path::new(path), &[], None, 0, 100);
        let value = preview("batch", "notes-cleaned.txt").unwrap();
        assert!(value["text"].as_str().unwrap().starts_with("hello"));
        assert!(preview("unknown", "notes-cleaned.txt").is_err());
        assert!(reveal(&home, "unknown").is_err());
        symlink(home.join("source"), output.join("link")).unwrap();
        symlink(home.join("source/notes.txt"), output.join("file.txt")).unwrap();
        for path in [
            "../source/notes.txt",
            "/etc/passwd",
            "link/notes.txt",
            "file.txt",
            "",
        ] {
            assert!(preview("batch", path).is_err());
        }
        fs::remove_dir_all(&output).unwrap();
        assert!(!registry::list(&home).unwrap()[0].exists);
        assert!(reveal(&home, "batch").is_err());
        symlink(home.join("source"), &output).unwrap();
        assert!(reveal(&home, "batch").is_err());
        assert!(preview("batch", "notes.txt").is_err());
    }
}

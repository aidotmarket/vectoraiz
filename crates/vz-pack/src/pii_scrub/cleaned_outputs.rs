//! Only verified export metadata crosses the persistence boundary.
use super::{handoff, library, open_preview_source, ScrubProvenanceReceipt};
use anyhow::{ensure, Context, Result};
use rustix::fs::{openat, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Mutex,
};
use vz_core::estate_inventory::{open_inventory_source, validate_root_path};

const NAME: &str = "cleaned-outputs.json";
const MAX_BYTES: u64 = 1024 * 1024;
// Serialize read-modify-write within the desktop process. The AI socket
// already holds the directory lock for its lifetime.
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    pub id: String,
    pub output_folder: PathBuf,
    source_roots: Vec<String>,
    completed_at: String,
    files_processed: u64,
    files_skipped: u64,
    tokens_replaced_by_kind: BTreeMap<String, u64>,
    pub(super) policy_mode: String,
    #[serde(default)]
    pub(super) kept_columns_count: u64,
    #[serde(default)]
    pub allowlist_terms_count: Option<u64>,
    #[serde(default)]
    verification_scope: String,
    scrub_receipt_sha256: String,
    pub(super) output_manifest_sha256: String,
}

#[derive(Serialize)]
pub struct Tracked {
    #[serde(flatten)]
    pub batch: Batch,
    pub exists: bool,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VerifiedExport {
    pub batch_id: String,
    pub output_folder: PathBuf,
    pub output_manifest_sha256: String,
    pub scrub_receipt_sha256: String,
    pub verification_scope: String,
    pub kept_columns_count: u64,
    pub allowlist_terms_count: Option<u64>,
}

impl Batch {
    pub fn eligible_for_ai_search(&self) -> bool {
        self.verification_scope == "readback_passed"
            && self.kept_columns_count == 0
            && self.allowlist_terms_count == Some(0)
    }

    fn available(&self) -> bool {
        open_inventory_source(&self.output_folder, true, None).is_ok()
    }
}

fn read(dir: &File) -> Result<Vec<Batch>> {
    let file = match openat(
        dir,
        NAME,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == dir.metadata()?.uid()
            && meta.mode() & 0o777 == 0o600
            && meta.nlink() == 1,
        "Unsafe cleaned outputs registry"
    );
    ensure!(
        meta.len() <= MAX_BYTES,
        "Cleaned outputs registry too large"
    );
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Cleaned outputs registry too large"
    );
    let batches: Vec<Batch> = serde_json::from_slice(&bytes)?;
    for batch in &batches {
        validate_root_path(&batch.output_folder)?;
        ensure!(
            batch.output_folder.parent().is_some(),
            "Invalid output folder"
        );
    }
    Ok(batches)
}

fn update(home: &Path, change: impl FnOnce(&mut Vec<Batch>)) -> Result<()> {
    let _guard = WRITER
        .lock()
        .map_err(|_| anyhow::anyhow!("Registry unavailable"))?;
    let dir = handoff::directory(home, true)?.context("Registry unavailable")?;
    let mut batches = read(&dir)?;
    change(&mut batches);
    let bytes = serde_json::to_vec(&batches)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Cleaned outputs registry full"
    );
    handoff::write_private(&dir, NAME, &bytes)
}

pub fn record(
    home: &Path,
    id: &str,
    output_folder: PathBuf,
    source_roots: Vec<String>,
    receipt: &ScrubProvenanceReceipt,
) -> Result<()> {
    if receipt.status != "done" || !receipt.zero_leak_readback_passed {
        return Ok(());
    }
    let batch = Batch {
        id: id.into(),
        output_folder,
        source_roots,
        completed_at: receipt.completed_at.clone(),
        files_processed: receipt.files_processed,
        files_skipped: receipt.files_skipped,
        tokens_replaced_by_kind: receipt.tokens_replaced_by_kind.clone(),
        policy_mode: receipt.policy_mode.clone(),
        kept_columns_count: receipt.kept_columns_count,
        allowlist_terms_count: receipt.allowlist_terms_count,
        verification_scope: receipt.verification_scope.clone(),
        scrub_receipt_sha256: receipt.scrub_receipt_sha256.clone(),
        output_manifest_sha256: receipt.output_manifest_sha256.clone(),
    };
    ensure!(batch.available(), "Output folder unavailable");
    update(home, |batches| {
        batches.retain(|old| old.id != id && old.output_folder != batch.output_folder);
        batches.insert(0, batch);
    })
}

pub fn remove(home: &Path, id: &str) -> Result<()> {
    update(home, |batches| batches.retain(|batch| batch.id != id))
}

pub fn list(home: &Path) -> Result<Vec<Tracked>> {
    let Some(dir) = handoff::directory(home, false)? else {
        return Ok(Vec::new());
    };
    Ok(read(&dir)?
        .into_iter()
        .map(|batch| Tracked {
            exists: batch.available(),
            batch,
        })
        .collect())
}

pub fn verified_export_for_folder(home: &Path, folder: &Path) -> Option<VerifiedExport> {
    let dir = handoff::directory(home, false).ok()??;
    let mut matches = read(&dir)
        .ok()?
        .into_iter()
        .filter(|batch| batch.output_folder == folder);
    let batch = matches.next()?;
    if matches.next().is_some() || !batch.eligible_for_ai_search() || !batch.available() {
        return None;
    }
    Some(VerifiedExport {
        batch_id: batch.id,
        output_folder: batch.output_folder,
        output_manifest_sha256: batch.output_manifest_sha256,
        scrub_receipt_sha256: batch.scrub_receipt_sha256,
        verification_scope: batch.verification_scope,
        kept_columns_count: batch.kept_columns_count,
        allowlist_terms_count: batch.allowlist_terms_count,
    })
}

pub fn summary(home: &Path) -> Result<Vec<serde_json::Value>> {
    Ok(list(home)?.into_iter().map(|Tracked { batch, exists }| serde_json::json!({
        "id": batch.id, "output_folder": batch.output_folder, "completed_at": batch.completed_at,
        "files_processed": batch.files_processed, "kept_columns_count": batch.kept_columns_count,
        "allowlist_terms_count": batch.allowlist_terms_count,
        "verification_scope": batch.verification_scope, "policy_mode": batch.policy_mode, "exists": exists
    })).collect())
}

pub fn folder(home: &Path, id: &str) -> Result<PathBuf> {
    let dir = handoff::directory(home, false)?.context("Unknown output")?;
    let batch = read(&dir)?
        .into_iter()
        .find(|batch| batch.id == id)
        .context("Unknown output")?;
    ensure!(batch.available(), "Output folder unavailable");
    Ok(batch.output_folder)
}

pub fn preview(
    home: &Path,
    id: &str,
    relative: &Path,
    private: &[PathBuf],
    sheet: Option<usize>,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value> {
    ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
        "Invalid relative path"
    );
    let root = folder(home, id)?;
    let path = root.join(relative);
    let file = open_preview_source(&path, &[root], private)?;
    Ok(library::preview_opened(
        &path,
        file,
        sheet.map(library::Sheet::Index),
        offset,
        limit,
    ))
}

//! Candidate folder scans with explicit per-file outcomes.
use crate::{
    engine::Engines,
    generation_seal::{self, Seal, Unavailable},
    pipeline::{chunk, sha256, Document},
    storage::{Hit, State},
    worker,
};
use anyhow::{bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Debug, Serialize)]
pub struct SkippedFolder {
    #[serde(serialize_with = "serialize_folder_path")]
    pub path: PathBuf,
    pub reason: &'static str,
    pub previously_indexed_removed: usize,
}

fn serialize_folder_path<S: serde::Serializer>(
    path: &Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&path.display())
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Progress {
    pub completed: usize,
    pub failed: usize,
    pub infrastructure_failed: usize,
    pub skipped: usize,
    pub total: usize,
    pub failure_examples: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_folders: Vec<SkippedFolder>,
    pub infrastructure_examples: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seal_warnings: Vec<String>,
    pub needs_ocr_pages: Vec<u32>,
    pub path: String,
    pub reason: Option<String>,
}
impl Progress {
    pub(crate) fn count_skipped_folder_removals<'a>(
        &mut self,
        removed: impl IntoIterator<Item = &'a str>,
    ) {
        if self.skipped_folders.is_empty() {
            return;
        }
        for path in removed {
            if let Some(folder) = self.skipped_folders.iter_mut().find(|folder| {
                let path = Path::new(path);
                path != folder.path && path.starts_with(&folder.path)
            }) {
                folder.previously_indexed_removed += 1;
            }
        }
    }

    pub(crate) fn seal_warning(&mut self, path: &Path, error: &std::io::Error) {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        self.seal_warnings
            .push(format!("{name}: could not write generation seal: {error}"));
    }

    pub fn ensure_publishable(&self) -> Result<()> {
        // A completed content-only scan is reviewable even with no searchable
        // documents. Refused candidates still require explicit exclusion to build.
        anyhow::ensure!(
            self.infrastructure_failed == 0,
            "Re-index did not finish: {} indexed, {} skipped, {} failed ({} infrastructure), {} total; {}; Re-index to resume",
            self.completed, self.skipped, self.failed, self.infrastructure_failed, self.total, self.infrastructure_examples.join("; ")
        );
        Ok(())
    }
}

/// Write a complete recipe before exposing its name. An interrupted write leaves
/// only an unreferenced temporary file; retries never validate partial JSON.
pub(crate) fn initialize_recipe(
    root: &Path,
    recipe: &crate::engine::Recipe,
    before_rename: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::{fs, io::Write};
    let path = root.join("recipe.json");
    if path.exists() {
        let stored: crate::engine::Recipe = serde_json::from_slice(&fs::read(path)?)?;
        anyhow::ensure!(
            stored == *recipe,
            "embedding recipe mismatch; re-index required"
        );
        return Ok(());
    }
    let temp = root.join(format!(".recipe-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(recipe)?)?;
        file.sync_all()?;
        drop(file);
        before_rename()?;
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        fs::File::open(root)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Private retry state. Opening an unchanged scan never creates a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScanRow {
    pub doc_id: String,
    pub path: String,
    pub size: u64,
    pub mtime: String,
    pub hash: String,
    pub generation: String,
}
impl ScanRow {
    pub(crate) fn read(db: &rusqlite::Connection, table: &str) -> Result<Vec<Self>> {
        Ok(db
            .prepare(&format!(
                "SELECT doc_id,path,size,mtime,sha256,generation FROM {table} ORDER BY doc_id"
            ))?
            .query_map([], |r| {
                Ok(Self {
                    doc_id: r.get(0)?,
                    path: r.get(1)?,
                    size: r.get(2)?,
                    mtime: r.get(3)?,
                    hash: r.get(4)?,
                    generation: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub(crate) fn put(&self, db: &rusqlite::Connection) -> Result<()> {
        db.execute("INSERT INTO documents VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(doc_id) DO UPDATE SET path=excluded.path,size=excluded.size,mtime=excluded.mtime,sha256=excluded.sha256,generation=excluded.generation",
            params![self.doc_id,self.path,self.size,self.mtime,self.hash,self.generation])?;
        Ok(())
    }
}
pub(crate) struct ScanWorkspace {
    pub root: std::path::PathBuf,
    pub published_root: std::path::PathBuf,
    published_by_path: std::collections::HashMap<String, ScanRow>,
    baseline_rows: std::collections::HashMap<String, ScanRow>,
    pub state: Option<State>,
    source: String,
    recipe: String,
    reset_before_write: bool,
}
impl ScanWorkspace {
    pub fn new(
        root: &Path,
        published_root: &Path,
        published: Vec<ScanRow>,
        source: &str,
        recipe: &str,
    ) -> Result<Self> {
        let mut reuse = root.join("scan.sqlite").exists();
        if reuse {
            let matches = (|| -> Result<bool> {
                let db = rusqlite::Connection::open_with_flags(
                    root.join("scan.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                Ok(db.query_row(
                    "SELECT source_identity,recipe_id FROM scan_state",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )? == (source.into(), recipe.into()))
            })()
            .unwrap_or(false);
            if !matches {
                reuse = false;
            }
        }
        let state = if reuse {
            Some(State::open_workspace(root, source, recipe)?)
        } else {
            None
        };
        Ok(Self {
            root: root.into(),
            published_root: published_root.into(),
            baseline_rows: published
                .iter()
                .map(|r| (r.path.clone(), r.clone()))
                .collect(),
            published_by_path: published
                .iter()
                .map(|r| (r.path.clone(), r.clone()))
                .collect(),
            state,
            reset_before_write: !reuse && root.join("scan.sqlite").exists(),
            source: source.into(),
            recipe: recipe.into(),
        })
    }
    pub fn initialize(&mut self) -> Result<()> {
        self.writable()?;
        Ok(())
    }
    pub fn matches_published(&self, row: &ScanRow) -> bool {
        self.published_by_path.get(&row.path) == Some(row)
    }
    pub fn set_baseline(&mut self, rows: Vec<ScanRow>) {
        self.baseline_rows = rows.into_iter().map(|r| (r.path.clone(), r)).collect();
    }
    pub fn baseline_paths(&self) -> impl Iterator<Item = &str> {
        self.baseline_rows.keys().map(String::as_str)
    }
    fn writable(&mut self) -> Result<&mut State> {
        if self.state.is_none() {
            if self.reset_before_write {
                std::fs::remove_dir_all(&self.root)?;
            }
            self.state = Some(State::open_workspace(
                &self.root,
                &self.source,
                &self.recipe,
            )?);
        }
        Ok(self.state.as_mut().unwrap())
    }
    pub fn staged(&self) -> Result<Vec<ScanRow>> {
        self.state
            .as_ref()
            .map(|s| ScanRow::read(&s.db, "scan_documents"))
            .unwrap_or_else(|| Ok(vec![]))
    }
    pub fn retain(&self, paths: &HashSet<String>) -> Result<()> {
        if let Some(state) = &self.state {
            for row in self.staged()? {
                if !paths.contains(&row.path) {
                    state
                        .db
                        .execute("DELETE FROM scan_documents WHERE path=?1", [&row.path])?;
                }
            }
            state.recover()?;
        }
        Ok(())
    }
    fn unchanged(&self, path: &str, hash: &str) -> Result<[Option<ScanRow>; 2]> {
        let staged = if let Some(state) = &self.state {
            state.db.query_row("SELECT doc_id,path,size,mtime,sha256,generation FROM scan_documents WHERE path=?1",[path],|r| Ok(ScanRow {doc_id:r.get(0)?,path:r.get(1)?,size:r.get(2)?,mtime:r.get(3)?,hash:r.get(4)?,generation:r.get(5)?})).optional()?
        } else {
            None
        };
        Ok([staged, self.published_by_path.get(path).cloned()]
            .map(|row| row.filter(|row| row.hash == hash)))
    }
}

pub async fn index(
    state: &mut State,
    folder: &Path,
    engines: &Engines,
    assets: &Path,
    progress: impl FnMut(&Progress),
) -> Result<Progress> {
    let location = state.location.clone();
    let result = crate::active_index::scan_candidate(
        &location,
        folder,
        engines,
        assets,
        progress,
        || false,
        crate::active_index::ScanOptions {
            explicit: Some(state),
            flat: true,
            ..Default::default()
        },
    )
    .await;
    let selected = crate::active_index::resolve_state(&location);
    if selected.canonicalize().ok() != state.root.canonicalize().ok() {
        *state = State::open(&location).map_err(|error| {
            error.context(crate::active_index::PublishedFailure("state reopen"))
        })?;
    }
    result
}

/// Everything the publication decision needs; scan writes exist only in a candidate.
#[derive(Default)]
pub(crate) struct ScanOutcome {
    pub completed_walk: bool,
    pub catalog_mismatch: bool,
    pub source: Option<std::path::PathBuf>,
    pub seen: HashSet<String>,
    pub succeeded: HashSet<String>,
    pub failed_content: HashSet<String>,
    pub failed_infrastructure: HashSet<String>,
    pub stats: Progress,
    pub unavailable: bool,
    pub error: Option<anyhow::Error>,
    pub jobs: Vec<(String, String, Option<String>)>,
    pub unchanged: Vec<ScanRow>,
    pub changed: HashSet<String>,
    pub damaged: HashSet<String>,
    pub retain: HashSet<String>,
    pub seal_updates: Vec<(String, Seal)>,
}

pub const CATALOG_MISMATCH: &str =
    "File changed after catalog verification. Use Verify folder in Library.";

/// A file under a tracked root must have an approved digest, including on reuse.
#[derive(Default)]
pub struct VerifiedOutputs {
    pub roots: Vec<PathBuf>,
    pub digests: HashMap<PathBuf, String>,
    pub verified_export: Option<String>,
}

fn snapshot_verified_file(path: &Path, expected: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    let mut source = crate::estate_inventory::open_inventory_source(path, false, None)
        .context(CATALOG_MISMATCH)?;
    let size = source.metadata()?.len();
    let dir = tempfile::tempdir()?;
    let snapshot = dir
        .path()
        .join("source")
        .with_extension(path.extension().unwrap_or_default());
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(&snapshot)?;
    let mut digest = Sha256::new();
    let mut copied = 0;
    let mut buffer = [0; 65536];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        file.write_all(&buffer[..count])?;
        digest.update(&buffer[..count]);
        copied += count as u64;
    }
    file.flush()?;
    anyhow::ensure!(
        copied == size
            && file.metadata()?.len() == copied
            && format!("{:x}", digest.finalize()) == expected,
        CATALOG_MISMATCH
    );
    drop(file);
    Ok((dir, snapshot))
}

#[cfg(test)]
thread_local! {
    static BEFORE_PARSE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn scan(
    state: &mut ScanWorkspace,
    folder: &Path,
    publication_root: &Path,
    engines: &Engines,
    assets: &Path,
    mut progress: impl FnMut(&Progress),
    include_files: Option<Vec<PathBuf>>,
    exclude_files: Vec<PathBuf>,
    verified: Option<VerifiedOutputs>,
    published_snapshot_bound: bool,
) -> Result<ScanOutcome> {
    let folder = folder.to_owned();
    if !folder.is_dir() {
        return Ok(ScanOutcome {
            source: Some(folder),
            unavailable: true,
            error: Some(anyhow::anyhow!("source missing")),
            ..Default::default()
        });
    }
    let selected_paths = |paths: Vec<PathBuf>| -> Result<HashSet<PathBuf>> {
        paths
            .into_iter()
            .map(|path| {
                crate::estate_inventory::validate_root_path(&path)?;
                // Leave the leaf intact for the no-follow open and walk comparisons.
                let name = path.file_name().context("Expected a file name")?;
                let parent = path.parent().context("Expected a parent folder")?;
                let path = parent.canonicalize()?.join(name);
                anyhow::ensure!(path.starts_with(&folder), "File outside selected folder");
                Ok(path)
            })
            .collect()
    };
    let mut included = include_files.map(selected_paths).transpose()?;
    let excluded = selected_paths(exclude_files)?;
    if let Some(paths) = &included {
        anyhow::ensure!(!paths.is_empty(), "No files selected");
        for path in paths {
            crate::estate_inventory::open_inventory_source(path, false, None)?;
        }
    }
    let mut files = Vec::new();
    let mut stats = Progress::default();
    for entry in walk_entries(&folder, true) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if let Some(path) = error.path().filter(|path| {
                    *path != folder
                        && error.io_error().is_some_and(|error| {
                            error.kind() == std::io::ErrorKind::PermissionDenied
                        })
                }) {
                    stats.failed += 1;
                    stats.skipped_folders.push(SkippedFolder {
                        path: path.to_owned(),
                        reason: "permission denied",
                        previously_indexed_removed: 0,
                    });
                    continue;
                }
                return Ok(ScanOutcome {
                    source: Some(folder),
                    unavailable: true,
                    error: Some(
                        anyhow::Error::new(error).context("source unavailable during scan"),
                    ),
                    ..Default::default()
                });
            }
        };
        if entry.file_type().is_file()
            && !excluded.contains(entry.path())
            && included
                .as_mut()
                .is_none_or(|paths| paths.remove(entry.path()))
            && entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "pdf"
                            | "docx"
                            | "xlsx"
                            | "pptx"
                            | "txt"
                            | "md"
                            | "markdown"
                            | "html"
                            | "htm"
                    )
                })
        {
            files.push(entry.into_path());
        }
    }
    anyhow::ensure!(
        included.as_ref().is_none_or(|paths| paths.is_empty()),
        "Selected files unavailable"
    );
    if included.is_some() || !excluded.is_empty() {
        anyhow::ensure!(!files.is_empty(), "No supported files selected");
    }
    files.sort();
    stats.total = files.len() + stats.failed;
    let mut outcome = ScanOutcome {
        completed_walk: true,
        source: Some(folder.clone()),
        ..Default::default()
    };
    let recipe_change = publication_root != state.published_root;
    let generation_directory_error = crate::storage::generation_entries(publication_root)
        .err()
        .filter(|error| error.kind() != std::io::ErrorKind::NotFound);
    let mut keep_staged = HashSet::new();
    let snapshot_required = verified
        .as_ref()
        .is_some_and(|a| a.verified_export.is_some());
    for path in files {
        let path_text = path
            .to_str()
            .context("source path must be UTF-8")?
            .to_owned();
        outcome.seen.insert(path_text.clone());
        stats.path = path_text.clone();
        stats.reason = None;
        stats.needs_ocr_pages.clear();
        let mut unknown = false;
        let mut damaged = false;
        let mut private_unreadable = false;
        let result: Result<bool> = async {
            if let Some(error) = generation_directory_error
                .as_ref()
                .filter(|_| !recipe_change)
            {
                unknown = true;
                outcome.retain.insert(path_text.clone());
                return Err(anyhow::anyhow!("generation directory unavailable: {error}"));
            }
            let source = if snapshot_required {
                crate::estate_inventory::open_inventory_source(&path, false, None)
                    .context(CATALOG_MISMATCH)?
            } else {
                std::fs::File::open(&path).map_err(|e| crate::failures::source_io(e.into()))?
            };
            let metadata = source
                .metadata()
                .map_err(|e| crate::failures::source_io(e.into()))?;
            let mtime = format!("{:?}", metadata.modified()?);
            // Metadata detects candidates; sha256 confirms content, including same-size edits.
            let hash = crate::pipeline::reader_sha256(source)
                .map_err(|e| crate::failures::source_io(e.into()))?;
            if state
                .baseline_rows
                .get(&path_text)
                .is_some_and(|old| old.hash != hash)
            {
                outcome.changed.insert(path_text.clone());
            }
            if let Some(error) = &generation_directory_error {
                if !outcome.changed.contains(&path_text) {
                    outcome.retain.insert(path_text.clone());
                }
                return Err(anyhow::anyhow!("generation directory unavailable: {error}"));
            }
            if let Some(approval) = &verified {
                if (snapshot_required || approval.roots.iter().any(|root| path.starts_with(root)))
                    && approval.digests.get(&path) != Some(&hash)
                {
                    bail!(CATALOG_MISMATCH);
                }
            }
            let [staged, published] = state.unchanged(&path_text, &hash)?;
            let mut staged_error = None;
            for (row, root, staged) in [
                (staged, &state.root, true),
                (published, &state.published_root, false),
            ] {
                let Some(mut row) = row else { continue };
                // Retry workspaces can contain rows from raw or legacy scans.
                if snapshot_required && (staged || !published_snapshot_bound) {
                    continue;
                }
                let reuse = match generation_seal::check(root, &row, &state.recipe) {
                    Ok(reuse) => reuse,
                    Err(Unavailable::Damaged) => {
                        damaged |= !staged;
                        continue;
                    }
                    Err(Unavailable::Unknown(error)) if staged => {
                        staged_error = Some(error);
                        continue;
                    }
                    Err(Unavailable::Unknown(error)) => {
                        unknown = true;
                        outcome.retain.insert(path_text.clone());
                        return Err(anyhow::Error::new(error).context("generation unavailable"));
                    }
                };
                if let Some(update) = reuse.update {
                    if staged {
                        if let Err(error) = update.write(root) {
                            stats.seal_warning(&path, &error);
                        }
                    } else {
                        outcome.seal_updates.push((path_text.clone(), update));
                    }
                }
                stats.needs_ocr_pages = reuse.needs_ocr_pages;
                row.size = metadata.len();
                row.mtime = mtime;
                if staged {
                    let db = &state.state.as_ref().unwrap().db;
                    db.execute(
                        "UPDATE scan_documents SET size=?1,mtime=?2 WHERE path=?3",
                        params![row.size, row.mtime, row.path],
                    )?;
                    keep_staged.insert(path_text.clone());
                } else {
                    outcome.unchanged.push(row);
                }
                return Ok(false);
            }
            if let Some(error) = staged_error.filter(|_| !damaged) {
                if recipe_change {
                    private_unreadable = true;
                } else {
                    unknown = true;
                    outcome.retain.insert(path_text.clone());
                }
                return Err(anyhow::Error::new(error).context("staged generation unavailable"));
            }
            let library = assets.join("pdfium/lib/libpdfium.dylib");
            let snapshot = if snapshot_required {
                Some(snapshot_verified_file(&path, &hash)?)
            } else {
                None
            };
            #[cfg(test)]
            if let Some(replacement) = BEFORE_PARSE.with(|hook| hook.take()) {
                std::fs::rename(replacement, &path)?;
            }
            let pages = worker::run(
                &worker::executable()?,
                &worker::Request {
                    path: snapshot
                        .as_ref()
                        .map_or_else(|| path.clone(), |(_, file)| file.clone()),
                    office: None,
                    projection: None,
                    generation_readback: None,
                    readback: None,
                    pdfium: if path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                    {
                        Some(library.canonicalize().context("PDFium asset missing")?)
                    } else {
                        None
                    },
                },
                Duration::from_secs(
                    if path.extension().is_some_and(|ext| {
                        ["docx", "xlsx", "pptx"]
                            .iter()
                            .any(|kind| ext.eq_ignore_ascii_case(kind))
                    }) {
                        120
                    } else {
                        60
                    },
                ),
            );
            drop(snapshot);
            let pages = pages?;
            if !snapshot_required
                && crate::pipeline::file_sha256(&path)
                    .map_err(|e| crate::failures::source_io(e.into()))?
                    != hash
            {
                return Err(crate::failures::content(
                    "source changed during parsing; retry indexing",
                ));
            }
            let doc_id = sha256(path_text.as_bytes());
            let mut chunks = chunk(&doc_id, &pages);
            if chunks.is_empty() {
                // A PDF can yield no usable text even after platform OCR ran.
                // Keep Page::needs_ocr's platform contract (OCR not attempted)
                // independent from the seller-facing explanation of this failure.
                let reason = if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                    || pages.iter().any(|p| p.needs_ocr)
                {
                    "needs text recognition (OCR)"
                } else {
                    "document has no text"
                };
                return Err(crate::failures::content(reason));
            }
            for chunk in &mut chunks {
                chunk.embedding = engines.vector(&chunk.text, false)?;
            }
            let doc = Document {
                doc_id,
                path: path_text.clone(),
                sha256: hash,
                bytes: metadata.len(),
                pages: pages.len() as u32,
                kind: path.extension().unwrap().to_string_lossy().to_lowercase(),
                needs_ocr_pages: pages
                    .iter()
                    .filter(|p| p.needs_ocr)
                    .map(|p| p.page)
                    .collect(),
                chunks,
            };
            let staged = state.writable()?;
            let (generation, warning) = staged.stage_with_seal_warning(&doc).await?;
            if let Some(error) = warning {
                stats.seal_warning(&path, &error);
            }
            staged.commit(&doc, &mtime, &generation)?;
            stats.needs_ocr_pages = doc.needs_ocr_pages.clone();
            Ok(true)
        }
        .await;
        match result {
            Ok(changed) => {
                outcome.succeeded.insert(path_text.clone());
                if changed {
                    keep_staged.insert(path_text.clone());
                    stats.completed += 1;
                } else {
                    stats.skipped += 1;
                }
                if !stats.needs_ocr_pages.is_empty() {
                    stats.reason = Some(format!(
                        "needs OCR: pages {:?} skipped",
                        stats.needs_ocr_pages
                    ));
                }
                if changed {
                    outcome
                        .jobs
                        .push((path_text.clone(), "done".into(), stats.reason.clone()));
                }
            }
            Err(error) => {
                if error.to_string() == CATALOG_MISMATCH {
                    outcome.catalog_mismatch = true;
                    outcome.changed.insert(path_text.clone());
                }
                stats.failed += 1;
                if damaged {
                    outcome.damaged.insert(path_text.clone());
                }
                // An unknown published generation is retained per R9.
                if !unknown {
                    let candidate_failed =
                        private_unreadable || error.is::<crate::storage::CandidateReadback>();
                    let protects_old_row = candidate_failed
                        && !damaged
                        && !outcome.changed.contains(&path_text)
                        && state.baseline_rows.contains_key(&path_text);
                    // R11 keeps an unchanged old-recipe row on an infrastructure
                    // failure. The failed private row is omitted from keep_staged.
                    if protects_old_row {
                        outcome.retain.insert(path_text.clone());
                    }
                    let content_failure = if candidate_failed {
                        !protects_old_row
                    } else {
                        crate::failures::is_content(&error)
                    };
                    if content_failure {
                        outcome.failed_content.insert(path_text.clone());
                    } else if recipe_change || !protects_old_row {
                        outcome.failed_infrastructure.insert(path_text.clone());
                        stats.infrastructure_failed += 1;
                        if stats.infrastructure_examples.len() < 3 {
                            stats.infrastructure_examples.push(format!(
                                "{}: indexing infrastructure unavailable; re-index to retry",
                                path.strip_prefix(&folder)
                                    .context("source outside selected folder")?
                                    .display()
                            ));
                        }
                    }
                }
                let reason = format!("{error:#}");
                if stats.failure_examples.len() < 3 {
                    let name = path.strip_prefix(&folder).unwrap_or(&path).display();
                    stats.failure_examples.push(format!("{name}: {reason}"));
                }
                stats.reason = Some(reason.clone());
                outcome
                    .jobs
                    .push((path_text.clone(), "failed".into(), Some(reason)));
            }
        }
        progress(&stats);
    }
    state.retain(&keep_staged)?;
    outcome.stats = stats;
    Ok(outcome)
}

/// Both consumers see the same entries and walk errors before applying their
/// own format policy. Search retains its historical handling of a root link.
pub(crate) fn walk_entries(root: &Path, follow_root_link: bool) -> walkdir::IntoIter {
    walkdir::WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(follow_root_link)
        .into_iter()
}
#[derive(Clone, Debug, Serialize)]
pub struct Citation {
    pub number: usize,
    pub doc_id: String,
    pub page: u32,
    pub chunk_id: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct Answer {
    pub text: String,
    pub citations: Vec<Citation>,
}
pub fn ask(
    engines: &Engines,
    question: &str,
    hits: &[Hit],
    mut emit: impl FnMut(&str),
) -> Result<Answer> {
    if hits.is_empty() {
        return Ok(Answer {
            text: "No indexed sources answer this question.".into(),
            citations: vec![],
        });
    }
    let citations = hits
        .iter()
        .enumerate()
        .map(|(i, h)| Citation {
            number: i + 1,
            doc_id: h.chunk.doc_id.clone(),
            page: h.chunk.page,
            chunk_id: h.chunk.chunk_id.clone(),
        })
        .collect::<Vec<_>>();
    let context = hits
        .iter()
        .enumerate()
        .map(|(i, h)| format!("[{}] {}", i + 1, h.chunk.text))
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = engines.stream(question, &context, &mut emit)?;
    finish_answer(text, citations, emit)
}

/// Cloud context contains passage labels and text only; no filenames or pages.
/// Drop whole low-ranked passages and keep citation numbering contiguous.
pub fn cloud_passages(hits: &[Hit]) -> (String, Vec<Citation>) {
    let mut context = String::new();
    let mut citations = Vec::new();
    for h in hits.iter().take(3) {
        let number = citations.len() + 1;
        let passage = format!("[{}] {}", number, h.chunk.text);
        let separator = if context.is_empty() { "" } else { "\n\n" };
        if context.len() + separator.len() + passage.len() > 24000 {
            break;
        }
        context.push_str(separator);
        context.push_str(&passage);
        citations.push(Citation {
            number,
            doc_id: h.chunk.doc_id.clone(),
            page: h.chunk.page,
            chunk_id: h.chunk.chunk_id.clone(),
        });
    }
    (context, citations)
}

pub(crate) fn finish_answer(
    mut text: String,
    citations: Vec<Citation>,
    mut emit: impl FnMut(&str),
) -> Result<Answer> {
    validate_citations(&text, citations.len())?;
    if !has_answer_words(&text) {
        text = "I couldn't write an answer from these sources. See the sources below.".into();
        emit(&text);
    }
    // Provenance is application-owned: small provisional models may omit inline
    // citation syntax. Always stream a source footer for the supplied context.
    let footer = format!(
        "\n\nRetrieved sources: {}",
        citations
            .iter()
            .map(|c| format!("[{}]", c.number))
            .collect::<Vec<_>>()
            .join(" ")
    );
    emit(&footer);
    text.push_str(&footer);
    // Citation metadata always maps numbered source context to real persisted pages.
    Ok(Answer { text, citations })
}

fn has_answer_words(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '[' {
            // Skip citation digits even in nested or unclosed brackets, then
            // keep scanning past malformed groups for actual answer content.
            while chars.peek().is_some_and(char::is_ascii_digit) {
                chars.next();
            }
        } else if c.is_alphanumeric() {
            return true;
        }
    }
    false
}

fn validate_citations(text: &str, count: usize) -> Result<()> {
    for part in text.split('[').skip(1) {
        if let Some((label, _)) = part.split_once(']') {
            if let Ok(number) = label.parse::<usize>() {
                if number == 0 || number > count {
                    bail!("model cited an unknown source [{number}]");
                }
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    include!("../tests/support/image_only_pdf.rs");

    #[tokio::test]
    async fn verified_export_indexes_only_snapshot_after_source_replacement() {
        use std::fs;

        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let assets = repo.join(".assets");
        let engines =
            Engines::load_embedding(&assets, &repo.join("spike/fixtures/models.json"), true)
                .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("clean");
        let data = root.join("index");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("report.txt");
        let approved = "Approved report text.";
        fs::write(&path, approved).unwrap();
        let replacement = root.join("replacement.txt");
        fs::write(&replacement, "Unapproved private text.").unwrap();
        let verified = VerifiedOutputs {
            roots: vec![folder.clone()],
            digests: HashMap::from([(path.clone(), sha256(approved.as_bytes()))]),
            verified_export: Some("{}".into()),
        };
        BEFORE_PARSE.with(|hook| hook.replace(Some(replacement)));
        crate::active_index::reindex_controlled(
            &data,
            &folder,
            &engines,
            &assets,
            |_| {},
            &Default::default(),
            None,
            vec![],
            Some(verified),
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "Unapproved private text."
        );
        let published = crate::active_index::resolve(&data);
        assert!(State::read_verified_export(&published).is_some());
        let docs = State::review_documents(&published).unwrap();
        assert_eq!(docs[0].path, path.to_str().unwrap());
        assert_eq!(docs[0].chunks.len(), 1);
        assert_eq!(docs[0].chunks[0].text, approved);
    }

    #[cfg(unix)]
    struct RestoreAccess<'a>(&'a Path, std::fs::Permissions);

    #[cfg(unix)]
    impl Drop for RestoreAccess<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, self.1.clone());
        }
    }

    #[cfg(unix)]
    fn deny_access(path: &Path) -> RestoreAccess<'_> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let original = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        RestoreAccess(path, original)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reindex_reports_revoked_documents_in_an_unreadable_subdirectory() {
        use std::fs;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let assets = repo.join(".assets");
        let engines =
            Engines::load_embedding(&assets, &repo.join("spike/fixtures/models.json"), true)
                .unwrap();
        let source = tempfile::tempdir().unwrap();
        let folder = source.path().canonicalize().unwrap();
        let readable = folder.join("a.txt");
        let deleted = folder.join("deleted.txt");
        let denied = folder.join("denied");
        let nested = denied.join("x.txt");
        fs::create_dir(&denied).unwrap();
        fs::write(&readable, "A searchable document.").unwrap();
        fs::write(&deleted, "This document will be deleted.").unwrap();
        fs::write(&nested, "This document will become unreadable.").unwrap();

        let index = tempfile::tempdir().unwrap();
        let index_root = index.path().canonicalize().unwrap();
        let progress_calls = std::cell::Cell::new(0);
        let reindex = || {
            crate::active_index::reindex(
                &index_root,
                &folder,
                &engines,
                &assets,
                |_| progress_calls.set(progress_calls.get() + 1),
                || false,
            )
        };
        let indexed_paths = || {
            let (state, _) = State::open_index(&index_root, &engines.recipe).unwrap();
            state
                .documents()
                .unwrap()
                .into_iter()
                .map(|doc| PathBuf::from(doc.path))
                .collect::<HashSet<_>>()
        };
        let check_skipped_folder = |report: &Progress| {
            assert_eq!(report.failed, 1);
            assert_eq!(report.infrastructure_failed, 0);
            assert_eq!(report.skipped_folders.len(), 1);
            assert_eq!(report.skipped_folders[0].path, denied);
            assert_eq!(report.skipped_folders[0].reason, "permission denied");
            assert_eq!(report.skipped_folders[0].previously_indexed_removed, 1);
        };

        assert_eq!(reindex().await.unwrap().completed, 3);
        assert_eq!(
            indexed_paths(),
            HashSet::from([readable.clone(), nested.clone(), deleted.clone()])
        );
        {
            let _restore = deny_access(&denied);
            fs::remove_file(&deleted).unwrap();
            let report = reindex().await.unwrap();
            check_skipped_folder(&report);
            assert_eq!(indexed_paths(), HashSet::from([readable.clone()]));
        }
        let restored = reindex().await.unwrap();
        assert!(restored.skipped_folders.is_empty());
        assert_eq!(indexed_paths(), HashSet::from([readable.clone(), nested]));

        let _restore = deny_access(&denied);
        fs::remove_file(&readable).unwrap();
        progress_calls.set(0);
        let report = reindex().await.unwrap();
        check_skipped_folder(&report);
        assert_eq!((report.completed, report.skipped), (0, 0));
        assert!(report.path.is_empty());
        assert_eq!(progress_calls.get(), 0);
        assert!(indexed_paths().is_empty());

        let error =
            crate::active_index::reindex(&index_root, &denied, &engines, &assets, |_| {}, || false)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("source unavailable"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reindex_reports_committed_folder_removals_with_an_infrastructure_failure() {
        use crate::active_index::{reindex, IncompleteScan};
        use std::fs;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let assets = repo.join(".assets");
        let engines =
            Engines::load_embedding(&assets, &repo.join("spike/fixtures/models.json"), true)
                .unwrap();
        let source = tempfile::tempdir().unwrap();
        let folder = source.path().canonicalize().unwrap();
        let denied = folder.join("denied");
        fs::create_dir(&denied).unwrap();
        fs::write(
            denied.join("indexed.txt"),
            "This document will become unreadable.",
        )
        .unwrap();
        let readable = folder.join("readable");
        fs::create_dir(&readable).unwrap();
        let kept = readable.join("kept.txt");
        fs::write(&kept, "This document will remain searchable.").unwrap();

        let index = tempfile::tempdir().unwrap();
        let run = |assets| reindex(index.path(), &folder, &engines, assets, |_| {}, || false);
        assert_eq!(run(&assets).await.unwrap().completed, 2);

        let _restore = deny_access(&denied);
        fs::write(readable.join("scan.pdf"), image_only_pdf()).unwrap();
        let missing_assets = folder.join("missing-assets");
        let error = run(&missing_assets).await.unwrap_err();
        let report = error.downcast_ref::<IncompleteScan>().unwrap();
        assert!(report.message.contains("1 infrastructure"));
        assert!(report
            .message
            .contains("scan.pdf: indexing infrastructure unavailable"));
        assert_eq!(report.skipped_folders.len(), 1);
        assert_eq!(report.skipped_folders[0].path, denied);
        assert_eq!(report.skipped_folders[0].reason, "permission denied");
        assert_eq!(report.skipped_folders[0].previously_indexed_removed, 1);

        let (state, _) = State::open_index(index.path(), &engines.recipe).unwrap();
        let paths: Vec<_> = state
            .documents()
            .unwrap()
            .into_iter()
            .map(|doc| PathBuf::from(doc.path))
            .collect();
        assert_eq!(paths, [kept]);
    }

    #[tokio::test]
    async fn image_only_pdf_is_a_named_content_failure_alongside_good_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("scanned-image-only.pdf"),
            image_only_pdf(),
        )
        .unwrap();
        std::fs::write(
            source.path().join("z-good.txt"),
            "A good searchable document.",
        )
        .unwrap();
        let index = tempfile::tempdir().unwrap();
        let mut state = State::open(index.path()).unwrap();
        let engines = Engines::load_embedding(
            &root.join(".assets"),
            &root.join("spike/fixtures/models.json"),
            true,
        )
        .unwrap();
        let result = super::index(
            &mut state,
            source.path(),
            &engines,
            &root.join(".assets"),
            |_| {},
        )
        .await
        .unwrap();
        eprintln!(
            "image-only PDF indexing result: {}",
            serde_json::to_string(&result).unwrap()
        );
        assert_eq!(
            (
                result.completed,
                result.failed,
                result.infrastructure_failed
            ),
            (1, 1, 0)
        );
        assert!(result.failure_examples[0]
            .contains("scanned-image-only.pdf: needs text recognition (OCR)"));
        result.ensure_publishable().unwrap();
        assert_eq!(state.documents().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn infrastructure_examples_and_reindex_errors_keep_paths_private() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("scan.pdf"), image_only_pdf()).unwrap();
        let index = tempfile::tempdir().unwrap();
        let mut state = State::open(index.path()).unwrap();
        let engines = Engines::load_embedding(
            &root.join(".assets"),
            &root.join("spike/fixtures/models.json"),
            true,
        )
        .unwrap();
        let assets = source.path().join("missing-private-assets");
        let stats = super::index(&mut state, source.path(), &engines, &assets, |_| {})
            .await
            .unwrap();
        assert_eq!(stats.infrastructure_failed, 1);
        assert_eq!(
            stats.infrastructure_examples,
            ["scan.pdf: indexing infrastructure unavailable; re-index to retry"]
        );
        let error = stats.ensure_publishable().unwrap_err().to_string();
        assert!(error.contains("scan.pdf"));
        assert!(!error.contains(source.path().to_str().unwrap()));
        assert!(!error.contains(assets.to_str().unwrap()));
        let library = tempfile::tempdir().unwrap();
        let error = crate::active_index::reindex(
            library.path(),
            &source.path().join("missing-private-folder"),
            &engines,
            &assets,
            |_| {},
            || false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("source missing"));
        assert!(!format!("{error:#}").contains(source.path().to_str().unwrap()));
    }

    #[tokio::test]
    async fn listing_refused_office_original_still_indexes_and_is_searchable() {
        use std::io::{Cursor, Read, Write};
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = tempfile::tempdir().unwrap();
        let input = include_bytes!("../../vz-pack/tests/fixtures/office-public/SampleDoc.docx");
        let mut archive = zip::ZipArchive::new(Cursor::new(input)).unwrap();
        let mut output = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..archive.len() {
            let mut part = archive.by_index(i).unwrap();
            let mut bytes = Vec::new();
            part.read_to_end(&mut bytes).unwrap();
            output
                .start_file(part.name(), zip::write::SimpleFileOptions::default())
                .unwrap();
            output.write_all(&bytes).unwrap();
        }
        output
            .start_file(
                "word/charts/chart1.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        output.write_all(b"<unsupported-chart/>").unwrap();
        let bytes = output.finish().unwrap().into_inner();
        assert!(crate::office::rebuild("document.docx", &bytes, &Default::default()).is_err());
        std::fs::write(source.path().join("document.docx"), bytes).unwrap();
        let index = tempfile::tempdir().unwrap();
        let mut state = State::open(index.path()).unwrap();
        let engines = Engines::load_embedding(
            &root.join(".assets"),
            &root.join("spike/fixtures/models.json"),
            true,
        )
        .unwrap();
        let result = super::index(
            &mut state,
            source.path(),
            &engines,
            &root.join(".assets"),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(result.completed, 1);
        assert_eq!(result.failed, 0);
        assert_eq!(result.infrastructure_failed, 0);
        let documents = state.documents().unwrap();
        assert_eq!(documents.len(), 1);
        let query = &documents[0].chunks[0].text;
        let vector = engines.vector(query, true).unwrap();
        let hits = state.search(query, &vector, 3).await.unwrap();
        assert!(hits
            .iter()
            .any(|hit| hit.chunk.doc_id == documents[0].doc_id));
    }
    #[test]
    fn interrupted_initial_recipe_write_retries_without_cleanup() {
        let data = tempfile::tempdir().unwrap();
        let pins =
            serde_json::from_str(include_str!("../../../spike/fixtures/models.json")).unwrap();
        let recipe = crate::engine::Recipe::from_pins(&pins, 384).unwrap();
        let legacy = data.path().join("phase0-index");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("recipe.json"), b"legacy unchanged").unwrap();
        let root = crate::active_index::recipe_dir(data.path(), &recipe).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        assert!(initialize_recipe(&root, &recipe, || {
            // Model a kill during serialization: only the temporary name exists.
            let temp = std::fs::read_dir(&root)?.next().unwrap()?.path();
            std::fs::write(temp, b"{\"model\":")?;
            anyhow::bail!("interrupted recipe creation")
        })
        .is_err());
        assert!(!root.join("recipe.json").exists());
        // A hard kill can also leave an orphan; retry needs no manual cleanup.
        std::fs::write(root.join(".recipe-killed.tmp"), b"{").unwrap();
        initialize_recipe(&root, &recipe, || Ok(())).unwrap();
        assert_eq!(
            serde_json::from_slice::<crate::engine::Recipe>(
                &std::fs::read(root.join("recipe.json")).unwrap()
            )
            .unwrap(),
            recipe
        );
        assert_eq!(
            std::fs::read(legacy.join("recipe.json")).unwrap(),
            b"legacy unchanged"
        );
        assert!(!data.path().join("active-index.json").exists());
    }

    #[test]
    fn refuses_unknown_model_citations() {
        assert!(validate_citations("supported [1]", 1).is_ok());
        assert!(validate_citations("invented [2]", 1).is_err());
        assert!(validate_citations("invalid [0]", 3).is_err());
    }

    #[test]
    fn falls_back_when_model_writes_no_answer_words() {
        for body in [
            "[1]",
            "",
            " \n[1] [2]\t",
            "[1] ...",
            "[] [1]",
            "[[1]]",
            "[1",
            "]",
            "[ ] [2]",
        ] {
            let citations = vec![
                Citation {
                    number: 1,
                    doc_id: "orbital".into(),
                    page: 2,
                    chunk_id: "first".into(),
                },
                Citation {
                    number: 2,
                    doc_id: "invoice".into(),
                    page: 1,
                    chunk_id: "second".into(),
                },
            ];
            let expected_citations = serde_json::to_value(&citations).unwrap();
            let mut emitted = String::new();
            let answer = finish_answer(body.into(), citations, |s| emitted.push_str(s)).unwrap();
            assert_eq!(answer.text, "I couldn't write an answer from these sources. See the sources below.\n\nRetrieved sources: [1] [2]");
            assert_eq!(emitted, answer.text);
            assert_eq!(
                serde_json::to_value(answer.citations).unwrap(),
                expected_citations
            );
        }
        for body in ["Thirty days [1].", "三十天 [1]", "30 [1]"] {
            assert!(has_answer_words(body));
        }
        assert!(finish_answer("[3]".into(), vec![], |_| {}).is_err());
    }
}

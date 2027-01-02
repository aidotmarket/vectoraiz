//! Immutable Lance generations with SQLite as the sole visibility authority.
use crate::{
    generation_seal,
    pipeline::{Chunk, Document},
};
use anyhow::{Context, Result};
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, Float32Array, RecordBatch, RecordBatchIterator,
    StringArray, UInt32Array,
};
use arrow_schema::{Field, Schema};
use futures::TryStreamExt;
use lancedb::{
    index::{scalar::FtsIndexBuilder, Index},
    query::{ExecutableQuery, QueryBase},
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct State {
    pub db: Connection,
    pub root: PathBuf,
    pub(crate) location: PathBuf,
    _lock: FileLock,
    workspace_recipe: Option<String>,
}
struct FileLock(std::fs::File);

/// A committed review snapshot could not be obtained within the retry budget.
#[derive(Debug)]
pub struct ReviewDatabaseBusy;
impl std::fmt::Display for ReviewDatabaseBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("review database busy; retry after indexing")
    }
}
impl std::error::Error for ReviewDatabaseBusy {}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}
impl State {
    // Review callers already hold the selected index writer fence. Never
    // recover, upgrade locks, or create SQLite sidecar files on this path.
    pub fn review_connection(root: &Path) -> Result<Connection> {
        let path = root.join("state.sqlite");
        let mode = if root.join("state.sqlite-wal").try_exists()? {
            // An outside writer may leave WAL without its shared-memory index.
            // Read-only SQLite cannot recover it. This is temporarily unreadable,
            // not evidence that committed review content changed; never create
            // sidecars here or fall back to an immutable (potentially stale) DB.
            if !root.join("state.sqlite-shm").try_exists()? {
                return Err(anyhow::Error::new(ReviewDatabaseBusy).context(
                    "review WAL has no shared-memory file; re-index to recover the review WAL",
                ));
            }
            "readonly_shm=1"
        } else {
            "immutable=1"
        };
        let uri = path
            .to_str()
            .context("index path must be UTF-8")?
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        Ok(Connection::open_with_flags(
            format!("file:{uri}?{mode}"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?)
    }

    /// Recover under the exclusive writer fence before reading publication state
    /// or deleting generations. A valid WAL may contain the entire publication.
    pub(crate) fn quarantine_orphan_wal(root: &Path) -> Result<()> {
        let wal = root.join("state.sqlite-wal");
        if !wal.try_exists()? || root.join("state.sqlite-shm").try_exists()? {
            return Ok(());
        }
        // Copy before SQLite can consume a malformed sidecar. The original is
        // deliberately left in place: SQLite remains the recovery authority.
        if unusable_wal_header(&wal)? {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            let canonical = root.canonicalize()?;
            let target = canonical.with_file_name(format!(
                "{}.state.sqlite-wal.orphan-{timestamp}-{}",
                canonical
                    .file_name()
                    .context("index directory name")?
                    .to_string_lossy(),
                uuid::Uuid::new_v4()
            ));
            let mut copy = crate::private_fs::create_file(&target)?;
            std::io::copy(&mut std::fs::File::open(&wal)?, &mut copy)?;
            copy.sync_all()?;
            #[cfg(unix)]
            std::fs::File::open(target.parent().context("diagnostic parent")?)?.sync_all()?;
        }
        let db = Connection::open_with_flags(
            root.join("state.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }

    /// Canonical committed DB commitment and referenced generations from one read
    /// transaction. Values have explicit type tags and big-endian length prefixes;
    /// table/row boundaries and NULL are distinct. Jobs expose the latest per path.
    pub fn review_content(root: &Path) -> Result<(String, HashSet<String>)> {
        Self::review_content_checked(root, &|| Ok(()))
    }

    pub fn review_content_checked(
        root: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, HashSet<String>)> {
        // Retry the whole read transaction, never a partial digest. Keep SQLite
        // lock contention bounded and distinguish it from changed content.
        let mut retries = 2;
        loop {
            check()?;
            match Self::review_content_once(root, check) {
                Err(error)
                    if matches!(
                        error.downcast_ref::<rusqlite::Error>(),
                        Some(rusqlite::Error::SqliteFailure(code, _))
                            if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                    ) =>
                {
                    if retries == 0 {
                        return Err(error.context(ReviewDatabaseBusy));
                    }
                    retries -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }

    fn review_content_once(
        root: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(String, HashSet<String>)> {
        use sha2::{Digest, Sha256};
        let db = Self::review_connection(root)?;
        db.busy_timeout(std::time::Duration::from_millis(100))?;
        let tx = db.unchecked_transaction()?;
        let mut hash = Sha256::new();
        let mut generations = HashSet::new();
        for (table, query) in [
            ("documents", "SELECT doc_id,path,size,mtime,sha256,generation FROM documents ORDER BY doc_id"),
            ("index_metadata", "SELECT key,value FROM index_metadata ORDER BY key"),
            ("jobs", "SELECT path,status,reason FROM jobs WHERE id IN (SELECT max(id) FROM jobs GROUP BY path) ORDER BY path"),
        ] {
            check()?;
            hash.update((table.len() as u64).to_be_bytes()); hash.update(table.as_bytes());
            let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",[table],|r| r.get(0))?;
            if !exists { hash.update([0]); continue; }
            let mut statement = tx.prepare(query)?;
            let columns = statement.column_count();
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                check()?;
                hash.update([1]);
                for col in 0..columns {
                    use rusqlite::types::ValueRef;
                    match row.get_ref(col)? {
                        ValueRef::Null => hash.update([0]),
                        ValueRef::Integer(n) => { hash.update([1]); hash.update(8_u64.to_be_bytes()); hash.update(n.to_be_bytes()); },
                        ValueRef::Text(bytes) => { hash.update([2]); hash.update((bytes.len() as u64).to_be_bytes()); hash.update(bytes); },
                        _ => anyhow::bail!("invalid index value"),
                    }
                }
                if table == "documents" { generations.insert(row.get(5)?); }
            }
            hash.update([0]);
        }
        tx.commit()?;
        Ok((format!("{:x}", hash.finalize()), generations))
    }

    /// Private seller selection; absent on indexes created before this metadata.
    /// Call under the native writer fence, without migrating legacy storage.
    pub fn review_selected_folder(root: &Path) -> Result<Option<PathBuf>> {
        let db = Self::review_connection(root)?;
        Self::selected_folder(&db)
    }

    pub fn read_verified_export(index_root: &Path) -> Option<String> {
        let db = Self::review_connection(index_root).ok()?;
        if !Self::snapshot_bound(&db).ok()? {
            return None;
        }
        let value = Self::metadata_value(&db, "verified_export").ok()??;
        serde_json::from_str::<serde_json::Value>(&value)
            .ok()?
            .is_object()
            .then_some(value)
    }

    pub(crate) fn snapshot_bound(db: &Connection) -> Result<bool> {
        Ok(Self::metadata_value(db, "verified_export_snapshot_bound")?.as_deref() == Some("1"))
    }

    pub(crate) fn metadata_value(db: &Connection, key: &str) -> Result<Option<String>> {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='index_metadata')",
            [], |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        Ok(db
            .query_row(
                "SELECT value FROM index_metadata WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn selected_folder(db: &Connection) -> Result<Option<PathBuf>> {
        Self::metadata_value(db, "selected_folder")?
            .map(|selected| {
                let path = PathBuf::from(selected);
                anyhow::ensure!(path.is_absolute(), "invalid selected source folder");
                Ok(path)
            })
            .transpose()
    }

    pub fn review_failure_reasons(
        root: &Path,
        candidates: &[PathBuf],
    ) -> Result<std::collections::BTreeMap<PathBuf, String>> {
        let db = Self::review_connection(root)?;
        let mut statement =
            db.prepare("SELECT status,reason FROM jobs WHERE path=?1 ORDER BY id DESC LIMIT 1")?;
        let mut reasons = std::collections::BTreeMap::new();
        for path in candidates {
            let latest: Option<(String, Option<String>)> = statement
                .query_row([path.to_str().context("UTF-8 source")?], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            if let Some((status, Some(reason))) = latest {
                if status == "failed" && !reason.is_empty() {
                    reasons.insert(path.clone(), reason);
                }
            }
        }
        Ok(reasons)
    }

    /// Read committed visibility without recovery, lock upgrade or SQLite writes.
    /// The caller must hold the selected index writer fence.
    pub fn review_documents(root: &Path) -> Result<Vec<Document>> {
        let db = Self::review_connection(root)?;
        let mut statement = db.prepare("SELECT generation FROM documents ORDER BY doc_id")?;
        let generations = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        generations
            .into_iter()
            .map(|generation| {
                anyhow::ensure!(
                    !generation.is_empty()
                        && generation
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                    "unsafe index generation"
                );
                let directory = root.join("generations").join(generation);
                check_lance_directory(&directory.join("lance"))?;
                let path = directory.join("document.json");
                Ok(serde_json::from_reader(std::io::BufReader::new(
                    std::fs::File::open(path)?,
                ))?)
            })
            .collect()
    }
    /// Inspect persisted visibility without opening/recovering a writable State.
    /// Unknown or damaged storage is an error, never evidence of an empty index.
    pub fn has_persisted_documents(root: &Path) -> Result<bool> {
        let path = root.join("state.sqlite");
        if !path.try_exists()? {
            // A lost database must not hide surviving on-disk index data.
            return match generation_entries(root) {
                Ok(mut entries) => Ok(entries.next().transpose()?.is_some()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            };
        }
        // SQLite's bundled Unix VFS supports readonly_shm: WAL reads
        // must not create or initialize shared memory. If unavailable, let the
        // caller retain the original diagnostic rather than recover this state.
        let mode = if root.join("state.sqlite-wal").try_exists()? {
            "readonly_shm=1"
        } else {
            // A checkpointed WAL-mode DB also needs no new WAL/SHM files.
            "immutable=1"
        };
        let path = path
            .to_str()
            .context("index path must be UTF-8")?
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let db = Connection::open_with_flags(
            format!("file:{path}?{mode}"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        Ok(
            db.query_row("SELECT EXISTS(SELECT 1 FROM documents)", [], |row| {
                row.get(0)
            })?,
        )
    }
    pub fn open(root: &Path) -> Result<Self> {
        let location = crate::active_index::state_location(root);
        let resolved = crate::active_index::resolve_state(root);
        Self::open_resolved(&resolved, location)
    }

    fn open_resolved(root: &Path, location: PathBuf) -> Result<Self> {
        create_generations_if_missing(root)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("writer.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).context("index already open by another process")?;
        let db = Self::publication_connection(root)?;
        let tx = db.unchecked_transaction()?;
        Self::initialize_schema(&tx)?;
        tx.execute("UPDATE jobs SET status='failed',reason='interrupted before completion' WHERE status='running'",[])?;
        tx.commit()?;
        let state = Self {
            db,
            root: root.to_owned(),
            location,
            _lock: FileLock(lock),
            workspace_recipe: None,
        };
        state.recover()?;
        Ok(state)
    }
    pub(crate) fn publication_connection(root: &Path) -> Result<Connection> {
        create_generations_if_missing(root)?;
        let db = Connection::open(root.join("state.sqlite"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        Ok(db)
    }

    pub(crate) fn initialize_schema(db: &Connection) -> Result<()> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS documents(doc_id TEXT PRIMARY KEY,path TEXT UNIQUE NOT NULL,size INTEGER NOT NULL,mtime TEXT NOT NULL,sha256 TEXT NOT NULL,generation TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY,path TEXT NOT NULL,status TEXT NOT NULL,reason TEXT);
            CREATE INDEX IF NOT EXISTS jobs_path ON jobs(path);
            CREATE TABLE IF NOT EXISTS index_metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);")?;
        Ok(())
    }

    pub(crate) fn open_workspace(root: &Path, source: &str, recipe: &str) -> Result<Self> {
        create_generations_if_missing(root)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("scan-writer.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        let db = Connection::open(root.join("scan.sqlite"))?;
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS scan_state(source_identity TEXT NOT NULL, recipe_id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS scan_documents(doc_id TEXT PRIMARY KEY,path TEXT UNIQUE NOT NULL,size INTEGER NOT NULL,mtime TEXT NOT NULL,sha256 TEXT NOT NULL,generation TEXT NOT NULL);")?;
        if db.query_row("SELECT count(*) FROM scan_state", [], |r| {
            r.get::<_, usize>(0)
        })? == 0
        {
            db.execute(
                "INSERT INTO scan_state VALUES(?1,?2)",
                params![source, recipe],
            )?;
        }
        let state = Self {
            db,
            root: root.to_owned(),
            location: root.to_owned(),
            _lock: FileLock(lock),
            workspace_recipe: Some(recipe.to_owned()),
        };
        state.recover()?;
        Ok(state)
    }

    pub(crate) fn table(&self) -> &'static str {
        if self.workspace_recipe.is_some() {
            "scan_documents"
        } else {
            "documents"
        }
    }

    /// All query/export entry points open through this recipe gate before inference.
    pub fn open_index(
        root: &Path,
        selected: &crate::engine::Recipe,
    ) -> Result<(Self, crate::engine::Recipe)> {
        let location = crate::active_index::state_location(root);
        anyhow::ensure!(
            !crate::active_index::needs_pointer_repair(root),
            "active index pointer invalid; re-index required"
        );
        let root = crate::active_index::resolve_state(root);
        Self::open_selected(&root, location, selected)
    }

    pub fn open_index_at_root(
        root: &Path,
        selected: &crate::engine::Recipe,
    ) -> Result<(Self, crate::engine::Recipe)> {
        Self::open_selected(root, root.to_owned(), selected)
    }

    fn open_selected(
        root: &Path,
        location: PathBuf,
        selected: &crate::engine::Recipe,
    ) -> Result<(Self, crate::engine::Recipe)> {
        // Querying an interrupted first migration must not create an empty legacy index.
        anyhow::ensure!(
            root.join("recipe.json").is_file(),
            "index recipe missing; re-index required"
        );
        let state = Self::open_resolved(root, location)?;
        let recipe = state.validate_recipe(selected)?;
        Ok((state, recipe))
    }
    pub fn validate_recipe(
        &self,
        selected: &crate::engine::Recipe,
    ) -> Result<crate::engine::Recipe> {
        let recipe: crate::engine::Recipe = serde_json::from_slice(
            &std::fs::read(self.root.join("recipe.json"))
                .context("index recipe missing; re-index required")?,
        )
        .context("index recipe invalid; re-index required")?;
        anyhow::ensure!(
            recipe == *selected,
            "embedding recipe mismatch; re-index required (use a new index)"
        );
        Ok(recipe)
    }
    pub fn recover(&self) -> Result<()> {
        let active: HashSet<String> = self
            .db
            .prepare(&format!("SELECT generation FROM {}", self.table()))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        recover_generations(&self.root, &active, |warning| eprintln!("{warning}"));
        Ok(())
    }
    pub fn generations(&self) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare(&format!(
                "SELECT generation FROM {} ORDER BY doc_id",
                self.table()
            ))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn document(&self, generation: &str) -> Result<Document> {
        anyhow::ensure!(
            generation_seal::valid_id(generation),
            "invalid generation ID"
        );
        read_document(&self.root.join("generations").join(generation))
    }
    pub fn documents(&self) -> Result<Vec<Document>> {
        self.generations()?
            .iter()
            .map(|id| self.document(id))
            .collect()
    }
    pub async fn stage(&self, doc: &Document) -> Result<String> {
        let (id, warning) = self.stage_with_seal_warning(doc).await?;
        if let Some(error) = warning {
            eprintln!("{}: could not write generation seal: {error}", doc.path);
        }
        Ok(id)
    }

    pub(crate) async fn stage_with_seal_warning(
        &self,
        doc: &Document,
    ) -> Result<(String, Option<std::io::Error>)> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let directory = self.root.join("generations");
        generation_seal::ordinary_directory(&directory)?;
        let path = directory.join(&id);
        std::fs::create_dir(&path)?;
        let batch = chunks_batch(&doc.chunks)?;
        let db = lancedb::connect(
            path.join("lance")
                .to_str()
                .context("index path must be UTF-8")?,
        )
        .execute()
        .await?;
        let reader = RecordBatchIterator::new(vec![Ok(batch.clone())], batch.schema());
        let table = db
            .create_table("chunks", Box::new(reader))
            .execute()
            .await?;
        table
            .create_index(&["text"], Index::FTS(FtsIndexBuilder::default()))
            .execute()
            .await?;
        let file = std::fs::File::create(path.join("document.json"))?;
        serde_json::to_writer(&file, doc)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        std::fs::File::open(&path)?.sync_all()?;
        let request = crate::worker::Request {
            path,
            generation_readback: Some(crate::worker::GenerationReadback {
                doc_id: doc.doc_id.clone(),
                source_path: doc.path.clone(),
                source_hash: doc.sha256.clone(),
            }),
            pdfium: None,
            office: None,
            projection: None,
            readback: None,
        };
        run_generation_readback(request).await?;
        let recipe;
        let recipe_id = if let Some(workspace_recipe) = &self.workspace_recipe {
            workspace_recipe
        } else {
            recipe = match std::fs::read(self.root.join("recipe.json")) {
                Ok(bytes) => crate::active_index::recipe_id(&serde_json::from_slice(&bytes)?)?,
                // A caller can use the lower-level State store before configuring a recipe.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(error.into()),
            };
            &recipe
        };
        let seal = generation_seal::Seal::validated(&self.root, &id, recipe_id, doc)?;
        Ok((id, seal.write(&self.root).err()))
    }
    pub fn commit(&mut self, doc: &Document, mtime: &str, generation: &str) -> Result<()> {
        let table = self.table();
        let tx = self.db.transaction()?;
        if table == "documents" {
            tx.execute("DELETE FROM index_metadata WHERE key IN ('verified_export','verified_export_snapshot_bound')", [])?;
        }
        tx.execute(&format!("INSERT INTO {table} VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(doc_id) DO UPDATE SET path=excluded.path,size=excluded.size,mtime=excluded.mtime,sha256=excluded.sha256,generation=excluded.generation"), params![doc.doc_id, doc.path, doc.bytes, mtime, doc.sha256, generation])?;
        tx.commit()?;
        Ok(())
    }
    pub async fn search(&self, query: &str, vector: &[f32], top_k: usize) -> Result<Vec<Hit>> {
        let report = self.search_with_availability(query, vector, top_k).await?;
        report.warn_unavailable();
        Ok(report.hits)
    }

    pub async fn search_with_availability(
        &self,
        query: &str,
        vector: &[f32],
        top_k: usize,
    ) -> Result<SearchReport> {
        let _timer = crate::engine::PhaseTimer::new("search");
        let mut lexical = Vec::new();
        let mut semantic = Vec::new();
        let mut chunks = std::collections::HashMap::new();
        let mut paths = std::collections::HashMap::new();
        let mut unavailable = Vec::new();
        let mut lexical_degraded = Vec::new();
        for row in crate::index::ScanRow::read(&self.db, self.table())? {
            let result = async {
                let doc = self.document(&row.generation)?;
                let path = self
                    .root
                    .join("generations")
                    .join(&row.generation)
                    .join("lance");
                let rankings = search_generation(&path, query, vector, top_k, false).await?;
                Ok::<_, anyhow::Error>((doc, rankings))
            }
            .await;
            match result {
                Ok((doc, mut rankings)) => {
                    if let Some(error) = rankings.lexical_error {
                        eprintln!(
                            "Warning: full-text search failed for generation {}: {error:#}",
                            row.generation
                        );
                        lexical_degraded.push(UnavailableDocument {
                            generation: row.generation.clone(),
                            path: row.path.clone(),
                        });
                        let chunk_ids: HashSet<_> = doc
                            .chunks
                            .iter()
                            .map(|chunk| chunk.chunk_id.as_str())
                            .collect();
                        rankings
                            .semantic
                            .retain(|(id, _)| chunk_ids.contains(id.as_str()));
                        if rankings.semantic.is_empty() {
                            unavailable.push(UnavailableDocument {
                                generation: row.generation,
                                path: row.path,
                            });
                            continue;
                        }
                    }
                    chunks.extend(
                        doc.chunks
                            .into_iter()
                            .map(|chunk| (chunk.chunk_id.clone(), chunk)),
                    );
                    paths.insert(row.doc_id, row.path);
                    semantic.append(&mut rankings.semantic);
                    lexical.append(&mut rankings.lexical);
                }
                Err(_) => unavailable.push(UnavailableDocument {
                    generation: row.generation,
                    path: row.path,
                }),
            }
        }
        semantic.sort_by(|a, b| a.1.total_cmp(&b.1));
        lexical.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut scores = std::collections::HashMap::<String, f32>::new();
        for ranking in [&semantic, &lexical] {
            for (rank, (id, _)) in ranking.iter().enumerate() {
                *scores.entry(id.clone()).or_default() += 1.0 / (60 + rank + 1) as f32;
            }
        }
        let mut merged: Vec<_> = scores.into_iter().collect();
        merged.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let hits = merged
            .into_iter()
            .take(top_k)
            .filter_map(|(id, score)| chunks.remove(&id).map(|chunk| Hit { chunk, score }))
            .collect();
        Ok(SearchReport {
            hits,
            unavailable,
            lexical_degraded,
            paths,
        })
    }
}

pub(crate) fn create_generations_if_missing(root: &Path) -> std::io::Result<()> {
    let directory = root.join("generations");
    match directory.symlink_metadata() {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(directory)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn generation_entries(root: &Path) -> std::io::Result<std::fs::ReadDir> {
    let directory = root.join("generations");
    generation_seal::ordinary_directory(&directory)?;
    std::fs::read_dir(directory)
}

pub(crate) fn recover_generations(
    root: &Path,
    active: &HashSet<String>,
    mut warn: impl FnMut(String),
) {
    let mut present = HashSet::with_capacity(active.len());
    match generation_entries(root) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        warn(format!(
                            "Deferred generation cleanup in {}: {error}",
                            root.display()
                        ));
                        present.extend(active.iter().map(String::as_str));
                        break;
                    }
                };
                if let Some(id) = active.get(entry.file_name().to_string_lossy().as_ref()) {
                    present.insert(id.as_str());
                } else if let Err(error) = remove_index_node(&entry.path()) {
                    warn(format!(
                        "Deferred generation cleanup at {}: {error}",
                        entry.path().display()
                    ));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn(format!(
                "Deferred generation cleanup in {}: {error}",
                root.display()
            ));
            present.extend(active.iter().map(String::as_str));
        }
    }
    generation_seal::recover(root, &present, warn);
}

pub(crate) fn remove_index_node(path: &Path) -> std::io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if metadata.is_dir() && !generation_seal::is_link(&metadata) {
        return std::fs::remove_dir_all(path);
    }
    std::fs::remove_file(path)
}

#[derive(Debug)]
pub(crate) struct CandidateReadback;

impl std::fmt::Display for CandidateReadback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("staged generation readback failed")
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static READBACK_PROBE: std::cell::RefCell<Option<ReadbackProbe>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct ReadbackProbe {
    pub source: std::path::PathBuf,
    pub crash: bool,
}

async fn run_generation_readback(request: crate::worker::Request) -> Result<()> {
    #[cfg(test)]
    let probe = READBACK_PROBE.with(|probe| {
        probe.borrow().as_ref().and_then(|probe| {
            let job = request.generation_readback.as_ref().unwrap();
            (Path::new(&job.source_path) == probe.source).then_some(probe.crash)
        })
    });
    tokio::task::spawn_blocking(move || {
        let timeout = std::time::Duration::from_secs(5);
        #[cfg(test)]
        let request = {
            let mut request = request;
            match probe {
                Some(true) => return crate::worker::crashed_readback(&request, timeout),
                Some(false) => request.generation_readback.as_mut().unwrap().doc_id.clear(),
                None => {}
            }
            request
        };
        crate::worker::run(&crate::worker::executable()?, &request, timeout)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .context(CandidateReadback)?;
    Ok(())
}

fn read_document(generation: &Path) -> Result<Document> {
    Ok(serde_json::from_slice(&std::fs::read(
        generation.join("document.json"),
    )?)?)
}

/// Worker entry point for the one-time readback of an unpublished generation.
pub fn readback_staged_generation(
    generation: &Path,
    job: &crate::worker::GenerationReadback,
) -> Result<()> {
    let read = async {
        let doc = read_document(generation)?;
        anyhow::ensure!(
            doc.doc_id == job.doc_id
                && doc.path == job.source_path
                && doc.sha256 == job.source_hash,
            "staged generation does not match its source"
        );
        let chunk = doc
            .chunks
            .first()
            .context("staged generation has no chunks")?;
        let query = chunk.text.split_whitespace().next().unwrap_or("probe");
        // Validate both indexes before publication.
        search_generation(&generation.join("lance"), query, &chunk.embedding, 1, true).await?;
        Ok(())
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(read)
}

#[derive(serde::Serialize)]
pub struct UnavailableDocument {
    pub generation: String,
    pub path: String,
}

pub struct SearchReport {
    pub hits: Vec<Hit>,
    pub unavailable: Vec<UnavailableDocument>,
    pub lexical_degraded: Vec<UnavailableDocument>,
    pub paths: std::collections::HashMap<String, String>,
}

impl SearchReport {
    pub fn warn_unavailable(&self) {
        for document in &self.unavailable {
            eprintln!(
                "Search unavailable: {} (generation {})",
                document.path, document.generation
            );
        }
    }
}

type RankedChunks = Vec<(String, f32)>;

#[derive(Default)]
struct GenerationRankings {
    semantic: RankedChunks,
    lexical: RankedChunks,
    lexical_error: Option<anyhow::Error>,
}

fn check_lance_directory(path: &Path) -> Result<()> {
    generation_seal::ordinary_directory(path)
        .and_then(|()| std::fs::read_dir(path).map(drop))
        .context("generation Lance directory unavailable")
}

async fn search_generation(
    path: &Path,
    query: &str,
    vector: &[f32],
    top_k: usize,
    require_fts: bool,
) -> Result<GenerationRankings> {
    let mut rankings = GenerationRankings::default();
    check_lance_directory(path)?;
    let db = lancedb::connect(path.to_str().context("UTF-8 path")?)
        .execute()
        .await?;
    let table = db.open_table("chunks").execute().await?;
    let batches = table
        .vector_search(vector)?
        .limit(top_k * 3)
        .execute()
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    collect_scores(&batches, "_distance", &mut rankings.semantic)?;
    if !query.trim().is_empty() {
        let result = async {
            let batches = table
                .query()
                .full_text_search(lance_index::scalar::FullTextSearchQuery::new(
                    query.to_owned(),
                ))
                .limit(top_k * 3)
                .execute()
                .await?
                .try_collect::<Vec<_>>()
                .await?;
            collect_scores(&batches, "_score", &mut rankings.lexical)
        }
        .await;
        if let Err(error) = result {
            if require_fts {
                return Err(error);
            }
            rankings.lexical.clear();
            rankings.lexical_error = Some(error);
        }
    }
    Ok(rankings)
}

// SQLite WAL header: big-endian fields, magic selects checksum word order.
fn unusable_wal_header(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut header = [0_u8; 32];
    let mut file = std::fs::File::open(path)?;
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(true),
        Err(error) => return Err(error.into()),
    }
    let word = |i| u32::from_be_bytes(header[i..i + 4].try_into().unwrap());
    let magic = word(0);
    if !matches!(magic, 0x377f0682 | 0x377f0683)
        || !(512..=65536).contains(&word(8))
        || !word(8).is_power_of_two()
    {
        return Ok(true);
    }
    let mut sums = (0_u32, 0_u32);
    for pair in header[..24].chunks_exact(8) {
        let value = |bytes: &[u8]| {
            if magic == 0x377f0682 {
                u32::from_le_bytes(bytes.try_into().unwrap())
            } else {
                u32::from_be_bytes(bytes.try_into().unwrap())
            }
        };
        sums.0 = sums.0.wrapping_add(value(&pair[..4])).wrapping_add(sums.1);
        sums.1 = sums.1.wrapping_add(value(&pair[4..])).wrapping_add(sums.0);
    }
    if sums != (word(24), word(28)) {
        return Ok(true);
    }
    anyhow::ensure!(
        word(4) == 3007000,
        "unsupported SQLite WAL format version {}; re-index stopped before cleanup; WAL retained",
        word(4)
    );
    Ok(false)
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Debug)]
pub struct Hit {
    pub chunk: Chunk,
    pub score: f32,
}
fn collect_scores(
    batches: &[RecordBatch],
    column: &str,
    out: &mut Vec<(String, f32)>,
) -> Result<()> {
    for batch in batches {
        let ids = batch
            .column_by_name("chunk_id")
            .context("chunk_id")?
            .as_any()
            .downcast_ref::<StringArray>()
            .context("string chunk_id")?;
        let scores = batch
            .column_by_name(column)
            .context("ranking score")?
            .as_any()
            .downcast_ref::<Float32Array>()
            .context("float ranking score")?;
        for i in 0..batch.num_rows() {
            out.push((ids.value(i).into(), scores.value(i)));
        }
    }
    Ok(())
}
pub fn chunks_batch(chunks: &[Chunk]) -> Result<RecordBatch> {
    let dimensions = chunks
        .first()
        .context("document has no indexable text")?
        .embedding
        .len();
    let embedding = FixedSizeListArray::from_iter_primitive::<arrow_array::types::Float32Type, _, _>(
        chunks
            .iter()
            .map(|c| Some(c.embedding.iter().copied().map(Some))),
        dimensions as i32,
    );
    let columns: Vec<(&str, ArrayRef)> = vec![
        (
            "chunk_id",
            Arc::new(StringArray::from_iter_values(
                chunks.iter().map(|c| &c.chunk_id),
            )),
        ),
        (
            "doc_id",
            Arc::new(StringArray::from_iter_values(
                chunks.iter().map(|c| &c.doc_id),
            )),
        ),
        (
            "text",
            Arc::new(StringArray::from_iter_values(
                chunks.iter().map(|c| &c.text),
            )),
        ),
        (
            "page",
            Arc::new(UInt32Array::from_iter_values(chunks.iter().map(|c| c.page))),
        ),
        (
            "heading_path",
            Arc::new(StringArray::from_iter_values(
                chunks
                    .iter()
                    .map(|c| serde_json::to_string(&c.heading_path).unwrap()),
            )),
        ),
        (
            "token_count",
            Arc::new(UInt32Array::from_iter_values(
                chunks.iter().map(|c| c.token_count as u32),
            )),
        ),
        ("embedding", Arc::new(embedding)),
    ];
    let schema = Arc::new(Schema::new(
        columns
            .iter()
            .map(|(name, array)| Field::new(*name, array.data_type().clone(), false))
            .collect::<Vec<_>>(),
    ));
    Ok(RecordBatch::try_new(
        schema,
        columns.into_iter().map(|(_, a)| a).collect(),
    )?)
}
pub fn documents_batch(documents: &[Document]) -> Result<RecordBatch> {
    let strings = |f: fn(usize, &Document) -> String| -> ArrayRef {
        Arc::new(StringArray::from_iter_values(
            documents.iter().enumerate().map(|(i, d)| f(i, d)),
        ))
    };
    let columns: Vec<(&str, ArrayRef)> = vec![
        ("doc_id", strings(|_, d| d.doc_id.clone())),
        (
            "file_name",
            strings(|i, d| format!("document-{:04}.{}", i + 1, d.kind)),
        ),
        ("title", strings(|i, _| format!("Document {}", i + 1))),
        ("type", strings(|_, d| d.kind.clone())),
        ("sha256", strings(|_, d| d.sha256.clone())),
        ("language", strings(|_, _| "und".into())),
        (
            "pages",
            Arc::new(UInt32Array::from_iter_values(
                documents.iter().map(|d| d.pages),
            )),
        ),
        (
            "bytes",
            Arc::new(arrow_array::UInt64Array::from_iter_values(
                documents.iter().map(|d| d.bytes),
            )),
        ),
    ];
    let schema = Arc::new(Schema::new(
        columns
            .iter()
            .map(|(n, a)| Field::new(*n, a.data_type().clone(), false))
            .collect::<Vec<_>>(),
    ));
    Ok(RecordBatch::try_new(
        schema,
        columns.into_iter().map(|(_, a)| a).collect(),
    )?)
}

impl crate::Store for State {
    fn put(
        &mut self,
        document: &Document,
        mtime: &str,
        generation: &str,
    ) -> crate::ComponentResult<()> {
        self.commit(document, mtime, generation)
            .map_err(|e| e.to_string())
    }
    fn get(&self, id: &str) -> crate::ComponentResult<Option<Document>> {
        self.documents()
            .map(|docs| docs.into_iter().find(|doc| doc.doc_id == id))
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn search_keeps_semantic_results_without_a_full_text_index() {
        check_search_without_fts(true).await;
    }

    #[tokio::test]
    async fn search_reports_unavailable_without_a_full_text_index_or_semantic_results() {
        check_search_without_fts(false).await;
    }

    async fn check_search_without_fts(has_semantic_results: bool) {
        let directory = tempfile::tempdir().unwrap();
        let mut state = State::open(&directory.path().canonicalize().unwrap()).unwrap();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let generation_dir = state.root.join("generations").join(&generation);
        std::fs::create_dir(&generation_dir).unwrap();
        let path = generation_dir.join("lance");
        let vector = vec![1.0, 0.0, 0.0];
        let document = Document {
            doc_id: "document".into(),
            path: "/source/document.txt".into(),
            sha256: "source-hash".into(),
            bytes: 15,
            pages: 1,
            kind: "txt".into(),
            needs_ocr_pages: vec![],
            chunks: vec![Chunk {
                chunk_id: "chunk".into(),
                doc_id: "document".into(),
                text: "Searchable text".into(),
                page: 1,
                heading_path: vec![],
                token_count: 2,
                embedding: vector.clone(),
            }],
        };
        let batch = chunks_batch(&document.chunks).unwrap();
        let schema = batch.schema();
        let batches = has_semantic_results.then_some(Ok(batch));
        let reader = RecordBatchIterator::new(batches.into_iter(), schema);
        lancedb::connect(path.to_str().unwrap())
            .execute()
            .await
            .unwrap()
            .create_table("chunks", Box::new(reader))
            .execute()
            .await
            .unwrap();
        serde_json::to_writer(
            std::fs::File::create(generation_dir.join("document.json")).unwrap(),
            &document,
        )
        .unwrap();
        state.commit(&document, "mtime", &generation).unwrap();

        assert!(search_generation(&path, "searchable", &vector, 1, true)
            .await
            .is_err());
        let report = state
            .search_with_availability("searchable", &vector, 1)
            .await
            .unwrap();
        assert_eq!(report.lexical_degraded.len(), 1);
        assert_eq!(report.lexical_degraded[0].generation, generation);
        assert_eq!(report.lexical_degraded[0].path, document.path);
        if has_semantic_results {
            assert_eq!(report.hits.len(), 1);
            assert_eq!(report.hits[0].chunk.chunk_id, "chunk");
            assert!(report.unavailable.is_empty());
        } else {
            assert!(report.hits.is_empty());
            assert_eq!(report.unavailable.len(), 1);
            assert_eq!(report.unavailable[0].generation, generation);
            assert_eq!(report.unavailable[0].path, document.path);
        }
        let blank = state
            .search_with_availability(" \t", &vector, 1)
            .await
            .unwrap();
        assert!(blank.lexical_degraded.is_empty());
        assert!(blank.unavailable.is_empty());
        assert_eq!(blank.hits.len(), report.hits.len());
    }

    #[test]
    fn wal_header_checks_protect_real_sqlite_commits() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join("state.sqlite")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE committed(value); INSERT INTO committed VALUES(42)").unwrap();
        let wal = root.path().join("state.sqlite-wal");
        assert!(!unusable_wal_header(&wal).unwrap());
        let mut bytes = std::fs::read(&wal).unwrap();
        bytes[16] ^= 1; // Salt is part of the header checksum.
        let damaged = root.path().join("damaged-wal");
        std::fs::write(&damaged, &bytes).unwrap();
        assert!(unusable_wal_header(&damaged).unwrap());
        let preserved = tempfile::tempdir().unwrap();
        drop(State::open(preserved.path()).unwrap());
        std::fs::write(preserved.path().join("state.sqlite-wal"), &bytes).unwrap();
        State::quarantine_orphan_wal(preserved.path()).unwrap();
        let prefix = format!(
            "{}.state.sqlite-wal.orphan-",
            preserved.path().file_name().unwrap().to_string_lossy()
        );
        assert!(std::fs::read_dir(preserved.path().parent().unwrap())
            .unwrap()
            .any(|entry| {
                let entry = entry.unwrap();
                entry.file_name().to_string_lossy().starts_with(&prefix) && {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        assert_eq!(
                            entry.metadata().unwrap().permissions().mode() & 0o777,
                            0o600
                        );
                    }
                    std::fs::read(entry.path()).unwrap() == bytes
                }
            }));
        for bytes in [vec![], vec![0; 31], vec![0; 32]] {
            std::fs::write(&damaged, bytes).unwrap();
            assert!(unusable_wal_header(&damaged).unwrap());
        }
    }

    #[cfg(unix)]
    #[test]
    fn wal_diagnostic_is_private_under_umask_022() {
        if std::env::var_os("VZ_WAL_UMASK_CHILD").is_some() {
            unsafe {
                libc::umask(0o022);
            }
            wal_header_checks_protect_real_sqlite_commits();
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "storage::tests::wal_diagnostic_is_private_under_umask_022",
                "--nocapture",
            ])
            .env("VZ_WAL_UMASK_CHILD", "1")
            .status()
            .expect("spawn isolated umask test helper");
        assert!(status.success());
    }

    #[test]
    fn corrupt_main_database_still_fails_after_diagnostic_copy() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("state.sqlite"), b"not a SQLite database").unwrap();
        let wal = root.path().join("state.sqlite-wal");
        std::fs::write(&wal, [0; 32]).unwrap();
        assert!(State::quarantine_orphan_wal(root.path()).is_err());
        assert_eq!(
            std::fs::read(root.path().join("state.sqlite")).unwrap(),
            b"not a SQLite database"
        );
        let prefix = format!(
            "{}.state.sqlite-wal.orphan-",
            root.path().file_name().unwrap().to_string_lossy()
        );
        assert!(std::fs::read_dir(root.path().parent().unwrap())
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(&prefix)));
    }

    #[test]
    fn review_content_observes_only_committed_rows_during_a_writer_transaction() {
        let root = tempfile::tempdir().unwrap();
        let state = State::open(root.path()).unwrap();
        let before = State::review_content(root.path()).unwrap();
        let tx = state.db.unchecked_transaction().unwrap();
        tx.execute("INSERT INTO index_metadata VALUES('test','pending')", [])
            .unwrap();
        assert_eq!(State::review_content(root.path()).unwrap(), before);
        tx.rollback().unwrap();
        assert_eq!(State::review_content(root.path()).unwrap(), before);
        state
            .db
            .execute("INSERT INTO index_metadata VALUES('test','published')", [])
            .unwrap();
        assert_ne!(State::review_content(root.path()).unwrap(), before);
    }

    #[test]
    fn review_content_lock_contention_is_bounded_and_named() {
        let root = tempfile::tempdir().unwrap();
        let state = State::open(root.path()).unwrap();
        let before = State::review_content(root.path()).unwrap();
        state
            .db
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        let start = std::time::Instant::now();
        let error = State::review_content(root.path()).unwrap_err();
        assert!(
            error.downcast_ref::<ReviewDatabaseBusy>().is_some(),
            "{error:#}"
        );
        // Allow SQLite open/retry jitter on loaded CI runners while catching hangs.
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        state.db.execute_batch("ROLLBACK").unwrap();
        drop(state);
        assert_eq!(State::review_content(root.path()).unwrap(), before);
    }

    #[test]
    fn review_failure_reasons_use_only_latest_failed_jobs_without_writes() {
        let root = tempfile::tempdir().unwrap();
        let state = State::open(root.path()).unwrap();
        for (path, status, reason) in [
            ("empty.txt", "failed", Some("old reason")),
            ("empty.txt", "failed", Some("document has no text")),
            ("recovered.txt", "failed", Some("old failure")),
            ("recovered.txt", "done", None),
            ("skipped.txt", "failed", Some("old failure")),
            ("skipped.txt", "skipped", None),
            ("unknown.txt", "failed", None),
            ("blank.txt", "failed", Some("")),
        ] {
            state
                .db
                .execute(
                    "INSERT INTO jobs(path,status,reason) VALUES(?1,?2,?3)",
                    params![path, status, reason],
                )
                .unwrap();
        }
        drop(state);
        let before = std::fs::read(root.path().join("state.sqlite")).unwrap();
        let reasons = State::review_failure_reasons(
            root.path(),
            &[
                "empty.txt",
                "recovered.txt",
                "skipped.txt",
                "unknown.txt",
                "blank.txt",
            ]
            .map(PathBuf::from),
        )
        .unwrap();
        assert_eq!(
            reasons,
            std::collections::BTreeMap::from([(
                PathBuf::from("empty.txt"),
                "document has no text".to_owned(),
            )])
        );
        assert_eq!(
            std::fs::read(root.path().join("state.sqlite")).unwrap(),
            before
        );
        assert!(!root.path().join("state.sqlite-wal").exists());
        assert!(!root.path().join("state.sqlite-shm").exists());
    }

    #[test]
    fn current_unindexed_candidates_can_exceed_fifty_thousand() {
        let root = tempfile::tempdir().unwrap();
        drop(State::open(root.path()).unwrap());
        let reasons =
            State::review_failure_reasons(root.path(), &vec![PathBuf::from("current"); 50_001])
                .unwrap();
        assert!(reasons.is_empty());
    }

    #[test]
    fn full_recipe_gate_refuses_same_dimension_model_changes() {
        let root = tempfile::tempdir().unwrap();
        let recipe: crate::engine::Recipe = serde_json::from_value(serde_json::json!({
            "model":"model-A", "sha256":"hash-A", "dimensions":4,
            "dtype":"float32", "pooling":"cls", "normalization":"l2",
            "tokenizer":"embedded", "max_tokens":512, "document_prefix":"",
            "query_prefix":"query: ", "chunker":{"version":"vz-1"},
            "llama_commit":crate::engine::LLAMA_COMMIT
        }))
        .unwrap();
        std::fs::write(
            root.path().join("recipe.json"),
            serde_json::to_vec(&recipe).unwrap(),
        )
        .unwrap();
        let (state, stored) = State::open_index(root.path(), &recipe).unwrap();
        assert_eq!(stored, recipe);
        drop(state);
        for field in ["model", "sha256"] {
            let mut changed = serde_json::to_value(&recipe).unwrap();
            changed[field] = "different-model".into();
            let changed = serde_json::from_value(changed).unwrap();
            let error = State::open_index(root.path(), &changed).err().unwrap();
            assert!(error.to_string().contains("re-index required"));
        }
        std::fs::write(root.path().join("recipe.json"), "invalid").unwrap();
        assert!(format!(
            "{:#}",
            State::open_index(root.path(), &recipe).err().unwrap()
        )
        .contains("re-index required"));
        std::fs::remove_file(root.path().join("recipe.json")).unwrap();
        assert!(format!(
            "{:#}",
            State::open_index(root.path(), &recipe).err().unwrap()
        )
        .contains("re-index required"));
    }
}

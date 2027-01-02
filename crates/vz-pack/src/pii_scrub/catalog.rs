//! Private scrub lineage, independent of the search index.
//! Operational rows contain only paths, measurements, digests and enumerated
//! outcomes. Notes are local customer/agent context. Only the desktop and its
//! authorized local socket read them. Never include them in packs or model input.
use super::{canonical_hash, check, handoff, Counts, Prepared, ScrubProvenanceReceipt};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use rustix::fs::{openat, statat, AtFlags, FileType, Mode, OFlags};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{File, Metadata},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};
use vz_core::estate_inventory::{open_inventory_source, validate_root_path};

#[cfg(test)]
mod tests;

const SCHEMA: &str = "
CREATE TABLE runs (
 run_id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind='scrub'),
 status TEXT NOT NULL CHECK(status IN ('running','completed','failed','cancelled','interrupted')),
 started_at TEXT NOT NULL, completed_at TEXT, actor TEXT NOT NULL,
 policy_mode TEXT NOT NULL CHECK(policy_mode IN ('relational_tokens','category_tags')),
 policy_sha256 TEXT NOT NULL, locale TEXT, strip_office_metadata INTEGER NOT NULL,
 neutralize_filenames INTEGER NOT NULL, blocklist_count INTEGER NOT NULL, allowlist_count INTEGER NOT NULL,
 discovery_scope TEXT NOT NULL, engine_version TEXT NOT NULL, source_roots_json TEXT NOT NULL,
 output_dir TEXT NOT NULL, cleaned_count INTEGER NOT NULL DEFAULT 0, skipped_count INTEGER NOT NULL DEFAULT 0,
 failed_count INTEGER NOT NULL DEFAULT 0, kept_columns_count INTEGER NOT NULL DEFAULT 0,
 readback_passed INTEGER NOT NULL DEFAULT 0, verification_scope TEXT NOT NULL DEFAULT 'unchecked'
 CHECK(verification_scope IN ('readback_passed','passed_with_exclusions','review_required','unchecked')),
 scrub_receipt_sha256 TEXT, output_manifest_sha256 TEXT, error_code TEXT
);
CREATE TABLE run_files (
 id INTEGER PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(run_id),
 source_path TEXT NOT NULL, source_sha256 TEXT, source_size INTEGER, source_mtime_ms INTEGER,
 outcome TEXT NOT NULL CHECK(outcome IN ('cleaned','skipped','failed')), reason_code TEXT,
 output_path TEXT, output_sha256 TEXT, output_size INTEGER, output_mtime_ms INTEGER,
 entity_counts_json TEXT NOT NULL, dropped_columns_count INTEGER NOT NULL, kept_columns_count INTEGER NOT NULL,
 kept_columns_coords_json TEXT NOT NULL, metadata_stripped INTEGER NOT NULL,
 verification_scope TEXT NOT NULL CHECK(verification_scope IN ('readback_passed','passed_with_exclusions','review_required','unchecked'))
);
CREATE INDEX files_run ON run_files(run_id,outcome);
CREATE INDEX files_source_hash ON run_files(source_sha256);
CREATE INDEX files_output_hash ON run_files(output_sha256);
CREATE INDEX files_source_path ON run_files(source_path);
CREATE INDEX files_output_path ON run_files(output_path);
CREATE INDEX runs_completed ON runs(completed_at);
CREATE INDEX runs_output ON runs(output_dir);
CREATE TABLE tags (
 target_kind TEXT NOT NULL CHECK(target_kind IN ('run','file','folder')), target_key TEXT NOT NULL,
 tag TEXT NOT NULL, author TEXT NOT NULL, created_at TEXT NOT NULL,
 PRIMARY KEY(target_kind,target_key,tag,author)
);
CREATE TABLE notes (
 id INTEGER PRIMARY KEY, target_kind TEXT NOT NULL CHECK(target_kind IN ('run','file','folder')),
 target_key TEXT NOT NULL, body TEXT NOT NULL, author TEXT NOT NULL, created_at TEXT NOT NULL,
 supersedes_id INTEGER UNIQUE REFERENCES notes(id)
);
CREATE INDEX notes_target ON notes(target_kind,target_key);
PRAGMA user_version=1;";

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn private_file(dir: &File, name: &str, create: bool) -> Result<Option<File>> {
    let mut flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if create {
        flags |= OFlags::CREATE;
    }
    let mode = Mode::from_raw_mode(0o600);
    let file = match openat(dir, name, flags, mode) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) if !create => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == dir.metadata()?.uid(),
        "unsafe_catalog"
    );
    if meta.mode() & 0o777 != 0o600 {
        rustix::fs::fchmod(&file, mode)?;
    }
    Ok(Some(file))
}

// Do not open and close a second descriptor on a live SQLite database.
// POSIX can release all process-owned record locks on close.
fn check_storage(dir: &File, name: &str, create: bool) -> Result<()> {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => {
            if create {
                private_file(dir, name, true)?;
            }
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
            && stat.st_nlink == 1
            && stat.st_uid == dir.metadata()?.uid(),
        "unsafe_catalog"
    );
    if stat.st_mode & 0o777 != 0o600 {
        private_file(dir, name, false)?;
    }
    Ok(())
}

pub struct Catalog {
    db: Connection,
    dir: File,
}

impl Catalog {
    pub fn open(home: &Path) -> Result<Self> {
        let home = home.canonicalize()?;
        let dir = handoff::directory(&home, true)?.context("catalog_unavailable")?;
        check_storage(&dir, "catalog.sqlite", true)?;
        for name in [
            "catalog.sqlite-wal",
            "catalog.sqlite-shm",
            "catalog.sqlite-journal",
        ] {
            check_storage(&dir, name, false)?;
        }
        let mut db = Connection::open_with_flags(
            home.join(".vectoraiz/catalog.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
        let journal: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        ensure!(journal == "wal", "catalog_unavailable");
        let version =
            |db: &Connection| db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0));
        if version(&db)? == 0 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if version(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            tx.commit()?;
        }
        ensure!(version(&db)? == 1, "unsupported_catalog_version");
        for name in ["catalog.sqlite-wal", "catalog.sqlite-shm"] {
            check_storage(&dir, name, false)?;
        }
        Ok(Self { db, dir })
    }

    pub fn latest_run_matches_binding(
        &self,
        binding: &super::cleaned_outputs::VerifiedExport,
    ) -> Result<bool> {
        let folder = binding.output_folder.to_str().context("invalid_output")?;
        let folder = folder
            .strip_prefix(r"\\?\")
            .unwrap_or(folder)
            .trim_end_matches('/');
        // Select the latest run before testing eligibility, including failed runs.
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM (
                SELECT * FROM runs
                WHERE rtrim(CASE WHEN substr(output_dir,1,4)='\\\\?\' THEN substr(output_dir,5)
                                 ELSE output_dir END, '/')=?1
                ORDER BY rowid DESC LIMIT 1
            ) WHERE run_id=?2 AND status='completed' AND readback_passed=1
                AND verification_scope='readback_passed' AND kept_columns_count=0 AND allowlist_count=0
                AND output_manifest_sha256=?3 AND scrub_receipt_sha256=?4)",
            params![folder, binding.batch_id, binding.output_manifest_sha256, binding.scrub_receipt_sha256],
            |row| row.get(0),
        )?)
    }

    // Only startup takes the exclusive lock. A second desktop instance must
    // leave another process's live export alone.
    fn run_lock(&self) -> Result<File> {
        private_file(&self.dir, "catalog.lock", true)?.context("catalog_unavailable")
    }

    pub fn recover(&self) -> Result<usize> {
        let lock = self.run_lock()?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(0),
            Err(error) => return Err(error.into()),
        }
        Ok(self.db.execute(
            "UPDATE runs SET status='interrupted',completed_at=?1,error_code='interrupted',
            verification_scope='review_required' WHERE status='running'",
            [now()],
        )?)
    }

    pub(super) fn start(self, plan: &Prepared, id: &str, actor: &str) -> Result<Running> {
        target("run", id)?;
        let lock = self.run_lock()?;
        lock.lock_shared()?;
        let policy = &plan.policy;
        let mode = match policy.mode {
            super::Mode::RelationalTokens => "relational_tokens",
            super::Mode::CategoryTags => "category_tags",
        };
        self.db.execute("INSERT INTO runs (run_id,kind,status,started_at,actor,policy_mode,policy_sha256,locale,
            strip_office_metadata,neutralize_filenames,blocklist_count,allowlist_count,discovery_scope,
            engine_version,source_roots_json,output_dir)
            VALUES (?1,'scrub','running',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![id,now(),actor,mode,canonical_hash(policy)?,
                policy.locale.map(serde_json::to_value).transpose()?.and_then(|v|v.as_str().map(str::to_owned)),
                policy.strip_office_metadata,policy.neutralize_filenames,policy.blocklist_terms.len(),
                policy.allowlist_terms.len(),if plan.scope.excluded_files.is_empty() {"selected_roots"} else {"filtered"},
                env!("CARGO_PKG_VERSION"),serde_json::to_string(&plan.preview.resolved_source_roots)?,plan.preview.resolved_output_dir])?;
        Ok(Running {
            catalog: self,
            id: id.to_owned(),
            _lock: lock,
            closed: false,
        })
    }
}

pub(super) struct Running {
    catalog: Catalog,
    id: String,
    _lock: File,
    closed: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.catalog.db.execute("UPDATE runs SET status='failed', completed_at=?1,
                verification_scope='review_required', error_code='worker_failed' WHERE run_id=?2 AND status='running'",
                params![now(),self.id]);
        }
    }
}

pub(super) fn mtime(meta: &Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1000)
        .saturating_add(meta.mtime_nsec() / 1_000_000)
}

#[derive(Clone, serde::Serialize)]
pub(super) struct ColumnCoord {
    column: usize,
    output_index: usize,
    sheet: Option<usize>,
}

impl ColumnCoord {
    // CSV and Parquet use zero-based input and output positions. XLSX uses
    // worksheet part numbers and column letters, never worksheet/header text.
    pub(super) fn new(index: usize, output_index: usize, kind: &str, identity: &str) -> Self {
        let mut coord = Self {
            column: index,
            output_index,
            sheet: None,
        };
        if kind == "xlsx" {
            if let Some((sheet, letters)) = identity.split_once('/') {
                coord.sheet = sheet.strip_prefix("sheet").and_then(|n| n.parse().ok());
                if !letters.is_empty()
                    && letters.len() <= 3
                    && letters.bytes().all(|b| b.is_ascii_uppercase())
                {
                    coord.column = letters
                        .bytes()
                        .fold(0, |n, b| n * 26 + usize::from(b - b'A' + 1))
                        - 1;
                }
            }
        }
        coord
    }
}

#[derive(Default)]
pub(super) struct FileRecord {
    pub path: PathBuf,
    pub hash: Option<String>,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub reason: Option<&'static str>,
    pub output: Option<(PathBuf, String, u64, i64)>,
    pub counts: Counts,
    pub dropped: u64,
    pub kept: Vec<ColumnCoord>,
    pub stripped: bool,
}

pub(super) fn verification(passed: bool, kept: u64) -> &'static str {
    match (passed, kept) {
        (true, 0) => "readback_passed",
        (true, _) => "passed_with_exclusions",
        _ => "review_required",
    }
}

impl Running {
    pub(super) fn finish(
        mut self,
        receipt: &ScrubProvenanceReceipt,
        files: &[FileRecord],
        error: Option<&str>,
    ) -> Result<()> {
        let tx = self.catalog.db.transaction()?;
        let mut skipped = 0;
        let mut failed = 0;
        {
            let mut insert = tx.prepare("INSERT INTO run_files (run_id,source_path,source_sha256,source_size,
                source_mtime_ms,outcome,reason_code,output_path,output_sha256,output_size,output_mtime_ms,
                entity_counts_json,dropped_columns_count,kept_columns_count,kept_columns_coords_json,
                metadata_stripped,verification_scope) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)")?;
            for file in files {
                let output = file
                    .output
                    .as_ref()
                    .filter(|_| receipt.zero_leak_readback_passed);
                let (outcome, reason, scope) = if let Some(reason) = file.reason {
                    skipped += 1;
                    ("skipped", Some(reason), "unchecked")
                } else if output.is_some() {
                    ("cleaned", None, verification(true, file.kept.len() as u64))
                } else {
                    failed += 1;
                    ("failed", error, "review_required")
                };
                insert.execute(params![
                    self.id,
                    file.path.to_string_lossy(),
                    file.hash,
                    file.size,
                    file.mtime,
                    outcome,
                    reason,
                    output.map(|o| o.0.to_string_lossy()),
                    output.map(|o| &o.1),
                    output.map(|o| o.2),
                    output.map(|o| o.3),
                    serde_json::to_string(&file.counts)?,
                    file.dropped,
                    file.kept.len(),
                    serde_json::to_string(&file.kept)?,
                    file.stripped && output.is_some(),
                    scope
                ])?;
            }
        }
        let status = if receipt.status == "done" {
            "completed"
        } else {
            &receipt.status
        };
        ensure!(tx.execute("UPDATE runs SET status=?1,completed_at=?2,cleaned_count=?3,skipped_count=?4,
            failed_count=?5,kept_columns_count=?6,readback_passed=?7,verification_scope=?8,
            scrub_receipt_sha256=?9,output_manifest_sha256=?10,error_code=?11 WHERE run_id=?12 AND status='running'",
            params![status,receipt.completed_at,receipt.files_processed,skipped,failed,receipt.kept_columns_count,
                receipt.zero_leak_readback_passed,receipt.verification_scope,receipt.scrub_receipt_sha256,
                receipt.output_manifest_sha256,error,self.id])?==1,"catalog_run_closed");
        tx.commit()?;
        self.closed = true;
        Ok(())
    }
}

fn digest(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

fn target(kind: &str, key: &str) -> Result<()> {
    ensure!(
        !key.is_empty() && key.len() <= 4096 && !key.contains('\0'),
        "invalid_target"
    );
    match kind {
        "folder" => validate_root_path(Path::new(key))?,
        "run" => ensure!(
            key.len() <= 128 && !key.chars().any(char::is_control),
            "invalid_target"
        ),
        "file" => ensure!(
            digest(key) && key == key.to_ascii_lowercase(),
            "invalid_target"
        ),
        _ => anyhow::bail!("invalid_target"),
    }
    Ok(())
}

fn note(
    tx: &Transaction<'_>,
    kind: &str,
    key: &str,
    body: &str,
    author: &str,
    previous: Option<i64>,
) -> Result<i64> {
    target(kind, key)?;
    ensure!(
        !body.trim().is_empty() && body.len() <= 8192 && !body.contains('\0'),
        "invalid_note"
    );
    if let Some(id) = previous {
        ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM notes WHERE id=?1 AND target_kind=?2 AND target_key=?3 AND author=?4)",
            params![id,kind,key,author],|r|r.get::<_,bool>(0))?,"invalid_note_parent");
    }
    tx.execute("INSERT INTO notes(target_kind,target_key,body,author,created_at,supersedes_id) VALUES (?1,?2,?3,?4,?5,?6)",
        params![kind,key,body,author,now(),previous])?;
    Ok(tx.last_insert_rowid())
}

fn tag(
    tx: &Transaction<'_>,
    kind: &str,
    key: &str,
    value: &str,
    author: &str,
    remove: bool,
) -> Result<()> {
    target(kind, key)?;
    ensure!(
        !value.trim().is_empty() && value.len() <= 128 && !value.chars().any(char::is_control),
        "invalid_tag"
    );
    if remove {
        tx.execute(
            "DELETE FROM tags WHERE target_kind=?1 AND target_key=?2 AND tag=?3 AND author=?4",
            params![kind, key, value, author],
        )?;
    } else {
        tx.execute(
            "INSERT OR IGNORE INTO tags VALUES (?1,?2,?3,?4,?5)",
            params![kind, key, value, author, now()],
        )?;
    }
    Ok(())
}

impl Catalog {
    pub fn add_note(
        &mut self,
        kind: &str,
        key: &str,
        body: &str,
        previous: Option<i64>,
    ) -> Result<i64> {
        let tx = self.db.transaction()?;
        let id = note(&tx, kind, key, body, "user", previous)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn set_tag(&mut self, kind: &str, key: &str, value: &str, remove: bool) -> Result<()> {
        let tx = self.db.transaction()?;
        tag(&tx, kind, key, value, "user", remove)?;
        tx.commit()?;
        Ok(())
    }

    pub fn ai_action(
        &mut self,
        agent: &str,
        kind: &str,
        key: &str,
        explanation: &str,
        change: Option<Change<'_>>,
    ) -> Result<Value> {
        let actor = format!("ai:{agent}");
        ensure!(
            !agent.trim().is_empty() && agent.len() <= 256 && !agent.chars().any(char::is_control),
            "invalid_actor"
        );
        let tx = self.db.transaction()?;
        let mut reply = json!({"author":actor});
        match change {
            Some(Change::Note(body, previous)) => {
                reply["id"] = json!(note(&tx, kind, key, body, &actor, previous)?)
            }
            Some(Change::Tag(value, remove)) => tag(&tx, kind, key, value, &actor, remove)?,
            None => (),
        }
        reply["explanation_id"] = json!(note(&tx, kind, key, explanation, &actor, None)?);
        tx.commit()?;
        Ok(reply)
    }
}

pub enum Change<'a> {
    Note(&'a str, Option<i64>),
    Tag(&'a str, bool),
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub search: Option<String>,
}

impl Page {
    fn bounds(&self) -> (usize, usize, &str) {
        (
            self.offset.unwrap_or_default(),
            self.limit.unwrap_or(50).min(200),
            self.search.as_deref().unwrap_or_default(),
        )
    }
}

// These queries only select operational columns or explicitly requested local
// annotations. JSON fields are decoded at the boundary, with booleans restored.
fn row_value(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    use rusqlite::types::ValueRef;
    let mut object = serde_json::Map::new();
    for (i, name) in row.as_ref().column_names().iter().enumerate() {
        let value = match row.get_ref(i)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n)
                if matches!(
                    *name,
                    "readback_passed"
                        | "strip_office_metadata"
                        | "neutralize_filenames"
                        | "metadata_stripped"
                ) =>
            {
                json!(n != 0)
            }
            ValueRef::Integer(n) => json!(n),
            ValueRef::Text(s) if name.ends_with("_json") => {
                serde_json::from_slice(s).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        i,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?
            }
            ValueRef::Text(_) => json!(row.get::<_, String>(i)?),
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        object.insert((*name).to_owned(), value);
    }
    Ok(Value::Object(object))
}

fn disk_state(root: &Path, path: &Path, size: u64, modified: i64) -> &'static str {
    let result = open_inventory_source(path, false, None).and_then(|f| Ok(f.metadata()?));
    classify_disk_state(root, result, size, modified)
}

fn classify_disk_state(
    root: &Path,
    result: Result<Metadata>,
    size: u64,
    modified: i64,
) -> &'static str {
    match result {
        Ok(meta) if !meta.is_file() => "unavailable",
        Ok(meta) if meta.len() == size && mtime(&meta) == modified => "present",
        Ok(_) => "possibly_changed",
        Err(e) if not_found(&e) => absent_state(root),
        Err(_) => "unavailable",
    }
}

fn not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

fn absent_state(root: &Path) -> &'static str {
    if open_inventory_source(root, true, None).is_ok() {
        "missing"
    } else {
        "unavailable"
    }
}

// Leave room for the app and SQLite under macOS's default soft descriptor limit.
const MAX_OPEN_PARENTS: usize = 32;

#[derive(Default)]
struct ParentCache {
    // A failed parent lookup records only whether an ancestor was absent.
    // The output root can differ between rows sharing the same parent.
    parents: HashMap<PathBuf, std::result::Result<File, bool>>,
}

impl ParentCache {
    fn disk_state(&mut self, root: &Path, path: &Path, size: u64, modified: i64) -> &'static str {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return disk_state(root, path, size, modified);
        };
        if validate_root_path(path).is_err() {
            return disk_state(root, path, size, modified);
        }
        if !self.parents.contains_key(parent) {
            if self.parents.len() == MAX_OPEN_PARENTS {
                self.parents.clear();
            }
            let opened = open_inventory_source(parent, true, None);
            if opened.as_ref().is_err_and(fd_exhausted) {
                self.parents.clear();
                return disk_state(root, path, size, modified);
            }
            self.parents
                .insert(parent.to_owned(), opened.map_err(|e| not_found(&e)));
        }
        let dir = match &self.parents[parent] {
            Ok(dir) => dir,
            Err(true) => return absent_state(root),
            Err(false) => return "unavailable",
        };
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let result = openat(dir, name, flags, Mode::empty())
            .map_err(std::io::Error::from)
            .and_then(|fd| File::from(fd).metadata())
            .map_err(anyhow::Error::from);
        if result.as_ref().is_err_and(fd_exhausted) {
            self.parents.clear();
            return disk_state(root, path, size, modified);
        }
        classify_disk_state(root, result, size, modified)
    }
}

fn fd_exhausted(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.raw_os_error() == Some(rustix::io::Errno::MFILE.raw_os_error()))
}

fn row_state(
    row: &rusqlite::Row<'_>,
    state: impl FnOnce(&Path, &Path, u64, i64) -> &'static str,
) -> rusqlite::Result<Option<&'static str>> {
    let Some(path) = row.get::<_, Option<String>>("output_path")? else {
        return Ok(None);
    };
    let root: String = row.get("output_dir")?;
    Ok(Some(state(
        Path::new(&root),
        Path::new(&path),
        row.get("output_size")?,
        row.get("output_mtime_ms")?,
    )))
}

fn file_value(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut value = row_value(row)?;
    if let Some(state) = row_state(row, disk_state)? {
        value["disk_state"] = json!(state);
    }
    Ok(value)
}

const FILES: &str = "SELECT f.*,r.output_dir,r.policy_mode,r.completed_at,r.actor,r.status,
    r.verification_scope AS run_verification_scope,r.kept_columns_count AS run_kept_columns_count
    FROM run_files f JOIN runs r USING(run_id)";

impl Catalog {
    /// Recorded issues only. Live file checks belong to the attention view.
    pub fn ai_stage_counts(&self) -> Result<(u64, u64)> {
        Ok(self.db.query_row(
            "SELECT (SELECT count(*) FROM runs),
                    (SELECT count(*) FROM run_files WHERE outcome <> 'cleaned'
                     OR kept_columns_count > 0 OR verification_scope <> 'readback_passed')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    pub fn runs(&self, page: &Page) -> Result<Vec<Value>> {
        self.search_runs(page, false)
    }

    pub fn runs_redacted(&self, page: &Page) -> Result<Vec<Value>> {
        self.search_runs(page, true)
    }

    fn search_runs(&self, page: &Page, redacted: bool) -> Result<Vec<Value>> {
        let (offset, limit, search) = page.bounds();
        let fields = if redacted {
            "instr(lower(scrub_receipt_sha256),lower(?1)) OR instr(lower(output_manifest_sha256),lower(?1))"
        } else {
            "instr(lower(output_dir),lower(?1)) OR instr(lower(source_roots_json),lower(?1)) OR instr(lower(actor),lower(?1))"
        };
        let mut stmt = self.db.prepare(&format!(
            "SELECT * FROM runs WHERE ?1='' OR instr(lower(run_id),lower(?1)) OR
            {fields} ORDER BY completed_at DESC,rowid DESC LIMIT ?2 OFFSET ?3"
        ))?;
        let rows = stmt.query_map(params![search, limit, offset], row_value)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn files(
        &self,
        run: Option<&str>,
        filter: Option<&str>,
        page: &Page,
    ) -> Result<Vec<Value>> {
        self.search_files(run, filter, page, false)
    }

    pub fn files_redacted(
        &self,
        run: Option<&str>,
        filter: Option<&str>,
        page: &Page,
    ) -> Result<Vec<Value>> {
        self.search_files(run, filter, page, true)
    }

    fn search_files(
        &self,
        run: Option<&str>,
        filter: Option<&str>,
        page: &Page,
        redacted: bool,
    ) -> Result<Vec<Value>> {
        let filter = filter.unwrap_or("all");
        ensure!(
            matches!(
                filter,
                "all" | "cleaned" | "skipped" | "failed" | "needs_attention"
            ),
            "invalid_filter"
        );
        let (offset, limit, search) = page.bounds();
        let attention = filter == "needs_attention";
        let condition = if attention {
            "f.verification_scope <> 'readback_passed'"
        } else {
            "(?2='all' OR f.outcome=?2)"
        };
        let fields = if redacted {
            "instr(lower(f.run_id),lower(?3)) OR instr(lower(f.source_sha256),lower(?3))
                OR instr(lower(f.output_sha256),lower(?3)) OR CAST(f.id AS TEXT)=?3"
        } else {
            "instr(lower(f.source_path),lower(?3)) OR instr(lower(f.output_path),lower(?3))"
        };
        let matching = format!("(?1 IS NULL OR f.run_id=?1) AND (?3='' OR {fields})");
        let sql = format!(
            "{FILES} WHERE {matching} AND {condition} ORDER BY f.id DESC LIMIT ?4 OFFSET ?5"
        );
        let mut stmt = self.db.prepare(&sql)?;
        let rows = stmt.query_map(params![run, filter, search, limit, offset], file_value)?;
        let mut results = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if !attention || results.len() == limit {
            return Ok(results);
        }

        // Recorded issues come first. Only inspect the live filesystem when
        // a page extends beyond these rows. Never cache a trusted disk badge.
        let mut skip = if results.is_empty() && offset > 0 {
            let count: usize = self.db.query_row(
                &format!("SELECT count(*) FROM run_files f WHERE {matching} AND {condition}"),
                params![run, filter, search],
                |r| r.get(0),
            )?;
            offset.saturating_sub(count)
        } else {
            0
        };
        let mut stmt=self.db.prepare(&format!("{FILES} WHERE {matching} AND f.verification_scope='readback_passed' ORDER BY f.id DESC"))?;
        let mut rows = stmt.query(params![run, filter, search])?;
        let mut parents = ParentCache::default();
        while results.len() < limit {
            let Some(row) = rows.next()? else { break };
            let state = row_state(row, |root, path, size, modified| {
                parents.disk_state(root, path, size, modified)
            })?;
            if state == Some("present") {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let mut value = row_value(row)?;
            value["disk_state"] = json!(state);
            results.push(value);
        }
        Ok(results)
    }

    pub fn history(&self, key: &str) -> Result<Value> {
        let mut hashes = BTreeSet::new();
        let mut pending = Vec::new();
        let mut ids = BTreeSet::new();
        if digest(key) {
            pending.push(key.to_ascii_lowercase());
        } else {
            let id = key.parse::<i64>()?;
            let pair = self.db.query_row(
                "SELECT source_sha256,output_sha256 FROM run_files WHERE id=?1",
                [id],
                |r| Ok([r.get::<_, Option<String>>(0)?, r.get(1)?]),
            )?;
            pending.extend(pair.into_iter().flatten());
            ids.insert(id);
        }
        // Follow content edges across successive exports, including renamed copies.
        let mut edges=self.db.prepare("SELECT id,source_sha256,output_sha256 FROM run_files WHERE source_sha256=?1 OR output_sha256=?1")?;
        while let Some(hash) = pending.pop() {
            if !hashes.insert(hash.clone()) {
                continue;
            }
            let mut rows = edges.query([hash])?;
            while let Some(row) = rows.next()? {
                if ids.insert(row.get::<_, i64>(0)?) {
                    for i in [1, 2] {
                        if let Some(other) = row.get::<_, Option<String>>(i)? {
                            pending.push(other);
                        }
                    }
                }
            }
        }
        let mut files = Vec::new();
        let mut runs = BTreeSet::new();
        let mut folders = BTreeSet::new();
        let mut stmt = self.db.prepare(&format!("{FILES} WHERE f.id=?1"))?;
        for id in ids {
            let value = stmt.query_row([id], file_value)?;
            runs.insert(value["run_id"].as_str().context("missing_run")?.to_owned());
            folders.insert(
                value["output_dir"]
                    .as_str()
                    .context("missing_folder")?
                    .to_owned(),
            );
            if let Some(parent) = value["source_path"]
                .as_str()
                .and_then(|p| Path::new(p).parent())
            {
                folders.insert(parent.to_string_lossy().into_owned());
            }
            files.push(value);
        }
        files.sort_by(|a, b| a["completed_at"].as_str().cmp(&b["completed_at"].as_str()));
        let mut notes = Vec::new();
        let mut tags = Vec::new();
        let mut note_query = self
            .db
            .prepare("SELECT * FROM notes WHERE target_kind=?1 AND target_key=?2")?;
        let mut tag_query = self
            .db
            .prepare("SELECT * FROM tags WHERE target_kind=?1 AND target_key=?2")?;
        for (kind, keys) in [("run", runs), ("file", hashes), ("folder", folders)] {
            for target in keys {
                for row in note_query.query_map(params![kind, target], row_value)? {
                    notes.push(row?);
                }
                for row in tag_query.query_map(params![kind, target], row_value)? {
                    tags.push(row?);
                }
            }
        }
        notes.sort_by_key(|v| v["id"].as_i64());
        Ok(json!({"files":files,"notes":notes,"tags":tags}))
    }

    pub fn sweep(&self, run: Option<&str>, cancel: &AtomicBool) -> Result<Value> {
        let mut stmt=self.db.prepare("SELECT r.output_dir,f.output_path,f.output_size,f.output_mtime_ms
            FROM run_files f JOIN runs r USING(run_id) WHERE f.outcome='cleaned' AND (?1 IS NULL OR f.run_id=?1)")?;
        let mut rows = stmt.query([run])?;
        let mut counts = BTreeMap::from([
            ("present", 0),
            ("possibly_changed", 0),
            ("missing", 0),
            ("unavailable", 0),
        ]);
        while let Some(row) = rows.next()? {
            check(cancel)?;
            let root: String = row.get(0)?;
            let path: String = row.get(1)?;
            let state = disk_state(Path::new(&root), Path::new(&path), row.get(2)?, row.get(3)?);
            *counts.entry(state).or_default() += 1;
        }
        Ok(json!(counts))
    }
}

#[derive(Default, serde::Serialize)]
pub struct Verification {
    pub verified: bool,
    #[serde(skip)]
    pub outputs: vz_core::index::VerifiedOutputs,
    #[serde(skip)]
    pub verified_export: Option<super::cleaned_outputs::VerifiedExport>,
    pub mixed_relational_runs: bool,
    pub run_ids: BTreeSet<String>,
    pub files: Vec<CheckedFile>,
    pub kept_columns_count: u64,
    pub verification_scope: &'static str,
}

#[derive(serde::Serialize)]
pub struct CheckedFile {
    path: PathBuf,
    disk_state: &'static str,
}

impl Verification {
    fn record(&mut self, path: PathBuf, state: &'static str) {
        self.files.push(CheckedFile {
            path,
            disk_state: state,
        });
    }
}

fn hash_output(path: &Path) -> Result<String> {
    let file = open_inventory_source(path, false, None)?;
    let before = file.metadata()?;
    let (_, hash) = crate::hash_reader(&file, &|| Ok(()))?;
    let after = open_inventory_source(path, false, None)?.metadata()?;
    ensure!(
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.len() == after.len()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "output_changed"
    );
    Ok(hash)
}

impl Catalog {
    /// An index of an ancestor or a subfolder also intersects tracked outputs.
    /// A completely unrelated source bypasses hashing.
    pub fn index_gate(&self, home: &Path, folder: &Path) -> Result<Option<Verification>> {
        let folder = folder
            .canonicalize()
            .unwrap_or_else(|_| folder.to_path_buf());
        let batches = super::cleaned_outputs::list(home)?;
        let mut stmt=self.db.prepare("SELECT DISTINCT output_dir FROM runs WHERE status IN ('completed','running','interrupted')")?;
        let roots = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut tracked = BTreeSet::new();
        for root in roots {
            let path = PathBuf::from(root?);
            if path.starts_with(&folder) || folder.starts_with(&path) {
                tracked.insert(path);
            }
        }
        for item in &batches {
            let path = &item.batch.output_folder;
            if path.starts_with(&folder) || folder.starts_with(path) {
                tracked.insert(path.clone());
            }
        }
        if tracked.is_empty() {
            return Ok(None);
        }
        let mut result = Verification::default();
        let mut all_absent = true;
        for root in tracked {
            // Protect even absent roots against files appearing before the walk.
            result.outputs.roots.push(root.clone());
            // The index walker never follows links below the selected directory.
            // A deleted descendant cannot contribute documents to this scan.
            if let Ok(relative) = root.strip_prefix(&folder) {
                let mut path = folder.clone();
                let mut reachable = true;
                for component in relative.components() {
                    path.push(component);
                    match path.symlink_metadata() {
                        Ok(meta) if meta.is_dir() => {}
                        Ok(_) => {
                            reachable = false;
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            reachable = false;
                            break;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                if !reachable {
                    continue;
                }
            }
            all_absent = false;
            self.verify_into(&root, &batches, &mut result)?;
        }
        result.finalize(all_absent);
        // Only a direct scan of one export can bind its verified run.
        if !result.verified || result.outputs.roots.as_slice() != [folder.as_path()] {
            result.verified_export = None;
        }
        Ok(Some(result))
    }

    pub fn verify_folder(&self, home: &Path, folder: &Path) -> Result<Verification> {
        validate_root_path(folder)?;
        let mut report = Verification::default();
        self.verify_into(folder, &super::cleaned_outputs::list(home)?, &mut report)?;
        report.finalize(false);
        Ok(report)
    }

    fn verify_into(
        &self,
        folder: &Path,
        batches: &[super::cleaned_outputs::Tracked],
        report: &mut Verification,
    ) -> Result<()> {
        let root = folder.to_str().context("invalid_output")?;
        let run=self.db.query_row("SELECT run_id,status,policy_mode,kept_columns_count,
            CASE WHEN readback_passed=1 AND verification_scope='readback_passed' AND kept_columns_count=0 AND allowlist_count=0
                THEN output_manifest_sha256 END, scrub_receipt_sha256 FROM runs
            WHERE output_dir=?1 AND status IN ('completed','running','interrupted') ORDER BY rowid DESC LIMIT 1",
            [root],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,u64>(3)?,
                r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?))).optional()?;
        let mut expected = BTreeMap::new();
        let mut legacy = None;
        if let Some((id, status, mode, kept, manifest, receipt)) = run {
            if status != "completed" {
                report.record(folder.to_owned(), "unverified");
                return Ok(());
            }
            if mode == "relational_tokens" {
                report.run_ids.insert(id.clone());
            }
            report.kept_columns_count += kept;
            if let (Some(manifest), Some(receipt)) = (manifest, receipt) {
                report.verified_export = Some(super::cleaned_outputs::VerifiedExport {
                    batch_id: id.clone(),
                    output_folder: folder.to_owned(),
                    output_manifest_sha256: manifest,
                    scrub_receipt_sha256: receipt,
                    verification_scope: "readback_passed".into(),
                    kept_columns_count: 0,
                    allowlist_terms_count: Some(0),
                });
            }
            let mut stmt=self.db.prepare("SELECT output_path,output_sha256 FROM run_files WHERE run_id=?1
                AND outcome='cleaned' AND verification_scope IN ('readback_passed','passed_with_exclusions')")?;
            let rows = stmt.query_map([id], |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    r.get::<_, String>(1)?,
                ))
            })?;
            for row in rows {
                let (path, hash) = row?;
                expected.insert(path, hash);
            }
            if expected.is_empty() {
                report.record(folder.to_owned(), "unverified");
            }
        } else if let Some(batch) = batches
            .iter()
            .map(|t| &t.batch)
            .find(|b| b.output_folder == folder)
        {
            // Slice-0 exports only have a digest of the relative-path/hash map.
            legacy = Some(&batch.output_manifest_sha256);
            report.kept_columns_count += batch.kept_columns_count;
            if batch.policy_mode == "relational_tokens" {
                report.run_ids.insert(batch.id.clone());
            }
        }
        if open_inventory_source(folder, true, None).is_err() {
            report.record(folder.to_owned(), "unavailable");
            return Ok(());
        }
        let mut manifest = BTreeMap::new();
        let mut matches=self.db.prepare("SELECT DISTINCT run_id FROM run_files JOIN runs USING(run_id)
            WHERE output_sha256=?1 AND outcome='cleaned' AND status='completed' AND policy_mode='relational_tokens'")?;
        for entry in walkdir::WalkDir::new(folder)
            .follow_links(false)
            .follow_root_links(false)
        {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type().is_dir() {
                continue;
            }
            if entry.file_name() == ".DS_Store"
                && entry.file_type().is_file()
                && !expected.contains_key(path)
            {
                continue;
            }
            let wanted = expected.remove(path);
            let state = if !entry.file_type().is_file() {
                "unverified"
            } else if let Ok(hash) = hash_output(path) {
                if wanted.as_ref() == Some(&hash) {
                    report.outputs.digests.insert(path.to_owned(), hash);
                    "present"
                } else {
                    for id in matches.query_map([&hash], |r| r.get::<_, String>(0))? {
                        report.run_ids.insert(id?);
                    }
                    if legacy.is_some() {
                        manifest.insert(
                            path.strip_prefix(folder)?
                                .to_str()
                                .context("invalid_output")?
                                .to_owned(),
                            hash.clone(),
                        );
                        report.outputs.digests.insert(path.to_owned(), hash);
                        "present"
                    } else if wanted.is_some() {
                        "modified_since_verification"
                    } else {
                        "unverified"
                    }
                }
            } else {
                "unavailable"
            };
            report.record(path.to_owned(), state);
        }
        for path in expected.into_keys() {
            report.record(path, "missing");
        }
        if let Some(hash) = legacy {
            if &canonical_hash(&manifest)? != hash {
                report.record(folder.to_owned(), "modified_since_verification");
            }
        }
        Ok(())
    }
}

impl Verification {
    fn finalize(&mut self, all_absent: bool) {
        self.mixed_relational_runs = self.run_ids.len() > 1;
        self.verified = !self.mixed_relational_runs
            && (all_absent || !self.files.is_empty())
            && self.files.iter().all(|f| f.disk_state == "present");
        self.verification_scope = verification(self.verified, self.kept_columns_count);
    }
}

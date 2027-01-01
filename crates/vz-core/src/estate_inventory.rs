//! Local estate intake. Physical source bytes and logical sale projections
//! have separate lifetimes and accounting.
use crate::{
    estate_mail::{self, MailItem, MessageSpan},
    index,
    office::projection,
    pipeline::sha256,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const VERSION: u32 = 1;
const DOCUMENT_BYTES: u64 = 512_000_000;
const CSV_BYTES: usize = 16 * 1024 * 1024;
const CSV_CELL_BYTES: usize = 1024 * 1024;
const CSV_CELLS: usize = 250_000;
const RESULT_BYTES: u64 = 96 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Extracted,
    Container,
    Directory,
    Symlink,
    Special,
    PrivateStorage,
    Unsupported,
    Unreadable,
    RootUnavailable,
    Malformed,
    Limit,
    NeedsOcr,
    VisibilityUnproven,
    WorkerFailed,
    Interrupted,
    SourceChanged,
}

impl Status {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Extracted => "Extracted",
            Self::Container => "Mail container",
            Self::Directory => "Folder",
            Self::Symlink => "Symlink skipped",
            Self::Special => "Non-regular file skipped",
            Self::PrivateStorage => "Private review storage skipped",
            Self::Unsupported => "Unsupported format or encoding",
            Self::Unreadable => "Could not read this source",
            Self::RootUnavailable => "Folder or mounted drive is unavailable",
            Self::Malformed => "Malformed or corrupt source",
            Self::Limit => "Extraction resource limit exceeded",
            Self::NeedsOcr => "OCR coverage is required",
            Self::VisibilityUnproven => "Text visibility could not be verified",
            Self::WorkerFailed => "The inventory parser did not complete",
            Self::Interrupted => "Inventory traversal was interrupted",
            Self::SourceChanged => "Source changed or is no longer available",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    PhysicalFile,
    Message,
    Attachment,
    SkippedEntry,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Row {
    pub item_id: i64,
    pub root_id: i64,
    pub parent_id: Option<i64>,
    pub kind: Kind,
    pub relative_path: Option<String>,
    /// Lossless path relative to the selected root, present for filesystem rows.
    pub relative_path_hex: Option<String>,
    pub folder: String,
    pub ordinal: Option<u32>,
    pub format: String,
    pub size: Option<u64>,
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub content_date: Option<i64>,
    pub source_revision: Option<String>,
    pub message_span: Option<MessageSpan>,
    pub mime_part: Vec<u16>,
    pub status: Status,
    pub reason: String,
}

impl Row {
    fn set_status(&mut self, status: Status) {
        self.status = status;
        self.reason = status.reason().into();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Pending,
    Complete,
    Incomplete,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Traversal {
    pub root_id: i64,
    pub item_id: Option<i64>,
    pub walk: Completeness,
    pub reason: Option<Status>,
}

// Keep rows inline to avoid a heap allocation for each inventory row emitted.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Row(Row),
    Traversal(Traversal),
    Root {
        root_id: i64,
        root_revision: Option<String>,
        state: Completeness,
        reason: Option<Status>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Unit {
    pub location: String,
    pub value: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Extraction {
    pub status: Status,
    pub units: Vec<Unit>,
    /// Verified XLSX header cell locations and the inclusive end row of each column.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub table_columns: BTreeMap<String, u32>,
}

impl Extraction {
    pub(crate) fn with_status(status: Status) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }

    pub(crate) fn add(&mut self, location: String, value: String) {
        self.units.push(Unit { location, value });
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ExtractionInput {
    Document { path: PathBuf, format: String },
    Message { mbox: bool },
}

#[derive(Deserialize, Serialize)]
pub struct ExtractionJob {
    pub input: ExtractionInput,
    pub pdfium: Option<PathBuf>,
    pub output: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum ExtractionResult {
    Document { extraction: Extraction },
    Message { items: Vec<MailItem> },
}

impl ExtractionJob {
    pub fn expects_message(&self) -> bool {
        matches!(self.input, ExtractionInput::Message { .. })
    }

    pub fn extract(self, message: Option<Vec<u8>>) -> Result<()> {
        let result = match self.input {
            ExtractionInput::Document { path, format } => {
                let max = if format == "csv" {
                    CSV_BYTES as u64
                } else {
                    DOCUMENT_BYTES
                };
                let input = File::open(path)?;
                let extraction = match read_bounded(input, max) {
                    Ok(Some(input)) => document_projection(&format, &input, self.pdfium.as_deref()),
                    Ok(None) => Extraction::with_status(Status::Limit),
                    Err(_) => Extraction::with_status(Status::Unreadable),
                };
                ExtractionResult::Document { extraction }
            }
            ExtractionInput::Message { mbox } => {
                let message = message.context("missing MIME frame")?;
                if mbox {
                    let bytes = estate_mail::unescape_mbox(&message);
                    let mut items = estate_mail::project(&bytes, self.pdfium.as_deref());
                    items[0].size = Some(message.len() as u64);
                    ExtractionResult::Message { items }
                } else {
                    ExtractionResult::Message {
                        items: estate_mail::project(&message, self.pdfium.as_deref()),
                    }
                }
            }
        };
        let mut output = BoundedWriter {
            file: crate::private_fs::create_file(&self.output)?,
            remaining: RESULT_BYTES,
        };
        serde_json::to_writer(&mut output, &result)?;
        output.flush()?;
        Ok(())
    }
}

struct BoundedWriter {
    file: File,
    remaining: u64,
}

impl Write for BoundedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other(
                "Inventory projection output limit exceeded",
            ));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn read_bounded(mut input: impl Read, max: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            return Ok(Some(bytes));
        }
        let needed = bytes.len() + count;
        if needed as u64 > max {
            return Ok(None);
        }
        if needed > bytes.capacity() {
            let capacity = needed.max(bytes.capacity() * 2).min(max as usize);
            bytes.reserve_exact(capacity - bytes.len());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
}

pub(crate) fn safe_extension(ext: &str) -> String {
    if ext.is_empty()
        || ext.len() > 40
        || !ext
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        "unknown".into()
    } else {
        ext.to_ascii_lowercase()
    }
}

fn format(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map_or_else(|| "unknown".into(), safe_extension)
}

fn document_status(format: &str) -> Status {
    match format {
        "txt" | "md" | "markdown" | "html" | "htm" | "docx" | "xlsx" | "pptx" | "pdf" | "csv" => {
            Status::Extracted
        }
        "png" | "jpg" | "jpeg" | "tif" | "tiff" => Status::NeedsOcr,
        _ => Status::Unsupported,
    }
}

pub(crate) fn document_projection(format: &str, input: &[u8], pdfium: Option<&Path>) -> Extraction {
    let status = document_status(format);
    if status != Status::Extracted {
        return Extraction::with_status(status);
    }
    let result = if format == "csv" {
        csv(input)
    } else {
        projection::extract_estate(format, input, pdfium).map(|(projection, ocr)| Extraction {
            status: if ocr {
                Status::NeedsOcr
            } else {
                Status::Extracted
            },
            table_columns: projection.estate_table_columns,
            units: projection
                .nodes
                .into_iter()
                .map(|node| Unit {
                    location: node.location,
                    value: node.text,
                })
                .collect(),
        })
    };
    result.unwrap_or_else(|error| {
        let error = error.to_string();
        Extraction::with_status(
            if error.contains("VISIBILITY_UNPROVEN")
                || error.contains("UNPROVEN")
                || error.contains("VISIBILITY_UNKNOWN")
                || error.contains("CLASSIFICATION_UNKNOWN")
            {
                Status::VisibilityUnproven
            } else if error.contains("LIMIT") || error.contains("_EXCEEDED") {
                Status::Limit
            } else if error.contains("INLINE_IMAGE") {
                Status::NeedsOcr
            } else if error.contains("_UNSUPPORTED") || error.contains("PROJECTION_PDF_ENCRYPTED") {
                Status::Unsupported
            } else if error.contains("PDFIUM_UNAVAILABLE") {
                Status::WorkerFailed
            } else {
                Status::Malformed
            },
        )
    })
}

/// UTF-8 comma CSV with quoted newlines, doubled quotes and stable positions.
/// A short record is retained as entered; no padding or formula rewriting.
fn csv(input: &[u8]) -> Result<Extraction> {
    ensure!(input.len() <= CSV_BYTES, "ESTATE_CSV_LIMIT");
    let input = std::str::from_utf8(input)?
        .trim_start_matches('\u{feff}')
        .as_bytes();
    ensure!(!input.contains(&0), "invalid CSV NUL");
    let mut result = Extraction::default();
    let mut pos = 0;
    let (mut row, mut col) = (1, 1);
    while pos < input.len() {
        let start = pos;
        let mut decoded = Vec::new();
        if input[pos] == b'"' {
            pos += 1;
            loop {
                let byte = *input.get(pos).context("unterminated quoted CSV field")?;
                pos += 1;
                if byte == b'"' {
                    if input.get(pos) != Some(&b'"') {
                        break;
                    }
                    pos += 1;
                }
                ensure!(decoded.len() < CSV_CELL_BYTES, "ESTATE_CSV_LIMIT");
                decoded.push(byte);
            }
        } else {
            while let Some(&byte) = input.get(pos) {
                if matches!(byte, b',' | b'\r' | b'\n') {
                    break;
                }
                ensure!(byte != b'"', "unexpected CSV quote");
                pos += 1;
                ensure!(pos - start <= CSV_CELL_BYTES, "ESTATE_CSV_LIMIT");
            }
            decoded.extend_from_slice(&input[start..pos]);
        }
        csv_cell(&mut result, row, col, String::from_utf8(decoded)?)?;
        match input.get(pos) {
            Some(b',') => {
                pos += 1;
                col += 1;
                if pos == input.len() {
                    csv_cell(&mut result, row, col, String::new())?;
                }
            }
            Some(b'\n') => {
                pos += 1;
                row += 1;
                col = 1;
            }
            Some(b'\r') if input.get(pos + 1) == Some(&b'\n') => {
                pos += 2;
                row += 1;
                col = 1;
            }
            None => break,
            _ => bail!("invalid CSV field delimiter"),
        }
    }
    Ok(result)
}

fn csv_cell(result: &mut Extraction, row: usize, col: usize, value: String) -> Result<()> {
    ensure!(result.units.len() < CSV_CELLS, "ESTATE_CSV_LIMIT");
    result.add(format!("csv/row/{row}/cell/{col}"), value);
    Ok(())
}

pub struct Projector {
    worker: PathBuf,
    pdfium: Option<PathBuf>,
    scratch: PathBuf,
    #[cfg(any(test, feature = "test-support"))]
    inline: bool,
}

impl Projector {
    pub fn new(worker: PathBuf, pdfium: Option<PathBuf>, scratch: PathBuf) -> Self {
        Self {
            worker,
            pdfium,
            scratch,
            #[cfg(any(test, feature = "test-support"))]
            inline: false,
        }
    }

    #[cfg(feature = "test-support")]
    pub fn with_inline_worker(mut self) -> Self {
        self.inline = true;
        self
    }

    fn run(
        &self,
        directory: &Path,
        input: ExtractionInput,
        message: Option<Vec<u8>>,
        check: &dyn Fn() -> Result<()>,
        mark_attempted: impl FnOnce(),
    ) -> Result<ExtractionResult> {
        check()?;
        let output = directory.join("projection.json");
        let job = ExtractionJob {
            input,
            pdfium: self.pdfium.clone(),
            output: output.clone(),
        };
        mark_attempted();
        #[cfg(any(test, feature = "test-support"))]
        if self.inline {
            job.extract(message)?;
            return Ok(serde_json::from_reader(BufReader::new(File::open(
                output,
            )?))?);
        }
        crate::worker::run_estate(&self.worker, job, message, check)?;
        check()?;
        let file = File::open(output)?;
        ensure!(
            file.metadata()?.len() <= RESULT_BYTES,
            "Inventory projection output limit exceeded"
        );
        Ok(serde_json::from_reader(BufReader::new(file))?)
    }

    fn document(
        &self,
        source: &mut File,
        format: &str,
        check: &dyn Fn() -> Result<()>,
        record_attempt: impl FnOnce(Status),
    ) -> Result<Extraction> {
        let status = document_status(format);
        if status != Status::Extracted {
            return Ok(Extraction::with_status(status));
        }
        let max = if format == "csv" {
            CSV_BYTES as u64
        } else {
            DOCUMENT_BYTES
        };
        if source.metadata()?.len() > max {
            return Ok(Extraction::with_status(Status::Limit));
        }
        let staging = tempfile::tempdir_in(&self.scratch)?;
        let path = staging.path().join("source");
        {
            let mut output = crate::private_fs::create_file(&path)?;
            let mut buffer = [0; 64 * 1024];
            let mut copied = 0u64;
            loop {
                check()?;
                let count = source.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                copied += count as u64;
                if copied > max {
                    return Ok(Extraction::with_status(Status::Limit));
                }
                output.write_all(&buffer[..count])?;
            }
        }
        let result = match self.run(
            staging.path(),
            ExtractionInput::Document {
                path,
                format: format.into(),
            },
            None,
            check,
            || {},
        ) {
            Ok(ExtractionResult::Document { extraction }) => Ok(extraction),
            Err(error) => {
                check()?;
                Ok(Extraction::with_status(worker_status(&error)))
            }
            _ => Err(anyhow::anyhow!("unexpected inventory worker response")),
        };
        record_attempt(
            result
                .as_ref()
                .map_or(Status::Unreadable, |value| value.status),
        );
        result
    }

    fn message(
        &self,
        bytes: Vec<u8>,
        mbox: bool,
        check: &dyn Fn() -> Result<()>,
        mark_attempted: impl FnOnce(),
    ) -> Result<Vec<MailItem>> {
        let staging = tempfile::tempdir_in(&self.scratch)?;
        match self.run(
            staging.path(),
            ExtractionInput::Message { mbox },
            Some(bytes),
            check,
            mark_attempted,
        )? {
            ExtractionResult::Message { items } => Ok(items),
            _ => bail!("unexpected inventory worker response"),
        }
    }
}

fn worker_status(error: &anyhow::Error) -> Status {
    let message = error.to_string();
    if message.contains("LIMIT") || message.contains("limit") || message.contains("timeout") {
        Status::Limit
    } else {
        Status::WorkerFailed
    }
}

/// Resolve only a path explicitly selected by the user. Never use this for
/// descendants discovered during a walk or to re-resolve a stored scope.
pub fn canonicalize_user_root(path: &Path) -> Result<PathBuf> {
    validate_root_path(path)?;
    fs::canonicalize(path).context("Selected path is missing or unavailable")
}

pub fn validate_root_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && path.components().all(|c| matches!(
                c,
                Component::RootDir | Component::Normal(_) | Component::Prefix(_)
            )),
        "Enter an absolute folder path without parent components"
    );
    Ok(())
}

fn open_nofollow(path: &Path, directory: bool) -> io::Result<File> {
    open_components(path, directory, |_| Ok(()))
}

#[cfg(unix)]
fn open_components(
    path: &Path,
    directory: bool,
    mut visit_directory: impl FnMut(&File) -> io::Result<()>,
) -> io::Result<File> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };
    let mut file = File::open("/")?;
    visit_directory(&file)?;
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes())?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid source path",
                ))
            }
        };
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        if directory || components.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // Each component is opened relative to an already pinned directory.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        file = unsafe { File::from_raw_fd(fd) };
        if flags & libc::O_DIRECTORY != 0 {
            visit_directory(&file)?;
        }
    }
    if directory == file.metadata()?.is_dir() && (directory || file.metadata()?.is_file()) {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Source file type changed",
        ))
    }
}

#[cfg(not(unix))]
fn open_components(
    _path: &Path,
    _directory: bool,
    _visit_directory: impl FnMut(&File) -> io::Result<()>,
) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Estate inventory requires Unix source handles",
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirectoryId(u64, u64);

fn directory_id(file: &File) -> io::Result<DirectoryId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok(DirectoryId(metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[derive(Debug)]
struct PrivateStorage;

impl std::fmt::Display for PrivateStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Choose a scope outside private review storage")
    }
}

impl std::error::Error for PrivateStorage {}

fn is_private_storage(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<PrivateStorage>())
}

fn open_source(path: &Path, directory: bool, excluded: Option<DirectoryId>) -> io::Result<File> {
    open_components(path, directory, |file| {
        if let Some(excluded) = excluded {
            if directory_id(file)? == excluded {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    PrivateStorage,
                ));
            }
        }
        Ok(())
    })
}

fn excluded_id(path: Option<&Path>) -> Result<Option<DirectoryId>> {
    path.map(|path| Ok(directory_id(&open_nofollow(path, true)?)?))
        .transpose()
}

pub fn validate_inventory_roots(roots: &[PathBuf], excluded: Option<&Path>) -> Result<()> {
    let roots = roots
        .iter()
        .map(|root| canonicalize_user_root(root))
        .collect::<Result<Vec<_>>>()?;
    check_inventory_roots(&roots, excluded_id(excluded)?)
}

/// Open an already resolved source without following any further links.
pub fn open_inventory_source(
    path: &Path,
    directory: bool,
    excluded: Option<&Path>,
) -> Result<File> {
    validate_root_path(path)?;
    Ok(open_source(path, directory, excluded_id(excluded)?)?)
}

fn check_inventory_roots(roots: &[PathBuf], excluded: Option<DirectoryId>) -> Result<()> {
    ensure!(
        !roots.is_empty() && roots.len() <= 32,
        "Select between 1 and 32 folders"
    );
    let mut lineages: Vec<(Vec<DirectoryId>, Option<DirectoryId>)> = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        validate_root_path(root)?;
        ensure!(
            root.to_str().is_some(),
            "Inventory root must be a Unicode path"
        );
        let mut lineage = Vec::new();
        let opened = open_components(root, true, |file| {
            lineage.push(directory_id(file)?);
            Ok(())
        });
        // A missing root is still an inventory scope. Its openable ancestors
        // can establish containment, but the missing directory has no identity.
        let identity = opened.ok().and_then(|_| lineage.last().copied());
        ensure!(
            excluded.is_none_or(|private| !lineage.contains(&private)),
            PrivateStorage
        );
        ensure!(
            !roots[..index]
                .iter()
                .any(|other| other.starts_with(root) || root.starts_with(other))
                && !lineages.iter().any(|(ancestors, previous)| {
                    previous.is_some_and(|id| lineage.contains(&id))
                        || identity.is_some_and(|id| ancestors.contains(&id))
                }),
            "Choose distinct folders without overlapping scopes"
        );
        lineages.push((lineage, identity));
    }
    Ok(())
}

fn revision(meta: &Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        sha256(
            format!(
                "v{VERSION}:{}:{}:{}:{}:{}:{}:{}",
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec()
            )
            .as_bytes(),
        )
    }
    #[cfg(not(unix))]
    {
        sha256(format!("v{VERSION}:{meta:?}").as_bytes())
    }
}

pub fn root_revision(path: &Path, excluded: Option<&Path>) -> Result<String> {
    Ok(revision(
        &open_source(path, true, excluded_id(excluded)?)?.metadata()?,
    ))
}

fn attest(path: &Path, source: &File, original: &str, excluded: Option<DirectoryId>) -> Result<()> {
    ensure!(
        revision(&source.metadata()?) == original
            && revision(&open_source(path, false, excluded)?.metadata()?) == original,
        "Inventory source changed"
    );
    Ok(())
}

fn seconds(value: SystemTime) -> Option<i64> {
    match value.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_secs().try_into().ok(),
        Err(value) => i64::try_from(value.duration().as_secs())
            .ok()
            .map(|v| -v - i64::from(value.duration().subsec_nanos() != 0)),
    }
}

fn relative_bytes(path: &Path) -> String {
    data_encoding::HEXLOWER.encode(path.as_os_str().as_encoded_bytes())
}

pub fn physical_source_path(root: &Path, row: &Row) -> Result<PathBuf> {
    let bytes = data_encoding::HEXLOWER.decode(
        row.relative_path_hex
            .as_deref()
            .context("missing physical source path")?
            .as_bytes(),
    )?;
    #[cfg(unix)]
    let relative = {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    };
    #[cfg(not(unix))]
    let relative = PathBuf::from(String::from_utf8(bytes)?);
    ensure!(
        relative
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "Invalid inventory relative path"
    );
    Ok(root.join(relative))
}

pub fn check_physical_revision(root: &Path, row: &Row, excluded: Option<&Path>) -> Result<()> {
    if let Some(expected) = &row.source_revision {
        let path = physical_source_path(root, row)?;
        let meta = open_source(
            &path,
            row.status == Status::Directory,
            excluded_id(excluded)?,
        )?
        .metadata()?;
        ensure!(revision(&meta) == *expected, "Inventory source changed");
    }
    Ok(())
}

fn child_revision(physical: &str, span: MessageSpan, part: &[u16], kind: Kind) -> String {
    sha256(
        format!(
            "v{VERSION}:{physical}:{}:{}:{part:?}:{kind:?}",
            span.offset, span.length
        )
        .as_bytes(),
    )
}

/// Reopen a projected item for the next local stage. The child binds the exact
/// container revision and message byte range, even for nested attachments.
pub fn read_projection(
    root: &Path,
    physical: &Row,
    item: &Row,
    projector: &Projector,
    excluded: Option<&Path>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Extraction> {
    read_item(
        root,
        physical,
        item,
        excluded,
        check,
        |bytes, mbox| {
            projector
                .message(bytes, mbox, check, || {})?
                .into_iter()
                .find(|candidate| candidate.part == item.mime_part && candidate.kind == item.kind)
                .map(|candidate| candidate.extraction)
                .context("Inventory MIME part changed")
        },
        |source| projector.document(source, &physical.format, check, |_| {}),
    )
}

/// Hash the decoded bytes of a selected message or attachment without projecting its content.
pub fn decoded_child_digest(
    root: &Path,
    physical: &Row,
    item: &Row,
    excluded: Option<&Path>,
    check: &dyn Fn() -> Result<()>,
) -> Result<(u64, String)> {
    read_item(
        root,
        physical,
        item,
        excluded,
        check,
        |bytes, mbox| {
            let bytes = if mbox {
                estate_mail::unescape_mbox(&bytes)
            } else {
                bytes
            };
            estate_mail::decoded_digest(&bytes, &item.mime_part, item.kind)
        },
        |_| bail!("Inventory child is missing its message range"),
    )
}

fn read_item<T>(
    root: &Path,
    physical: &Row,
    item: &Row,
    excluded: Option<&Path>,
    check: &dyn Fn() -> Result<()>,
    read_message: impl FnOnce(Vec<u8>, bool) -> Result<T>,
    read_document: impl FnOnce(&mut File) -> Result<T>,
) -> Result<T> {
    check()?;
    ensure!(
        physical.root_id == item.root_id && physical.kind == Kind::PhysicalFile,
        "Invalid inventory source"
    );
    let path = physical_source_path(root, physical)?;
    let excluded = excluded_id(excluded)?;
    let mut source = open_source(&path, false, excluded)?;
    let expected = physical
        .source_revision
        .as_deref()
        .context("missing inventory source revision")?;
    attest(&path, &source, expected, excluded)?;
    let result = if let Some(span) = item.message_span {
        let actual = child_revision(expected, span, &item.mime_part, item.kind);
        ensure!(
            item.source_revision.as_deref() == Some(actual.as_str()),
            "Inventory message revision changed"
        );
        ensure!(
            span.offset
                .checked_add(span.length)
                .is_some_and(|end| end <= source.metadata().map_or(0, |m| m.len()))
                && span.length <= estate_mail::MAX_MESSAGE_BYTES as u64,
            "Invalid inventory message range"
        );
        source.seek(SeekFrom::Start(span.offset))?;
        let mut bytes = vec![0; span.length as usize];
        source.read_exact(&mut bytes)?;
        attest(&path, &source, expected, excluded)?;
        read_message(bytes, physical.format == "mbox")?
    } else {
        ensure!(
            physical.item_id == item.item_id && item.source_revision == physical.source_revision,
            "Inventory source revision changed"
        );
        read_document(&mut source)?
    };
    attest(&path, &source, expected, excluded)?;
    check()?;
    Ok(result)
}

pub fn scan(
    roots: &[PathBuf],
    excluded: Option<&Path>,
    projector: &Projector,
    check: &dyn Fn() -> Result<()>,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    let excluded = excluded_id(excluded)?;
    check_inventory_roots(roots, excluded)?;
    let mut scan = Scan {
        projector,
        excluded,
        check,
        emit,
        next_id: 0,
        root_worker_failed: false,
        other_projection_outcome: false,
        pending_roots: Vec::new(),
    };
    for (index, path) in roots.iter().enumerate() {
        check()?;
        scan.root(index as i64 + 1, path)?;
    }
    scan.finish_pending_roots(Some(Status::WorkerFailed))
}

#[derive(Debug)]
struct InventoryWrite;

impl std::fmt::Display for InventoryWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not write inventory")
    }
}

struct Scan<'a> {
    projector: &'a Projector,
    excluded: Option<DirectoryId>,
    check: &'a dyn Fn() -> Result<()>,
    emit: &'a mut dyn FnMut(Event) -> Result<()>,
    next_id: i64,
    root_worker_failed: bool,
    other_projection_outcome: bool,
    pending_roots: Vec<(i64, Option<String>)>,
}

impl Scan<'_> {
    fn emit(&mut self, event: Event) -> Result<()> {
        (self.emit)(event).context(InventoryWrite)
    }

    fn record_projection(&mut self, status: Status) {
        if status == Status::WorkerFailed {
            self.root_worker_failed = true;
        } else {
            self.other_projection_outcome = true;
        }
    }

    fn finish_pending_roots(&mut self, reason: Option<Status>) -> Result<()> {
        for (root_id, root_revision) in std::mem::take(&mut self.pending_roots) {
            (self.check)()?;
            self.emit(Event::Root {
                root_id,
                root_revision,
                state: completeness(reason),
                reason,
            })?;
        }
        Ok(())
    }

    fn id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    fn root(&mut self, root_id: i64, root: &Path) -> Result<()> {
        self.root_worker_failed = false;
        let identity = open_source(root, true, self.excluded)
            .and_then(|file| file.metadata())
            .map(|meta| revision(&meta));
        if let Err(error) = &identity {
            let status = if is_private_storage(error) {
                Status::PrivateStorage
            } else if fs::symlink_metadata(root).is_ok_and(|m| m.is_symlink()) {
                Status::Symlink
            } else if error.kind() == io::ErrorKind::NotFound {
                Status::RootUnavailable
            } else {
                Status::Unreadable
            };
            let mut row = self.fs_row(
                root_id,
                None,
                Path::new(""),
                Kind::SkippedEntry,
                "directory".into(),
            );
            row.set_status(status);
            self.emit(Event::Row(row))?;
            self.emit(Event::Traversal(Traversal {
                root_id,
                item_id: None,
                walk: Completeness::Incomplete,
                reason: Some(status),
            }))?;
            return self.emit(Event::Root {
                root_id,
                root_revision: None,
                state: Completeness::Incomplete,
                reason: Some(status),
            });
        }
        let identity = identity.ok();
        let mut directories = Vec::new();
        let mut walk_issue = None;
        let mut scope_issue = None;
        let mut walk = index::walk_entries(root, false);
        while let Some(entry) = walk.next() {
            (self.check)()?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let relative = error
                        .path()
                        .and_then(|p| p.strip_prefix(root).ok())
                        .unwrap_or(Path::new(""));
                    let parent = directories
                        .iter()
                        .rev()
                        .find(|(path, _, _): &&(PathBuf, i64, String)| {
                            relative.starts_with(path) && relative != path
                        })
                        .map(|(_, item, _)| *item);
                    let mut row = self.fs_row(
                        root_id,
                        parent,
                        relative,
                        Kind::SkippedEntry,
                        "unknown".into(),
                    );
                    row.set_status(Status::Unreadable);
                    self.emit(Event::Row(row))?;
                    walk_issue = Some(Status::Unreadable);
                    continue;
                }
            };
            let relative = entry.path().strip_prefix(root)?;
            while directories
                .last()
                .is_some_and(|(path, _, _)| !relative.starts_with(path))
            {
                if !directory_matches(root, &directories.pop().unwrap()) {
                    walk_issue = Some(Status::SourceChanged);
                }
            }
            let parent = directories.last().map(|(_, id, _)| *id);
            let kind = entry.file_type();
            let mut row = self.fs_row(
                root_id,
                parent,
                relative,
                if kind.is_file() {
                    Kind::PhysicalFile
                } else {
                    Kind::SkippedEntry
                },
                format(relative),
            );
            if kind.is_dir() {
                row.format = "directory".into();
                match open_source(entry.path(), true, self.excluded)
                    .and_then(|file| file.metadata())
                {
                    Ok(meta) => {
                        let revision = revision(&meta);
                        directories.push((relative.to_owned(), row.item_id, revision.clone()));
                        row.source_revision = Some(revision);
                        row.set_status(Status::Directory);
                    }
                    Err(error) if is_private_storage(&error) => {
                        walk.skip_current_dir();
                        row.set_status(Status::PrivateStorage);
                    }
                    Err(_) => {
                        walk.skip_current_dir();
                        row.set_status(Status::Unreadable);
                        walk_issue = Some(Status::Unreadable);
                    }
                }
                self.emit(Event::Row(row))?;
            } else if kind.is_file() {
                if let Some(issue) = self.file(entry.path(), row)? {
                    scope_issue = Some(issue);
                }
                if self.other_projection_outcome {
                    self.finish_pending_roots(None)?;
                }
            } else {
                row.set_status(if kind.is_symlink() {
                    Status::Symlink
                } else {
                    Status::Special
                });
                self.emit(Event::Row(row))?;
            }
        }
        for directory in directories {
            if !directory_matches(root, &directory) {
                walk_issue = Some(Status::SourceChanged);
            }
        }
        if root_revision(root, None).ok() != identity {
            walk_issue = Some(Status::SourceChanged);
        }
        self.emit(Event::Traversal(Traversal {
            root_id,
            item_id: None,
            walk: completeness(walk_issue),
            reason: walk_issue,
        }))?;
        let reason = walk_issue.or(scope_issue);
        // Keep this root fenced until the other roots establish whether the
        // worker failed on every attempt in the run.
        if reason.is_none() && self.root_worker_failed && !self.other_projection_outcome {
            self.pending_roots.push((root_id, identity));
            return Ok(());
        }
        self.emit(Event::Root {
            root_id,
            root_revision: identity,
            state: completeness(reason),
            reason,
        })
    }

    fn fs_row(
        &mut self,
        root_id: i64,
        parent_id: Option<i64>,
        relative: &Path,
        kind: Kind,
        format: String,
    ) -> Row {
        Row {
            item_id: self.id(),
            root_id,
            parent_id,
            kind,
            relative_path: Some(relative.to_string_lossy().into_owned()),
            relative_path_hex: Some(relative_bytes(relative)),
            folder: relative
                .parent()
                .unwrap_or(Path::new(""))
                .to_string_lossy()
                .into_owned(),
            ordinal: None,
            format,
            size: None,
            created: None,
            modified: None,
            content_date: None,
            source_revision: None,
            message_span: None,
            mime_part: Vec::new(),
            status: Status::Extracted,
            reason: Status::Extracted.reason().into(),
        }
    }

    fn file(&mut self, path: &Path, mut row: Row) -> Result<Option<Status>> {
        let mut source = match open_source(path, false, self.excluded) {
            Ok(file) => file,
            Err(error) if is_private_storage(&error) => return Ok(Some(Status::SourceChanged)),
            Err(_) => {
                // Stat the entry even when file permissions prevent decoding it.
                if let Ok(meta) = fs::symlink_metadata(path) {
                    if meta.is_file() {
                        file_stats(&mut row, &meta);
                    }
                }
                row.set_status(Status::Unreadable);
                let unreadable_mail = (row.format == "eml").then(|| Row {
                    item_id: self.id(),
                    root_id: row.root_id,
                    parent_id: Some(row.item_id),
                    kind: Kind::Message,
                    relative_path: None,
                    relative_path_hex: None,
                    folder: row.folder.clone(),
                    ordinal: Some(1),
                    format: "eml".into(),
                    size: row.size,
                    created: None,
                    modified: None,
                    content_date: None,
                    source_revision: None,
                    message_span: None,
                    mime_part: Vec::new(),
                    status: Status::Unreadable,
                    reason: Status::Unreadable.reason().into(),
                });
                let mail_container =
                    matches!(row.format.as_str(), "eml" | "mbox").then_some(row.item_id);
                let archive = row.format == "mbox";
                let root_id = row.root_id;
                self.emit(Event::Row(row))?;
                let message_id = unreadable_mail.as_ref().map(|message| message.item_id);
                if let Some(message) = unreadable_mail {
                    self.emit(Event::Row(message))?;
                }
                for item_id in mail_container.into_iter().chain(message_id) {
                    self.emit(Event::Traversal(Traversal {
                        root_id,
                        item_id: Some(item_id),
                        walk: Completeness::Incomplete,
                        reason: Some(Status::Unreadable),
                    }))?;
                }
                return Ok(archive.then_some(Status::Unreadable));
            }
        };
        let meta = source.metadata()?;
        file_stats(&mut row, &meta);
        let source_revision = revision(&meta);
        row.source_revision = Some(source_revision.clone());
        let mail = matches!(row.format.as_str(), "eml" | "mbox");
        if !mail {
            let mut attempted = None;
            let outcome = self
                .projector
                .document(&mut source, &row.format, self.check, |status| {
                    attempted = Some(status);
                });
            (self.check)()?;
            if let Some(status) = attempted {
                self.record_projection(status);
            }
            let status = if attest(path, &source, &source_revision, self.excluded).is_err() {
                Status::SourceChanged
            } else {
                outcome.map_or(Status::Unreadable, |value| value.status)
            };
            row.set_status(status);
            self.emit(Event::Row(row))?;
            return Ok((status == Status::SourceChanged).then_some(status));
        }

        row.set_status(Status::Container);
        let item_id = row.item_id;
        let root_id = row.root_id;
        let folder = row.folder.clone();
        let mbox = row.format == "mbox";
        self.emit(Event::Row(row))?;
        let mut ordinal = 0u32;
        // A separate descriptor allows checks even while an MBOX BufReader
        // has read ahead. It also checks the live path on every frame.
        let pinned = source.try_clone()?;
        let check = self.check;
        let excluded = self.excluded;
        let check_source = || {
            check()?;
            attest(path, &pinned, &source_revision, excluded)
        };
        let mut emit_message = |frame: estate_mail::FramedMessage| -> Result<()> {
            check_source()?;
            ordinal = ordinal
                .checked_add(1)
                .context("Too many archive messages")?;
            let mut attempted = false;
            let result = match frame.bytes {
                Some(bytes) => self
                    .projector
                    .message(bytes, mbox, &check_source, || attempted = true)
                    .map_err(|error| worker_status(&error)),
                None => Err(Status::Limit),
            };
            check_source()?;
            if attempted {
                self.record_projection(match &result {
                    Ok(items) => items
                        .first()
                        .map_or(Status::Malformed, |item| item.extraction.status),
                    Err(status) => *status,
                });
            }
            self.message_rows(
                root_id,
                item_id,
                &folder,
                ordinal,
                &source_revision,
                frame.span,
                result,
            )
        };
        let result = if mbox {
            estate_mail::stream_mbox(BufReader::new(&mut source), &check_source, emit_message)
        } else {
            let bytes = if meta.len() > estate_mail::MAX_MESSAGE_BYTES as u64 {
                Ok(None)
            } else {
                read_bounded(&mut source, estate_mail::MAX_MESSAGE_BYTES as u64)
            };
            match bytes {
                Ok(bytes) => emit_message(estate_mail::FramedMessage {
                    span: MessageSpan {
                        offset: 0,
                        length: meta.len(),
                    },
                    bytes,
                }),
                Err(error) => {
                    self.message_rows(
                        root_id,
                        item_id,
                        &folder,
                        1,
                        &source_revision,
                        MessageSpan {
                            offset: 0,
                            length: meta.len(),
                        },
                        Err(Status::Unreadable),
                    )?;
                    Err(error.into())
                }
            }
        };
        let failed = match result {
            Err(error) if error.is::<InventoryWrite>() => return Err(error),
            result => result.is_err(),
        };
        (self.check)()?;
        let issue = if check_source().is_err() {
            Some(Status::SourceChanged)
        } else if failed && mbox {
            Some(Status::Interrupted)
        } else if failed {
            Some(Status::Unreadable)
        } else {
            None
        };
        self.emit(Event::Traversal(Traversal {
            root_id,
            item_id: Some(item_id),
            walk: completeness(issue),
            reason: issue,
        }))?;
        Ok(issue.filter(|status| mbox || *status == Status::SourceChanged))
    }

    #[allow(clippy::too_many_arguments)]
    fn message_rows(
        &mut self,
        root_id: i64,
        physical_id: i64,
        folder: &str,
        ordinal: u32,
        physical_revision: &str,
        span: MessageSpan,
        items: Result<Vec<MailItem>, Status>,
    ) -> Result<()> {
        let items = items.unwrap_or_else(|status| {
            vec![MailItem {
                part: vec![],
                parent: None,
                kind: Kind::Message,
                format: "eml".into(),
                size: Some(span.length),
                content_date: None,
                extraction: Extraction::with_status(status),
            }]
        });
        let mut parents: Vec<(i64, u32)> = Vec::new();
        for item in items {
            let (parent, ordinal) = if let Some(index) = item.parent {
                let (parent, counter) = parents.get_mut(index).context("Invalid MIME parent")?;
                *counter += 1;
                (*parent, *counter)
            } else {
                (physical_id, ordinal)
            };
            let item_id = self.id();
            parents.push((item_id, 0));
            let status = item.extraction.status;
            let mail_scope =
                item.kind == Kind::Message || matches!(item.format.as_str(), "eml" | "mbox");
            let lost_children = mail_scope
                && matches!(
                    status,
                    Status::Malformed
                        | Status::Limit
                        | Status::WorkerFailed
                        | Status::Interrupted
                        | Status::Unreadable
                        | Status::Unsupported
                );
            self.emit(Event::Row(Row {
                item_id,
                root_id,
                parent_id: Some(parent),
                kind: item.kind,
                relative_path: None,
                relative_path_hex: None,
                folder: folder.into(),
                ordinal: Some(ordinal),
                format: item.format,
                size: item.size,
                created: None,
                modified: None,
                content_date: item.content_date,
                source_revision: Some(child_revision(
                    physical_revision,
                    span,
                    &item.part,
                    item.kind,
                )),
                message_span: Some(span),
                mime_part: item.part,
                status,
                reason: status.reason().into(),
            }))?;
            if mail_scope {
                let reason = lost_children.then_some(status);
                self.emit(Event::Traversal(Traversal {
                    root_id,
                    item_id: Some(item_id),
                    walk: completeness(reason),
                    reason,
                }))?;
            }
        }
        Ok(())
    }
}

fn directory_matches(root: &Path, (relative, _, expected): &(PathBuf, i64, String)) -> bool {
    root_revision(&root.join(relative), None).is_ok_and(|actual| actual == *expected)
}

fn file_stats(row: &mut Row, meta: &Metadata) {
    row.size = Some(meta.len());
    row.created = meta.created().ok().and_then(seconds);
    row.modified = meta.modified().ok().and_then(seconds);
}

fn completeness(reason: Option<Status>) -> Completeness {
    if reason.is_some() {
        Completeness::Incomplete
    } else {
        Completeness::Complete
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    #[test]
    fn estate_inventory_resolves_selected_link_only() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let projects = base.join("projects");
        let selected = base.join("selected");
        fs::create_dir(&projects).unwrap();
        fs::write(projects.join("file.txt"), "readable").unwrap();
        symlink("file.txt", projects.join("nested.txt")).unwrap();
        symlink(&projects, &selected).unwrap();
        validate_inventory_roots(std::slice::from_ref(&selected), None).unwrap();
        assert!(
            validate_inventory_roots(std::slice::from_ref(&selected), Some(&projects)).is_err()
        );
        let root = canonicalize_user_root(&selected).unwrap();
        let mut projector = Projector::new(PathBuf::new(), None, base.clone());
        projector.inline = true;
        let mut rows = Vec::new();
        scan(&[root], None, &projector, &|| Ok(()), &mut |event| {
            if let Event::Row(row) = event {
                rows.push((row.relative_path, row.status));
            }
            Ok(())
        })
        .unwrap();
        assert!(rows.contains(&(Some("file.txt".into()), Status::Extracted)));
        assert!(rows.contains(&(Some("nested.txt".into()), Status::Symlink)));
    }

    #[test]
    fn estate_inventory_keeps_worker_failures_item_level_when_another_projection_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let pdf_root = base.join("pdf");
        let text_root = base.join("text");
        fs::create_dir(&pdf_root).unwrap();
        fs::create_dir(&text_root).unwrap();
        fs::write(
            pdf_root.join("missing-pdfium.pdf"),
            include_bytes!("../tests/fixtures/projection-v2.pdf"),
        )
        .unwrap();
        fs::write(text_root.join("working.txt"), "Text").unwrap();

        let mut projector = Projector::new(PathBuf::new(), None, base);
        projector.inline = true;
        let mut rows = Vec::new();
        let mut roots = Vec::new();
        scan(
            &[pdf_root, text_root],
            None,
            &projector,
            &|| Ok(()),
            &mut |event| {
                match event {
                    Event::Row(row) if row.kind == Kind::PhysicalFile => {
                        rows.push((row.root_id, row.status));
                    }
                    Event::Root {
                        root_id,
                        state,
                        reason,
                        ..
                    } => {
                        roots.push((root_id, state, reason));
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rows, [(1, Status::WorkerFailed), (2, Status::Extracted)]);
        roots.sort_unstable_by_key(|(root_id, _, _)| *root_id);
        assert_eq!(
            roots,
            [
                (1, Completeness::Complete, None),
                (2, Completeness::Complete, None)
            ]
        );
    }

    #[test]
    fn estate_inventory_counts_physical_files_and_logical_children_and_never_follows_links() {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().canonicalize().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.txt"), "never read").unwrap();
        fs::write(root.join("zero.CsV"), "").unwrap();
        fs::write(root.join("deferred.PST"), "unsupported").unwrap();
        fs::write(root.join("message.EML"), b"Subject: Estate fixture\r\nDate: Thu, 01 Jan 1970 00:00:00 +0000\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n\r\ntext\r\n--x\r\nContent-Type: application/octet-stream; name=\"same.TXT\"\r\nContent-Disposition: inline\r\n\r\n\r\n--x\r\nContent-Type: application/octet-stream; name=\"same.TXT\"\r\nContent-Transfer-Encoding: base64\r\n\r\nwrong!\r\n--x--\r\n").unwrap();
        symlink(outside.path(), root.join("linked-folder")).unwrap();
        symlink(root.join("zero.CsV"), root.join("linked-file.txt")).unwrap();
        let pipe = CString::new(root.join("special").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);

        let mut projector = Projector::new(PathBuf::new(), None, staging.path().to_owned());
        projector.inline = true;
        let mut rows = Vec::new();
        let mut traversals = Vec::new();
        scan(
            &[root.clone(), outside.path().join("disconnected")],
            None,
            &projector,
            &|| Ok(()),
            &mut |event| {
                match event {
                    Event::Row(row) => rows.push(row),
                    Event::Traversal(traversal) => traversals.push(traversal),
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        let physical: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == Kind::PhysicalFile)
            .collect();
        assert_eq!(physical.len(), 3);
        assert_eq!(
            physical.iter().map(|row| row.size.unwrap()).sum::<u64>(),
            ["zero.CsV", "deferred.PST", "message.EML"]
                .iter()
                .map(|name| fs::metadata(root.join(name)).unwrap().len())
                .sum::<u64>()
        );
        assert!(physical
            .iter()
            .any(|row| row.format == "csv" && row.size == Some(0)));
        assert!(physical
            .iter()
            .any(|row| row.format == "pst" && row.status == Status::Unsupported));
        let message = rows.iter().find(|row| row.kind == Kind::Message).unwrap();
        assert_eq!(message.content_date, Some(0));
        let attachments: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == Kind::Attachment)
            .collect();
        assert_eq!(attachments.len(), 2);
        assert!(attachments
            .iter()
            .all(|row| row.parent_id == Some(message.item_id) && row.format == "txt"));
        assert_eq!(
            attachments.iter().map(|row| row.size).collect::<Vec<_>>(),
            [Some(0), None]
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.status == Status::Symlink)
                .count(),
            2
        );
        assert!(rows
            .iter()
            .any(|row| row.status == Status::Special && row.size.is_none()));
        assert!(traversals
            .iter()
            .any(|t| t.root_id == 2 && t.walk == Completeness::Incomplete));

        let container = physical.iter().find(|row| row.format == "eml").unwrap();
        let sale =
            read_projection(&root, container, message, &projector, None, &|| Ok(())).unwrap();
        assert!(sale.units.iter().any(|unit| unit.value == "Estate fixture"));
        fs::write(root.join("message.EML"), "changed source").unwrap();
        assert!(read_projection(&root, container, message, &projector, None, &|| Ok(())).is_err());
    }

    #[test]
    fn estate_csv_is_strict_bounded_and_preserves_cell_values() {
        let data = b"\xef\xbb\xbfName,Phone,Note\r\n\"x,\"\"y\"\"\",+44,\"new\nline\"\r\nshort,";
        let result = csv(data).unwrap();
        let units: Vec<_> = result
            .units
            .iter()
            .map(|unit| (&*unit.location, &*unit.value))
            .collect();
        assert_eq!(
            &units[3..],
            [
                ("csv/row/2/cell/1", "x,\"y\""),
                ("csv/row/2/cell/2", "+44"),
                ("csv/row/2/cell/3", "new\nline"),
                ("csv/row/3/cell/1", "short"),
                ("csv/row/3/cell/2", ""),
            ]
        );
        for invalid in [
            b"bad\"quote".as_slice(),
            b"\"unclosed",
            b"\"closed\"garbage",
            b"raw\0",
            b"\xff",
            b"line\r",
        ] {
            assert_eq!(
                document_projection("csv", invalid, None).status,
                Status::Malformed
            );
        }
        let oversized = vec![b'x'; CSV_CELL_BYTES + 1];
        assert_eq!(
            document_projection("csv", &oversized, None).status,
            Status::Limit
        );
        let oversized = vec![b','; CSV_CELLS + 1];
        assert_eq!(
            document_projection("csv", &oversized, None).status,
            Status::Limit
        );
    }

    #[test]
    fn estate_visibility_is_profile_specific() {
        let html = br#"<title>title-secret</title><p>Visible <b>words</b></p><button>control-secret</button><div hidden>hidden-secret</div><i style="display:none">css-secret</i>"#;
        let vector = projection::extract("html", html).unwrap();
        assert!(vector
            .nodes
            .iter()
            .any(|node| node.text == "control-secret"));
        let estate = document_projection("html", html, None);
        assert_eq!(estate.status, Status::Extracted);
        assert!(estate.units.iter().any(|unit| unit.value == "words"));
        assert!(estate
            .units
            .iter()
            .all(|unit| !unit.value.contains("secret")));
        assert_eq!(
            document_projection(
                "html",
                b"<style>.quiet{display:none}</style><p class=quiet>hidden</p>",
                None
            )
            .status,
            Status::VisibilityUnproven
        );
    }

    #[test]
    fn estate_refuses_stylesheets_in_hidden_containers_in_both_html_paths() {
        let html = br#"<div hidden><style>.quiet{display:none}</style></div><p class="quiet">outside the container</p>"#;
        assert_eq!(
            document_projection("html", html, None).status,
            Status::VisibilityUnproven
        );
        let mut eml =
            b"Subject: HTML fixture\r\nContent-Type: text/html; charset=utf-8\r\n\r\n".to_vec();
        eml.extend_from_slice(html);
        assert_eq!(
            estate_mail::project(&eml, None)[0].extraction.status,
            Status::VisibilityUnproven
        );
    }

    #[test]
    fn estate_html_mail_uses_the_mime_charset_without_decoding_again() {
        let html = b"<meta charset=windows-1252><p>Ren\xe9e pays \x8010</p>";
        let mut eml =
            b"Subject: HTML fixture\r\nContent-Type: text/html; charset=windows-1252\r\n\r\n"
                .to_vec();
        eml.extend_from_slice(html);
        let items = estate_mail::project(&eml, None);
        let message = &items[0].extraction;
        assert_eq!(message.status, Status::Extracted);
        assert_eq!(
            message
                .units
                .iter()
                .find(|unit| unit.location == "mail/body")
                .unwrap()
                .value,
            "Renée pays €10"
        );
        let standalone = document_projection("html", html, None);
        assert_eq!(standalone.status, Status::Extracted);
        assert_eq!(standalone.units[0].value, "Renée pays €10");
    }
}

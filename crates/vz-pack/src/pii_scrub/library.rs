use super::{access_error, formats, open_preview_source};
use anyhow::{ensure, Context, Result};
use arrow_cast::display::ArrayFormatter;
use calamine::{Reader, Xlsx};
use fs2::FileExt;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{Cursor, Read},
    path::{Path, PathBuf},
};
use vz_core::{
    active_index, estate_inventory::open_inventory_source, pipeline::Document, storage::State,
};

const MAX_ROWS: usize = 200;
const MAX_CHARS: usize = 50_000;
const MAX_BYTES: u64 = 64 * 1024 * 1024;

struct Index {
    root: PathBuf,
    db: Connection,
    _writer: File,
    _selection: active_index::SelectionFence,
}

impl Index {
    fn open(data: &Path) -> Result<Option<Self>> {
        let root = active_index::resolve(data);
        if !root.join("state.sqlite").try_exists()? {
            return Ok(None);
        }
        let selection = active_index::existing_selection_fence(data)?;
        let root = active_index::resolve(data);
        open_inventory_source(&root.join("state.sqlite"), false, None)?;
        let writer = open_inventory_source(&root.join("writer.lock"), false, None)?;
        FileExt::try_lock_shared(&writer)?;
        let db = State::review_connection(&root)?;
        Ok(Some(Self {
            root,
            db,
            _writer: writer,
            _selection: selection,
        }))
    }

    fn metadata(&self, generation: &str) -> Result<(Document, String)> {
        ensure!(
            !generation.is_empty()
                && generation
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "Invalid generation"
        );
        let path = self
            .root
            .join("generations")
            .join(generation)
            .join("document.json");
        let file = open_inventory_source(&path, false, None)?;
        let metadata = file.metadata()?;
        ensure!(metadata.len() <= MAX_BYTES, "Document too large");
        let indexed_at = chrono::DateTime::<chrono::Utc>::from(metadata.modified()?).to_rfc3339();
        Ok((serde_json::from_reader(file.take(MAX_BYTES))?, indexed_at))
    }
}

pub fn library_files(data: &Path, offset: usize, limit: usize) -> Result<Value> {
    let Some(index) = Index::open(data)? else {
        return Ok(json!({"total":0,"files":[]}));
    };
    let total: u64 = index
        .db
        .query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    let mut statement = index.db.prepare("SELECT doc_id, path, size, generation FROM documents ORDER BY path, doc_id LIMIT ?1 OFFSET ?2")?;
    let mut rows = statement.query((limit.min(MAX_ROWS), offset.min(i64::MAX as usize)))?;
    let mut files = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let path: PathBuf = PathBuf::from(row.get::<_, String>(1)?);
        let size: u64 = row.get(2)?;
        let generation: String = row.get(3)?;
        let metadata = index
            .metadata(&generation)
            .ok()
            .filter(|(doc, _)| doc.doc_id == id && Path::new(&doc.path) == path);
        let passages = metadata.as_ref().map_or(0, |(doc, _)| doc.chunks.len());
        let kind = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        files.push(json!({
            "file_id":id, "name":path.file_name().unwrap_or_default().to_string_lossy(),
            "folder":path.parent(), "kind":kind, "size_bytes":size, "passages":passages,
            "indexed_at":metadata.as_ref().map(|(_,date)|date),
            "status":if metadata.is_some() {"indexed"} else {"unavailable"}
        }));
    }
    Ok(json!({"total":total,"files":files}))
}

pub fn file_preview(
    data: &Path,
    roots: &[PathBuf],
    private: &[PathBuf],
    path: Option<&Path>,
    file_id: Option<&str>,
    sheet: Option<&str>,
    offset: usize,
    limit: usize,
) -> Value {
    let none = |reason: &str| json!({"kind":"none","reason":reason});
    let (path, expected) = match (path, file_id) {
        (Some(path), None) => (path.to_path_buf(), None),
        (None, Some(id)) => {
            let Ok(Some(index)) = Index::open(data) else {
                return none("library_unavailable");
            };
            let found = index
                .db
                .query_row(
                    "SELECT path, sha256 FROM documents WHERE doc_id=?1",
                    [id],
                    |r| {
                        Ok((
                            PathBuf::from(r.get::<_, String>(0)?),
                            r.get::<_, String>(1)?,
                        ))
                    },
                )
                .optional();
            let Ok(Some((path, hash))) = found else {
                return none("not_found");
            };
            (path, Some(hash))
        }
        _ => return none("select_one_source"),
    };
    let allowed = if expected.is_some() {
        std::slice::from_ref(&path)
    } else {
        roots
    };
    let file = match open_preview_source(&path, allowed, private) {
        Ok(file) => file,
        Err(error) => return none(&access_error(&error)),
    };
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_BYTES {
        return none("unreadable_or_oversized");
    }
    if expected.is_some_and(|hash| vz_core::pipeline::sha256(&bytes) != hash) {
        return none("indexed_file_changed");
    }
    let kind = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    preview_bytes(&kind, bytes, sheet, offset, limit)
        .unwrap_or_else(|_| none("unsupported_or_unreadable"))
}

fn preview_bytes(
    kind: &str,
    bytes: Vec<u8>,
    sheet: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    let mut sheets = Vec::new();
    let mut rows = Vec::new();
    let limit_rows = limit.min(MAX_ROWS);
    let columns;
    let mut total = 0;
    match kind {
        "csv" | "tsv" => {
            let separator = formats::delimiter(&bytes)?;
            let mut reader = csv::ReaderBuilder::new()
                .delimiter(separator)
                .from_reader(bytes.as_slice());
            columns = reader
                .headers()?
                .iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            for record in reader.records() {
                let record = record?;
                if total >= offset && rows.len() < limit_rows {
                    rows.push(record.iter().map(str::to_owned).collect::<Vec<_>>());
                }
                total += 1;
            }
        }
        "parquet" => {
            let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))?;
            columns = builder
                .schema()
                .fields()
                .iter()
                .map(|f| f.name().to_owned())
                .collect();
            total = usize::try_from(builder.metadata().file_metadata().num_rows())?;
            if offset < total && limit_rows > 0 {
                for batch in builder.with_offset(offset).with_limit(limit_rows).build()? {
                    let batch = batch?;
                    let formatters = batch
                        .columns()
                        .iter()
                        .map(|a| ArrayFormatter::try_new(a.as_ref(), &Default::default()))
                        .collect::<Result<Vec<_>, _>>()?;
                    for i in 0..batch.num_rows() {
                        rows.push(
                            formatters
                                .iter()
                                .map(|f| f.value(i).try_to_string())
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                    }
                }
            }
        }
        "xlsx" => {
            let mut zip = zip::ZipArchive::new(Cursor::new(&bytes))?;
            let mut expanded = 0u64;
            for index in 0..zip.len() {
                let part = zip.by_index(index)?;
                expanded = expanded.saturating_add(part.size());
                vz_core::parsers::check_expansion(
                    index + 1,
                    expanded,
                    part.size(),
                    part.compressed_size(),
                )?;
            }
            let mut book: Xlsx<_> = calamine::open_workbook_from_rs(Cursor::new(bytes))?;
            sheets = book.sheet_names();
            let name = sheet
                .or_else(|| sheets.first().map(String::as_str))
                .context("Empty workbook")?;
            let mut reader = book.worksheet_cells_reader(name)?;
            let mut cells = std::collections::BTreeMap::new();
            let mut width = 0;
            while let Some(cell) = reader.next_cell()? {
                let (r, c) = cell.get_position();
                let (r, c) = (r as usize, c as usize);
                ensure!(r < 1_048_576 && c < 16_384, "Invalid cell");
                width = width.max(c + 1);
                total = total.max(r);
                if r == 0 || (r > offset && r - offset <= limit_rows) {
                    cells.insert(
                        (r, c),
                        calamine::Data::from(cell.get_value().clone()).to_string(),
                    );
                }
            }
            ensure!(width * (1 + limit_rows) <= 1_000_000, "Preview too wide");
            let mut row = |r| {
                (0..width)
                    .map(|c| cells.remove(&(r, c)).unwrap_or_default())
                    .collect::<Vec<_>>()
            };
            columns = row(0);
            for r in offset.min(total)..total.min(offset.saturating_add(limit_rows)) {
                rows.push(row(r + 1));
            }
        }
        _ => {
            let text = match kind {
                "txt" | "md" | "markdown" | "json" | "log" => String::from_utf8(bytes)?,
                "html" | "htm" => formats::visible(std::str::from_utf8(&bytes)?),
                "eml" => mailparse::parse_mail(&bytes)?.get_body()?,
                "docx" | "pptx" | "pdf" => vz_core::office::projection::extract(kind, &bytes)?
                    .nodes
                    .into_iter()
                    .map(|node| node.text)
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => anyhow::bail!("Unsupported format"),
            };
            let mut chars = text.chars().skip(offset);
            let text = chars
                .by_ref()
                .take(limit.min(MAX_CHARS))
                .collect::<String>();
            return Ok(json!({"kind":"text","text":text,"truncated":chars.next().is_some()}));
        }
    }
    let mut remaining = MAX_CHARS;
    let mut columns = columns;
    for value in sheets
        .iter_mut()
        .chain(columns.iter_mut())
        .chain(rows.iter_mut().flatten())
    {
        let mut chars = value.chars();
        let capped = chars.by_ref().take(remaining).collect::<String>();
        remaining -= capped.chars().count();
        *value = capped;
    }
    Ok(json!({"kind":"table","sheets":sheets,"columns":columns,"rows":rows,"total_rows":total}))
}

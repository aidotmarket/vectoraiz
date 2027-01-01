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
    io::{BufRead, BufReader, Read, Seek},
    path::{Path, PathBuf},
};
use vz_core::{active_index, estate_inventory::open_inventory_source, storage::State};

const MAX_ROWS: usize = 200;
const MAX_CHARS: usize = 50_000;
const MAX_COLUMNS: usize = 512;
const MAX_CELLS: usize = 10_000;
const MAX_RECORD: usize = MAX_CHARS * 4;

#[derive(serde::Deserialize)]
struct Metadata {
    doc_id: String,
    path: String,
    #[serde(deserialize_with = "count_chunks")]
    chunks: usize,
}

fn count_chunks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    struct Count;
    impl<'de> serde::de::Visitor<'de> for Count {
        type Value = usize;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a sequence of passages")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
            let mut count = 0;
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                count += 1;
            }
            Ok(count)
        }
    }
    deserializer.deserialize_seq(Count)
}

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

    fn metadata(&self, generation: &str) -> Result<(Metadata, String)> {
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
        let indexed_at = chrono::DateTime::<chrono::Utc>::from(metadata.modified()?).to_rfc3339();
        Ok((serde_json::from_reader(BufReader::new(file))?, indexed_at))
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
        let passages = metadata.as_ref().map_or(0, |(doc, _)| doc.chunks);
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

#[allow(clippy::too_many_arguments)] // Mirrors the native preview command and its scope.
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
    let mut file = file;
    if let Some(expected) = expected {
        match crate::hash_reader(&mut file, &|| Ok(())) {
            Ok((_, hash)) if hash == expected && file.rewind().is_ok() => {}
            _ => return none("indexed_file_changed"),
        }
    }
    preview_opened(&path, file, sheet.map(Sheet::Name), offset, limit)
}

pub(super) enum Sheet<'a> {
    Name(&'a str),
    Index(usize),
}

pub(super) fn preview_opened(
    path: &Path,
    file: File,
    sheet: Option<Sheet<'_>>,
    offset: usize,
    limit: usize,
) -> Value {
    let kind = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    preview_file(&kind, file, sheet, offset, limit)
        .unwrap_or_else(|_| json!({"kind":"none","reason":"unsupported_or_unreadable"}))
}

struct Budget {
    remaining: usize,
    slots: usize,
}

impl Budget {
    fn string(&mut self, value: &str) -> String {
        let mut result = String::new();
        for c in value.chars() {
            let cost = match c {
                '"' | '\\' | '\n' | '\r' | '\t' => 2,
                c if c.is_control() => 6,
                _ => 1,
            };
            if cost > self.remaining {
                break;
            }
            self.remaining -= cost;
            result.push(c);
        }
        result
    }
    fn reserve_table(&mut self, width: usize, rows: usize, sheets: usize) -> Result<()> {
        ensure!(
            width <= MAX_COLUMNS && width * (1 + rows) <= MAX_CELLS,
            "Preview too wide"
        );
        // Account for JSON quotes, separators and array delimiters, including
        // blank cells introduced when a sparse sheet is made rectangular.
        let slots = width * (1 + rows) + rows + sheets;
        let extra = slots.saturating_sub(self.slots) * 3;
        self.remaining = self
            .remaining
            .checked_sub(extra)
            .context("Preview too large")?;
        self.slots = slots;
        Ok(())
    }
}

fn csv_preview(mut file: File, offset: usize, limit: usize, budget: &mut Budget) -> Result<Value> {
    use csv_core::ReadRecordResult::*;
    let mut header = Vec::new();
    (&mut file)
        .take(MAX_RECORD as u64)
        .read_to_end(&mut header)?;
    let separator = formats::delimiter(std::io::Cursor::new(&header))?;
    file.rewind()?;
    let mut reader = csv_core::ReaderBuilder::new().delimiter(separator).build();
    let mut input = BufReader::new(file);
    let mut data = vec![0; MAX_RECORD];
    let mut ends = [0; MAX_COLUMNS];
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut total = 0;
    let (mut length, mut width) = (0, 0);
    loop {
        let (status, consumed, bytes, fields) =
            reader.read_record(input.fill_buf()?, &mut data[length..], &mut ends[width..]);
        input.consume(consumed);
        length += bytes;
        width += fields;
        match status {
            InputEmpty => continue,
            End => break,
            OutputFull | OutputEndsFull => anyhow::bail!("Preview record too wide"),
            Record => {}
        }
        let header = columns.is_empty();
        ensure!(
            header || width == columns.len(),
            "Inconsistent record width"
        );
        if header || (total >= offset && rows.len() < limit) {
            budget.reserve_table(width, rows.len() + usize::from(!header), 0)?;
            let mut start = 0;
            let mut values = Vec::with_capacity(width);
            for &end in &ends[..width] {
                values.push(budget.string(std::str::from_utf8(&data[start..end])?));
                start = end;
            }
            if header {
                columns = values;
            } else {
                rows.push(values);
            }
        }
        if !header {
            total += 1;
        }
        length = 0;
        width = 0;
    }
    Ok(json!({"kind":"table","sheets":[],"columns":columns,"rows":rows,"total_rows":total}))
}

fn text_preview(file: File, mut offset: usize, limit: usize) -> Result<Value> {
    let mut reader = BufReader::new(file);
    let mut text = String::new();
    let mut truncated = false;
    let mut pending = Vec::new();
    let mut count = 0;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            ensure!(pending.is_empty(), "Invalid UTF-8");
            break;
        }
        let size = bytes.len();
        pending.extend_from_slice(bytes);
        reader.consume(size);
        let valid = match std::str::from_utf8(&pending) {
            Ok(s) => s,
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&pending[..error.valid_up_to()])?
            }
            Err(error) => return Err(error.into()),
        };
        let consumed = valid.len();
        for c in valid.chars() {
            if offset > 0 {
                offset -= 1;
            } else if count >= limit {
                truncated = true;
                break;
            } else {
                text.push(c);
                count += 1;
            }
        }
        if truncated {
            break;
        }
        pending.drain(..consumed);
    }
    Ok(json!({"kind":"text","text":text,"truncated":truncated}))
}

fn mail_body(data: &[u8]) -> Result<String> {
    let mail = mailparse::parse_mail(data)?;
    let mut parts = vec![&mail];
    let mut text = String::new();
    while let Some(part) = parts.pop() {
        let disposition = part.get_content_disposition();
        if disposition.disposition == mailparse::DispositionType::Attachment
            || disposition.params.contains_key("filename")
            || part.ctype.params.contains_key("name")
        {
            continue;
        }
        if !part.subparts.is_empty() {
            parts.extend(part.subparts.iter().rev());
            continue;
        }
        match part.ctype.mimetype.as_str() {
            "text/plain" => text.push_str(&part.get_body()?),
            "text/html" => text.push_str(&formats::visible(&part.get_body()?)),
            _ => continue,
        }
        text.push('\n');
    }
    Ok(text.trim_end().to_owned())
}

fn office_preview(file: File, kind: &str, mut offset: usize, limit: usize) -> Result<Value> {
    use quick_xml::events::Event;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut parts = Vec::new();
    for index in 0..zip.len() {
        let part = zip.by_index(index)?;
        vz_core::parsers::check_expansion(index + 1, 0, part.size(), part.compressed_size())?;
        let name = part.name();
        if kind == "docx" && name == "word/document.xml" {
            parts.push((0, index));
        } else if kind == "pptx" {
            if let Some(slide) = name
                .strip_prefix("ppt/slides/")
                .and_then(|s| s.strip_suffix(".xml"))
                .filter(|s| !s.contains('/'))
            {
                let number = slide
                    .strip_prefix("slide")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(index);
                parts.push((number, index));
            }
        }
    }
    ensure!(!parts.is_empty(), "Missing Office content");
    parts.sort_unstable();
    let mut text = String::new();
    let mut remaining = limit;
    let mut buffer = Vec::new();
    for (_, index) in parts {
        let part = zip.by_index(index)?;
        let declared = part.size();
        let mut reader =
            quick_xml::Reader::from_reader(BufReader::new(part.take(declared.saturating_add(1))));
        let mut in_text = false;
        loop {
            buffer.clear();
            let event = reader.read_event_into(&mut buffer)?;
            ensure!(
                reader.buffer_position() <= declared,
                "Invalid Office part size"
            );
            let fragment = match event {
                Event::Start(tag) => {
                    in_text = tag.local_name().as_ref() == b"t";
                    continue;
                }
                Event::End(tag) => {
                    in_text = false;
                    if tag.local_name().as_ref() != b"p" {
                        continue;
                    }
                    "\n".into()
                }
                Event::Text(value) if in_text => value.decode()?,
                Event::GeneralRef(value) if in_text => {
                    let entity = format!("&{};", value.decode()?);
                    quick_xml::escape::unescape(&entity)?.into_owned().into()
                }
                Event::DocType(_) => anyhow::bail!("Unexpected Office DTD"),
                Event::Eof => break,
                _ => continue,
            };
            for c in fragment.chars() {
                if offset > 0 {
                    offset -= 1;
                } else if remaining == 0 {
                    return Ok(json!({"kind":"text","text":text,"truncated":true}));
                } else {
                    text.push(c);
                    remaining -= 1;
                }
            }
        }
    }
    Ok(json!({"kind":"text","text":text,"truncated":false}))
}

fn preview_file(
    kind: &str,
    mut file: File,
    sheet: Option<Sheet<'_>>,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    let mut budget = Budget {
        remaining: MAX_CHARS - 128,
        slots: 0,
    };
    let mut sheets = Vec::new();
    let mut rows = Vec::new();
    let limit_rows = limit.min(MAX_ROWS);
    let columns;
    let mut total = 0;
    match kind {
        "csv" | "tsv" => return csv_preview(file, offset, limit_rows, &mut budget),
        "parquet" => {
            let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
            let schema = builder.schema();
            total = usize::try_from(builder.metadata().file_metadata().num_rows())?;
            budget.reserve_table(
                schema.fields().len(),
                total.saturating_sub(offset).min(limit_rows),
                0,
            )?;
            columns = schema
                .fields()
                .iter()
                .map(|f| budget.string(f.name()))
                .collect::<Vec<_>>();
            if offset < total && limit_rows > 0 {
                for batch in builder.with_offset(offset).with_limit(limit_rows).build()? {
                    let batch = batch?;
                    let formatters = batch
                        .columns()
                        .iter()
                        .map(|a| ArrayFormatter::try_new(a.as_ref(), &Default::default()))
                        .collect::<Result<Vec<_>, _>>()?;
                    for i in 0..batch.num_rows() {
                        let mut row = Vec::new();
                        for f in &formatters {
                            row.push(budget.string(&f.value(i).try_to_string()?));
                        }
                        rows.push(row);
                    }
                }
            }
        }
        "xlsx" => {
            let mut zip = zip::ZipArchive::new(file.try_clone()?)?;
            for index in 0..zip.len() {
                let part = zip.by_index(index)?;
                vz_core::parsers::check_expansion(
                    index + 1,
                    0,
                    part.size(),
                    part.compressed_size(),
                )?;
            }
            file.rewind()?;
            let mut book: Xlsx<_> = calamine::open_workbook_from_rs(file)?;
            let names = book.sheet_names();
            ensure!(names.len() <= MAX_COLUMNS, "Too many sheets");
            let name = match sheet {
                Some(Sheet::Name(name)) => name,
                Some(Sheet::Index(index)) => names.get(index).context("Unknown sheet")?,
                None => names.first().context("Empty workbook")?,
            };
            budget.reserve_table(0, 0, names.len())?;
            sheets.extend(names.iter().map(|s| budget.string(s)));
            let mut reader = book.worksheet_cells_reader(name)?;
            let mut cells = std::collections::BTreeMap::new();
            let mut width = 0;
            while let Some(cell) = reader.next_cell()? {
                let (r, c) = cell.get_position();
                let (r, c) = (r as usize, c as usize);
                ensure!(r < 1_048_576 && c < 16_384, "Invalid cell");
                width = width.max(c + 1);
                total = total.max(r);
                budget.reserve_table(
                    width,
                    total.saturating_sub(offset).min(limit_rows),
                    sheets.len(),
                )?;
                if r == 0 || (r > offset && r - offset <= limit_rows) {
                    use calamine::DataRef;
                    let value = match cell.get_value() {
                        DataRef::SharedString(s) => budget.string(s),
                        DataRef::String(s) | DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => {
                            budget.string(s)
                        }
                        other => budget.string(&calamine::Data::from(other.clone()).to_string()),
                    };
                    cells.insert((r, c), value);
                }
            }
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
        "txt" | "md" | "markdown" | "json" | "log" => {
            return text_preview(file, offset, limit.min(MAX_CHARS))
        }
        "docx" | "pptx" => return office_preview(file, kind, offset, limit.min(MAX_CHARS)),
        "html" | "htm" | "eml" => {
            // Bound markup and MIME parsing independently of attachment size.
            let mut data = Vec::new();
            let window = (MAX_CHARS * 16) as u64;
            let truncated = file.metadata()?.len() > window;
            file.take(window).read_to_end(&mut data)?;
            let text = if kind == "eml" {
                mail_body(&data)?
            } else {
                formats::visible(&String::from_utf8_lossy(&data))
            };
            let mut chars = text.chars().skip(offset);
            let text = chars
                .by_ref()
                .take(limit.min(MAX_CHARS))
                .collect::<String>();
            return Ok(
                json!({"kind":"text","text":text,"truncated":truncated || chars.next().is_some()}),
            );
        }
        _ => anyhow::bail!("Unsupported format"),
    }
    Ok(json!({"kind":"table","sheets":sheets,"columns":columns,"rows":rows,"total_rows":total}))
}

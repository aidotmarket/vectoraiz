use super::{check, detect, Action, Pass};
use anyhow::{ensure, Context, Result};
use arrow_array::{Array, ArrayRef, GenericStringArray, OffsetSizeTrait, RecordBatch};
use arrow_cast::display::ArrayFormatter;
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::{
    arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder},
    ArrowWriter,
};
use parquet::file::properties::WriterProperties;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, Write},
    sync::Arc,
};
use vz_core::{office, pipeline::sha256};

const OFFICE_LIMIT: Option<u64> = Some(512 * 1024 * 1024);

pub fn supported(kind: &str) -> bool {
    matches!(
        kind,
        "csv"
            | "parquet"
            | "docx"
            | "pptx"
            | "xlsx"
            | "md"
            | "markdown"
            | "txt"
            | "html"
            | "htm"
            | "eml"
    )
}

impl Pass<'_> {
    pub fn process(&mut self, data: Vec<u8>) -> Result<Vec<u8>> {
        match self.kind {
            "docx" | "xlsx" | "pptx" => self.office(data),
            "eml" => self.mail(&data),
            "html" | "htm" => {
                let plain = visible(std::str::from_utf8(&data)?);
                let text = self.text(&plain, "body", None, None);
                let escaped = text
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                Ok(
                    format!("<!doctype html><meta charset=\"utf-8\"><pre>{escaped}</pre>")
                        .into_bytes(),
                )
            }
            "md" | "markdown" | "txt" => {
                let text = std::str::from_utf8(&data)?;
                ensure!(!text.contains('\0'), "Binary input");
                if self.kind == "txt" {
                    return Ok(self.text(text, "body", None, None).into_bytes());
                }
                let decoded = markdown_text(text);
                let clean = self.text(&decoded, "body", None, None);
                // Preserve clean headings and paragraphs only when every byte
                // outside visible text is ordinary Markdown formatting.
                if clean == decoded
                    && !text.contains(['<', '>', '&'])
                    && text
                        .lines()
                        .map(|line| line.trim_start_matches('#').trim_start())
                        .eq(decoded.lines())
                {
                    return Ok(data);
                }
                Ok(clean
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .into_bytes())
            }
            _ => anyhow::bail!("Unsupported format"),
        }
    }

    fn columns(&mut self, names: &[String]) -> Result<Vec<Column>> {
        let mut columns = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let action = self.column(name, index, &index.to_string());
            if action == Action::Drop {
                continue;
            }
            let heading = if action == Action::Keep {
                name.to_owned()
            } else {
                self.text(name, "header", None, Some(index))
            };
            columns.push(Column {
                index,
                heading,
                hint: self.hint(index),
                keep: action == Action::Keep,
            });
        }
        ensure!(!columns.is_empty(), "No columns selected");
        Ok(columns)
    }

    pub fn csv(&mut self, data: impl Read, delimiter: u8, output: impl Write) -> Result<()> {
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .from_reader(data);
        let names = reader
            .headers()?
            .iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let columns = self.columns(&names)?;
        let mut writer = csv::WriterBuilder::new()
            .delimiter(delimiter)
            .from_writer(output);
        writer.write_record(columns.iter().map(|col| &col.heading))?;
        for (row, record) in reader.records().enumerate() {
            check(self.cancel)?;
            let record = record.map_err(|error| match error.kind() {
                csv::ErrorKind::UnequalLengths { .. } => anyhow::anyhow!(MALFORMED),
                _ => error.into(),
            })?;
            let values = columns
                .iter()
                .map(|col| {
                    let value = &record[col.index];
                    if col.keep {
                        value.into()
                    } else {
                        self.text(
                            value,
                            &format!("row {} column {}", row + 2, col.index + 1),
                            col.hint,
                            Some(col.index),
                        )
                    }
                })
                .collect::<Vec<String>>();
            self.detector.check_spill()?;
            writer.write_record(values)?;
        }
        writer.flush()?;
        Ok(())
    }

    pub(super) fn parquet_stream(
        &mut self,
        file: &mut File,
        mut output: impl Write + Send,
    ) -> Result<()> {
        let options = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
        let reader = |file: &File| {
            ParquetRecordBatchReaderBuilder::try_new_with_options(
                file.try_clone()?,
                options.clone(),
            )
        };
        let mut builder = reader(file)?;
        let fields = builder.schema().fields().clone();
        let names = fields
            .iter()
            .map(|field| field.name().to_owned())
            .collect::<Vec<_>>();
        let columns = self.columns(&names)?;
        // Decide the schema across all batches before writing any row group.
        let mut stringify = BTreeSet::new();
        let numeric: Vec<_> = columns
            .iter()
            .filter(|col| !col.keep && fields[col.index].data_type().is_numeric())
            .collect();
        if !numeric.is_empty() {
            stringify.extend(
                numeric
                    .iter()
                    .filter(|col| col.hint.is_some())
                    .map(|col| col.index),
            );
            let inspection = builder.with_batch_size(1024).build()?;
            for batch in inspection {
                check(self.cancel)?;
                let batch = batch?;
                for col in &numeric {
                    if stringify.contains(&col.index) {
                        continue;
                    }
                    let array = batch.column(col.index);
                    let formatter = ArrayFormatter::try_new(array.as_ref(), &Default::default())?;
                    for row in 0..array.len() {
                        if array.is_null(row) {
                            continue;
                        }
                        let value = formatter.value(row).try_to_string()?;
                        if self.detector.matches(&value) {
                            stringify.insert(col.index);
                            break;
                        }
                    }
                }
            }
            // File clones share a cursor. Finish inspection before rewinding.
            file.rewind()?;
            builder = reader(file)?;
            ensure!(builder.schema().fields() == &fields, "Source changed");
        }
        let mut output_fields = Vec::new();
        for col in &columns {
            let field = &fields[col.index];
            let ty = field.data_type();
            ensure!(
                matches!(
                    ty,
                    DataType::Utf8
                        | DataType::LargeUtf8
                        | DataType::Boolean
                        | DataType::Date32
                        | DataType::Date64
                        | DataType::Timestamp(_, _)
                        | DataType::Time32(_)
                        | DataType::Time64(_)
                ) || ty.is_numeric(),
                "Unsupported Parquet carrier"
            );
            let output_type = if stringify.contains(&col.index) {
                DataType::Utf8
            } else {
                ty.clone()
            };
            output_fields.push(Field::new(&col.heading, output_type, field.is_nullable()));
        }
        let schema = Arc::new(Schema::new(output_fields));
        let mut writer = if self.verify {
            None
        } else {
            let properties = WriterProperties::builder()
                .set_max_row_group_size(16 * 1024)
                .build();
            Some(ArrowWriter::try_new(
                &mut output,
                schema.clone(),
                Some(properties),
            )?)
        };
        for batch in builder.with_batch_size(1024).build()? {
            check(self.cancel)?;
            let batch = batch?;
            let mut arrays = Vec::new();
            for col in &columns {
                let array = batch.column(col.index);
                let changed = match array.data_type() {
                    DataType::Utf8 if !col.keep => self.strings::<i32>(array, col)?,
                    DataType::LargeUtf8 if !col.keep => self.strings::<i64>(array, col)?,
                    _ if stringify.contains(&col.index) => {
                        let formatter =
                            ArrayFormatter::try_new(array.as_ref(), &Default::default())?;
                        let mut values = Vec::with_capacity(array.len());
                        for row in 0..array.len() {
                            values.push(if array.is_null(row) {
                                None
                            } else {
                                let value = formatter.value(row).try_to_string()?;
                                Some(self.text(
                                    &value,
                                    &format!("column {}", col.index + 1),
                                    col.hint,
                                    Some(col.index),
                                ))
                            });
                        }
                        Arc::new(arrow_array::StringArray::from(values))
                    }
                    _ => array.clone(),
                };
                arrays.push(changed);
            }
            self.detector.check_spill()?;
            if let Some(writer) = &mut writer {
                writer.write(&RecordBatch::try_new(schema.clone(), arrays)?)?;
                if writer.in_progress_size() >= 16 * 1024 * 1024 {
                    writer.flush()?;
                }
            }
        }
        if let Some(writer) = writer {
            writer.close()?;
        }
        Ok(())
    }

    fn strings<O: OffsetSizeTrait>(&mut self, array: &ArrayRef, col: &Column) -> Result<ArrayRef> {
        let input = array
            .as_any()
            .downcast_ref::<GenericStringArray<O>>()
            .context("Expected string array")?;
        let location = format!("column {}", col.index + 1);
        let values = input
            .iter()
            .map(|value| value.map(|s| self.text(s, &location, col.hint, Some(col.index))));
        Ok(Arc::new(GenericStringArray::<O>::from_iter(values)))
    }

    fn mail(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        use mailparse::{DispositionType, MailAddr, MailHeaderMap};
        let mail = mailparse::parse_mail(data)?;
        let mut result = String::new();
        for name in ["From", "To", "Cc", "Bcc", "Reply-To", "Subject"] {
            for header in mail.headers.get_all_headers(name) {
                let value = header.get_value();
                let clean = if name == "Subject" || self.verify {
                    self.text(&value, name, None, None)
                } else {
                    let mut recipients = Vec::new();
                    for entry in mailparse::addrparse_header(header)?.iter() {
                        let addresses = match entry {
                            MailAddr::Single(single) => std::slice::from_ref(single),
                            MailAddr::Group(group) => {
                                recipients.push(self.text(
                                    &group.group_name,
                                    name,
                                    Some(detect::PERSON),
                                    None,
                                ));
                                group.addrs.as_slice()
                            }
                        };
                        for address in addresses {
                            let email = self.text(&address.addr, name, Some(detect::EMAIL), None);
                            let display = address
                                .display_name
                                .as_ref()
                                .map(|s| self.text(s, name, Some(detect::PERSON), None));
                            recipients.push(match display {
                                Some(person) => format!("{person} <{email}>"),
                                None => email,
                            });
                        }
                    }
                    recipients.join(", ")
                }
                .replace(['\r', '\n', '\0'], " ");
                result.push_str(&format!("{name}: {clean}\r\n"));
            }
        }
        result.push_str("MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n");
        let mut bodies = 0;
        let mut parts = vec![&mail];
        while let Some(part) = parts.pop() {
            check(self.cancel)?;
            let disposition = part.get_content_disposition();
            if disposition.disposition == DispositionType::Attachment
                || disposition.params.contains_key("filename")
                || part.ctype.params.contains_key("name")
            {
                continue;
            }
            if !part.subparts.is_empty() {
                parts.extend(part.subparts.iter().rev());
                continue;
            }
            let body = match part.ctype.mimetype.as_str() {
                "text/plain" => part.get_body()?,
                "text/html" => visible(&part.get_body()?),
                _ => continue,
            };
            result.push_str(&self.text(&body, "body", None, None));
            result.push_str("\r\n");
            bodies += 1;
        }
        ensure!(bodies > 0, "No supported mail body");
        Ok(result.into_bytes())
    }

    fn discover_authors(&mut self, xml: &str) -> Result<()> {
        use quick_xml::events::Event;
        let mut reader = quick_xml::Reader::from_str(xml);
        loop {
            match reader.read_event()? {
                Event::Start(tag)
                    if matches!(
                        tag.local_name().as_ref(),
                        b"creator" | b"lastModifiedBy" | b"author" | b"Author" | b"Manager"
                    ) =>
                {
                    let text = reader.read_text(tag.name())?;
                    let name = quick_xml::escape::unescape(&text)?;
                    self.text(&name, "metadata", Some(detect::PERSON), None);
                }
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(())
    }

    fn office(&mut self, data: Vec<u8>) -> Result<Vec<u8>> {
        if !self.policy.strip_office_metadata && !self.verify {
            self.preview.warnings.push("Office metadata is removed by the safe rebuild even when metadata stripping is disabled.".into());
        }
        let name = format!("document.{}", self.kind);
        // The first pass removes metadata, expands shared strings and freezes
        // formulas. Inspect the resulting stable locations for hash-bound edits.
        let sanitized = if self.verify {
            data
        } else {
            let (clean, report) =
                office::rebuild_bounded(&name, &data, &BTreeMap::new(), OFFICE_LIMIT)?;
            if self.detector.discovering() {
                for part in report
                    .removals
                    .iter()
                    .filter(|part| part.location.starts_with("docProps/"))
                {
                    self.discover_authors(&part.value)?;
                }
            }
            clean
        };
        let report = office::inspect_bounded(&name, &sanitized, OFFICE_LIMIT)?;
        ensure!(
            !report.warnings.iter().any(|w| w.contains("kept hidden")),
            "Hidden Office content"
        );
        let mut edits = BTreeMap::new();
        let mut grouped = BTreeSet::new();
        let mut headers = BTreeMap::new();
        let values = &report.inventory;
        for (i, item) in values.iter().enumerate() {
            check(self.cancel)?;
            let Some(value) = item.value.as_deref() else {
                continue;
            };
            ensure!(
                !(item.location.contains("/media/")
                    || item.location.ends_with("/@hidden")
                    || item.location.ends_with("}hidden") && matches!(value, "1" | "true")),
                "Unsupported Office carrier"
            );
            if grouped.contains(&i) || value.is_empty() {
                continue;
            }
            if item.location.ends_with("/@displayed-text") || item.location.ends_with("/@heading") {
                let (parent, _) = item.location.rsplit_once('/').unwrap();
                let prefix = format!("{parent}/");
                let nodes: Vec<_> = values
                    .iter()
                    .enumerate()
                    .skip(i + 1)
                    .take_while(|(_, v)| v.location.starts_with(&prefix))
                    .filter(|(_, v)| v.location.contains("}t[") && v.location.ends_with("/text"))
                    .collect();
                if nodes.is_empty() {
                    continue;
                }
                let joined = nodes
                    .iter()
                    .filter_map(|(_, node)| node.value.as_deref())
                    .collect::<String>();
                let clean = self.cell(parent, &joined, &mut headers)?;
                if clean != joined && !self.verify {
                    for (n, (idx, node)) in nodes.iter().enumerate() {
                        grouped.insert(*idx);
                        let prior = node.value.as_deref().unwrap_or_default();
                        edits.insert(
                            node.location.clone(),
                            office::Edit {
                                expected_sha256: sha256(prior.as_bytes()),
                                value: if n == 0 { clean.clone() } else { String::new() },
                            },
                        );
                    }
                } else {
                    grouped.extend(nodes.iter().map(|(idx, _)| *idx));
                }
                continue;
            }
            if !item.content && !item.location.ends_with("/text") {
                continue;
            }
            let clean = self.cell(&item.location, value, &mut headers)?;
            if clean != value && !self.verify {
                ensure!(
                    item.kind != "Office typed value",
                    "Cannot insert a text token into a typed Office value"
                );
                edits.insert(
                    item.location.clone(),
                    office::Edit {
                        expected_sha256: sha256(value.as_bytes()),
                        value: clean,
                    },
                );
            }
        }
        if self.verify || edits.is_empty() {
            return Ok(sanitized);
        }
        Ok(office::rebuild_bounded(&name, &sanitized, &edits, OFFICE_LIMIT)?.0)
    }
}

struct Column {
    index: usize,
    heading: String,
    hint: Option<detect::Kind>,
    keep: bool,
}

impl Pass<'_> {
    fn cell(
        &mut self,
        location: &str,
        value: &str,
        headers: &mut BTreeMap<String, (usize, Action, Option<detect::Kind>)>,
    ) -> Result<String> {
        let Some((parent, cell)) = location.split_once("/cell/") else {
            return Ok(self.text(value, location, None, None));
        };
        let sheet = parent.split_once(".xml/").map_or(parent, |(part, _)| part);
        let sheet = sheet.strip_prefix("xl/worksheets/").unwrap_or(sheet);
        let reference = cell.split('/').next().unwrap();
        let letters = reference.trim_end_matches(|c: char| c.is_ascii_digit());
        let header = &reference[letters.len()..] == "1";
        let index = headers.len();
        let identity = format!("{sheet}/{letters}");
        if let std::collections::btree_map::Entry::Vacant(entry) = headers.entry(identity.clone()) {
            let name = if header { value } else { letters };
            ensure!(
                self.column_action(name, &self.column_key(&identity)) != Action::Drop,
                XLSX_DROP
            );
            entry.insert((index, self.column(name, index, &identity), self.hint(index)));
        }
        let (index, action, hint) = headers[&identity];
        if action == Action::Keep {
            return Ok(value.into());
        }
        Ok(self.text(
            value,
            location,
            if header { None } else { hint },
            Some(index),
        ))
    }
}

const XLSX_DROP: &str = "Office XLSX skipped because column deletion is unsupported.";
const MALFORMED: &str = "CSV skipped because a record width differs from the header.";
const AMBIGUOUS: &str = "CSV skipped because the delimiter is ambiguous.";

pub(super) fn reason(error: &anyhow::Error) -> &'static str {
    let message = error.to_string();
    match message.as_str() {
        XLSX_DROP => "unsupported_column_drop",
        MALFORMED => "malformed_csv",
        AMBIGUOUS => "ambiguous_delimiter",
        office::OFFICE_MEMORY_LIMIT => "too_large",
        "Binary input" => "binary_input",
        "Source changed" => "source_changed",
        _ if message.starts_with("encrypted Office ZIP part")
            || message.contains("Password required") =>
        {
            "encrypted"
        }
        _ => "inspection_failed",
    }
}

pub(super) fn warning(error: &anyhow::Error) -> Option<&'static str> {
    if error.to_string() == office::OFFICE_MEMORY_LIMIT {
        return Some("office_memory_limit: Office file skipped because the package exceeds the 512 MiB memory limit.");
    }
    [XLSX_DROP, AMBIGUOUS, MALFORMED]
        .into_iter()
        .find(|msg| error.to_string() == *msg)
}

pub(super) fn delimiter(mut data: impl Read + Seek) -> Result<u8> {
    let mut matched = Vec::new();
    for separator in [b',', b';', b'\t'] {
        data.rewind()?;
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(separator)
            .from_reader(&mut data);
        if reader.headers()?.len() > 1 {
            matched.push(separator);
        }
    }
    ensure!(matched.len() <= 1, AMBIGUOUS);
    data.rewind()?;
    Ok(matched.first().copied().unwrap_or(b','))
}

fn markdown_text(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, TagEnd};
    // Parse escapes and entities once. Join adjacent visible runs so inline
    // emphasis, links and code spans cannot split a single identifier.
    let mut plain = String::new();
    let mut boundary = false;
    for event in Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH) {
        match event {
            Event::Text(value) | Event::Code(value) | Event::Html(value) => {
                if boundary && !plain.is_empty() && !plain.ends_with('\n') {
                    plain.push('\n');
                }
                boundary = false;
                plain.push_str(&value);
            }
            Event::SoftBreak | Event::HardBreak => plain.push('\n'),
            Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::CodeBlock,
            )
            | Event::Rule => boundary = true,
            _ => {}
        }
    }
    if text.ends_with('\n') && !plain.ends_with('\n') {
        plain.push('\n');
    }
    plain
}

pub(super) fn visible(html: &str) -> String {
    let document = scraper::Html::parse_document(html);
    let mut plain = String::new();
    for node in document.root_element().descendants() {
        if let Some(element) = node.value().as_element() {
            if matches!(
                element.name(),
                "p" | "div"
                    | "br"
                    | "li"
                    | "tr"
                    | "td"
                    | "th"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "section"
                    | "article"
            ) && !plain.ends_with('\n')
            {
                plain.push('\n');
            }
        } else if let Some(text) = node.value().as_text() {
            if !node.ancestors().any(|parent| {
                parent.value().as_element().is_some_and(|e| {
                    matches!(
                        e.name(),
                        "script" | "style" | "template" | "head" | "noscript"
                    ) || e.attr("hidden").is_some()
                })
            }) {
                plain.push_str(text);
            }
        }
    }
    plain
}

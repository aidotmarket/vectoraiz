use super::{check, detect, Action, Pass};
use anyhow::{ensure, Context, Result};
use arrow_array::{Array, ArrayRef, GenericStringArray, OffsetSizeTrait, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use parquet::arrow::{
    arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder},
    ArrowWriter,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use vz_core::{office, pipeline::sha256};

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
            "csv" => self.csv(&data),
            "parquet" => self.parquet(data),
            "docx" | "xlsx" | "pptx" => self.office(&data),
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
                Ok(self.text(text, "body", None, None).into_bytes())
            }
            _ => anyhow::bail!("Unsupported format"),
        }
    }

    fn columns(&mut self, names: &[String]) -> Result<Vec<Column>> {
        let mut columns = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let action = self.column(name, index);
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
                hint: detect::column_hint(name),
                keep: action == Action::Keep,
            });
        }
        ensure!(!columns.is_empty(), "No columns selected");
        Ok(columns)
    }

    fn csv(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        let mut reader = csv::Reader::from_reader(data);
        let names = reader
            .headers()?
            .iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let columns = self.columns(&names)?;
        let mut writer = csv::Writer::from_writer(Vec::new());
        writer.write_record(columns.iter().map(|col| &col.heading))?;
        for (row, record) in reader.records().enumerate() {
            check(self.cancel)?;
            let record = record?;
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
            writer.write_record(values)?;
        }
        writer.flush()?;
        Ok(writer.into_inner()?)
    }

    fn parquet(&mut self, data: Vec<u8>) -> Result<Vec<u8>> {
        let options = ArrowReaderOptions::new().with_skip_arrow_metadata(true);
        let reader =
            ParquetRecordBatchReaderBuilder::try_new_with_options(Bytes::from(data), options)?;
        let fields = reader.schema().fields();
        let names = fields
            .iter()
            .map(|field| field.name().to_owned())
            .collect::<Vec<_>>();
        let columns = self.columns(&names)?;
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
            output_fields.push(Field::new(&col.heading, ty.clone(), field.is_nullable()));
        }
        let schema = Arc::new(Schema::new(output_fields));
        let mut writer = ArrowWriter::try_new(Vec::new(), schema.clone(), None)?;
        for batch in reader.with_batch_size(1024).build()? {
            check(self.cancel)?;
            let batch = batch?;
            let mut arrays = Vec::new();
            for col in &columns {
                let array = batch.column(col.index);
                let changed = match array.data_type() {
                    DataType::Utf8 if !col.keep => self.strings::<i32>(array, col)?,
                    DataType::LargeUtf8 if !col.keep => self.strings::<i64>(array, col)?,
                    _ => array.clone(),
                };
                arrays.push(changed);
            }
            writer.write(&RecordBatch::try_new(schema.clone(), arrays)?)?;
        }
        Ok(writer.into_inner()?)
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
        use mailparse::{DispositionType, MailHeaderMap};
        let mail = mailparse::parse_mail(data)?;
        let mut result = String::new();
        for name in ["From", "To", "Cc", "Bcc", "Reply-To", "Subject"] {
            if let Some(value) = mail.headers.get_first_value(name) {
                let clean = self
                    .text(&value, name, None, None)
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

    fn office(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        if !self.policy.strip_office_metadata && !self.verify {
            self.preview.warnings.push("Office metadata is removed by the safe rebuild even when metadata stripping is disabled.".into());
        }
        let name = format!("document.{}", self.kind);
        // The first pass removes metadata, expands shared strings and freezes
        // formulas. Inspect the resulting stable locations for hash-bound edits.
        let sanitized = if self.verify {
            data.to_vec()
        } else {
            office::rebuild(&name, data, &BTreeMap::new())?.0
        };
        let report = office::inspect(&name, &sanitized)?;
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
                !item.location.contains("/media/")
                    && !item.location.ends_with("/@hidden")
                    && !(item.location.ends_with("}hidden") && matches!(value, "1" | "true")),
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
                let hint = sheet_hint(parent, &joined, &mut headers);
                let clean = self.text(&joined, parent, hint, None);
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
            let hint = sheet_hint(&item.location, value, &mut headers);
            let clean = self.text(value, &item.location, hint, None);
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
        Ok(office::rebuild(&name, &sanitized, &edits)?.0)
    }
}

struct Column {
    index: usize,
    heading: String,
    hint: Option<detect::Kind>,
    keep: bool,
}

fn sheet_hint(
    location: &str,
    value: &str,
    headers: &mut BTreeMap<String, detect::Kind>,
) -> Option<detect::Kind> {
    let (sheet, cell) = location.split_once("/cell/")?;
    let reference = cell.split('/').next()?;
    let column = reference.trim_end_matches(|c: char| c.is_ascii_digit());
    let key = format!("{sheet}/{column}");
    if &reference[column.len()..] == "1" {
        if let Some(hint) = detect::column_hint(value) {
            headers.insert(key, hint);
        }
        None
    } else {
        headers.get(&key).copied()
    }
}

fn visible(html: &str) -> String {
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

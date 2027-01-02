//! Private scan protocol for C1 projections and decoded release surfaces.
use crate::{estate_inventory::Unit, worker};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use unicode_normalization::UnicodeNormalization;

pub const MAX_UNIT_BYTES: usize = 256 * 1024;
const NORMALIZATION_VERSION: &str = "nfc-lf-v1";
const COLUMN_RULES_VERSION: &str = "table-columns-v2";
// Leave room for JSON escaping, request metadata and the reply frame.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const BATCH_UNITS: usize = 16_384;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Locale {
    #[serde(rename = "en-US")]
    Us,
    #[serde(rename = "en-GB")]
    Gb,
    #[serde(rename = "de-DE")]
    De,
    #[serde(rename = "fr-FR")]
    Fr,
    #[serde(rename = "nl-NL")]
    Nl,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScanRevision {
    pub item_id: i64,
    pub source_revision: String,
    pub projection_version: u32,
    pub analyzer_version: String,
    pub model_version: String,
    pub rules_version: String,
    pub locale: Locale,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateScanJob {
    pub revision: ScanRevision,
    pub runtime: PathBuf,
    pub units: Vec<Unit>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    table_columns: BTreeMap<String, u32>,
}

type TableColumns<'a> = BTreeMap<(&'a str, &'a str, u32), u32>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Entity {
    Person,
    Email,
    Iban,
    Phone,
    NationalId,
    Address,
    PersonalColumn,
    LabelledCandidate,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Finding {
    pub location: String,
    pub entity: Entity,
    pub start: usize,
    pub end: usize,
    pub value_sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EstateScanResult {
    pub revision: ScanRevision,
    pub findings: Vec<Finding>,
    pub peak_rss_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CharacterFinding {
    entity: Entity,
    start: usize,
    end: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnitResult {
    unit_sha256: String,
    label: bool,
    findings: Vec<CharacterFinding>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerResult {
    Complete(EstateWorkerOutput),
    RuntimeUnavailable,
    MemoryLimit,
    InvalidOutput,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct EstateWorkerOutput {
    pub revision: ScanRevision,
    pub results: serde_json::Value,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ModelSize {
    Sm,
    Md,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Models {
    en: ModelSize,
    de: ModelSize,
    fr: ModelSize,
    nl: ModelSize,
}

const SCANNER: &[u8] = include_bytes!("../../../scripts/estate-presidio/scan.py");
const RULES: &[u8] = include_bytes!("../../../scripts/estate-presidio/recognizers.yml");
const LOCK: &[u8] = include_bytes!("../../../scripts/estate-presidio/requirements.lock");

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn normalize(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .nfc()
        .collect()
}

fn models(runtime: &Path) -> Result<Models> {
    let path = runtime.join("models.json");
    ensure!(
        path.metadata()?.len() <= 256,
        "Invalid scanner model manifest"
    );
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

pub fn revision(
    runtime: &Path,
    item_id: i64,
    source_revision: String,
    locale: Locale,
) -> Result<ScanRevision> {
    let model_version = hash(&serde_json::to_vec(&models(runtime)?)?);
    Ok(ScanRevision {
        item_id,
        source_revision,
        projection_version: crate::estate_inventory::VERSION,
        analyzer_version: format!("presidio-2.2.366/{}", hash(LOCK)),
        model_version,
        rules_version: format!(
            "{NORMALIZATION_VERSION}/{COLUMN_RULES_VERSION}/{}/{}",
            hash(SCANNER),
            hash(RULES)
        ),
        locale,
    })
}

impl EstateScanJob {
    pub fn new(runtime: PathBuf, revision: ScanRevision, units: Vec<Unit>) -> Result<Self> {
        Self::from_projection(
            runtime,
            revision,
            crate::estate_inventory::Extraction {
                units,
                ..Default::default()
            },
        )
    }

    pub fn from_projection(
        runtime: PathBuf,
        revision: ScanRevision,
        mut projection: crate::estate_inventory::Extraction,
    ) -> Result<Self> {
        for unit in &mut projection.units {
            unit.value = normalize(&unit.value);
        }
        let job = Self {
            revision,
            runtime,
            units: projection.units,
            table_columns: projection.table_columns,
        };
        job.validate()?;
        Ok(job)
    }

    fn validate(&self) -> Result<()> {
        let mut locations = BTreeSet::new();
        for unit in &self.units {
            ensure!(
                !unit.location.is_empty()
                    && unit.location.len() <= 4096
                    && locations.insert(&unit.location),
                "Invalid or duplicate scan location"
            );
            ensure!(
                unit.value.len() <= MAX_UNIT_BYTES,
                "Scan unit exceeds limit"
            );
        }
        ensure!(
            self.table_columns
                .keys()
                .all(|location| locations.contains(location)),
            "Invalid scan column header location"
        );
        self.table_ranges()?;
        Ok(())
    }

    fn table_ranges(&self) -> Result<TableColumns<'_>> {
        let mut ranges = BTreeMap::new();
        for (location, &last_row) in &self.table_columns {
            let (sheet, first_row, column) =
                cell_location(location).context("Invalid scan column header location")?;
            ensure!(
                (1..=last_row).contains(&first_row)
                    && last_row <= 1_048_576
                    && ranges
                        .insert((sheet, column, first_row), last_row)
                        .is_none(),
                "Invalid scan table range"
            );
        }
        for ((&(sheet, column, _), &end), (&(next_sheet, next_column, start), _)) in
            ranges.iter().zip(ranges.iter().skip(1))
        {
            ensure!(
                (sheet, column) != (next_sheet, next_column) || end < start,
                "Overlapping scan table ranges"
            );
        }
        Ok(ranges)
    }

    pub(crate) fn batches(&self) -> impl Iterator<Item = Self> + '_ {
        let mut remaining = self.units.as_slice();
        std::iter::from_fn(move || {
            if remaining.is_empty() {
                return None;
            }
            let mut size = 0;
            let count = remaining
                .iter()
                .take(BATCH_UNITS)
                .take_while(|unit| {
                    size += unit.location.len() + unit.value.len() + 32;
                    size <= BATCH_BYTES
                })
                .count()
                .max(1);
            let (batch, rest) = remaining.split_at(count);
            remaining = rest;
            Some(Self {
                revision: self.revision.clone(),
                runtime: self.runtime.clone(),
                units: batch.to_vec(),
                table_columns: BTreeMap::new(),
            })
        })
    }

    pub(crate) fn decode_batch(&self, output: EstateWorkerOutput) -> Result<Vec<UnitResult>> {
        ensure!(
            self.revision == output.revision,
            "Scanner revision does not match"
        );
        let results: Vec<UnitResult> = serde_json::from_value(output.results)
            .map_err(|_| anyhow::anyhow!("Invalid scanner output"))?;
        ensure!(
            results.len() == self.units.len(),
            "Incomplete scanner output"
        );
        Ok(results)
    }

    #[cfg(test)]
    pub(crate) fn checked_result(
        &self,
        output: EstateWorkerOutput,
        peak: u64,
    ) -> Result<EstateScanResult> {
        let mut results = Some(self.decode_batch(output)?);
        self.finish_results(|| Ok((results.take().context("Incomplete scanner output")?, peak)))
    }

    pub(crate) fn finish_results(
        &self,
        mut next_batch: impl FnMut() -> Result<(Vec<UnitResult>, u64)>,
    ) -> Result<EstateScanResult> {
        let mut peak_rss_bytes = 0;
        let mut results = Vec::new().into_iter();
        let mut findings = BTreeSet::new();
        let ranges = self.table_ranges()?;
        let mut tables = BTreeMap::<_, Vec<_>>::new();
        for (index, unit) in self.units.iter().enumerate() {
            if results.len() == 0 {
                let (batch, peak) = next_batch()?;
                peak_rss_bytes = peak_rss_bytes.max(peak);
                results = batch.into_iter();
            }
            let result = results.next().context("Incomplete scanner output")?;
            ensure!(
                result.unit_sha256 == hash(unit.value.as_bytes()),
                "Scanner unit changed"
            );
            let matched = !result.findings.is_empty();
            if matched {
                let offsets: Vec<_> = unit
                    .value
                    .char_indices()
                    .map(|(i, _)| i)
                    .chain(std::iter::once(unit.value.len()))
                    .collect();
                for finding in result.findings {
                    ensure!(
                        finding.start < finding.end
                            && finding.end < offsets.len()
                            && finding.entity != Entity::PersonalColumn,
                        "Invalid scanner span"
                    );
                    let start = offsets[finding.start];
                    let end = offsets[finding.end];
                    findings.insert(Finding {
                        location: unit.location.clone(),
                        entity: finding.entity,
                        start,
                        end,
                        value_sha256: hash(&unit.value.as_bytes()[start..end]),
                    });
                }
            }
            if let Some((sheet, row, column)) = cell_location(&unit.location) {
                let first_row = ranges
                    .range(..=(sheet, column, row))
                    .next_back()
                    .filter(|&(&(s, c, _), &end)| (s, c) == (sheet, column) && row <= end)
                    .map(|(&(_, _, start), _)| start);
                tables.entry((sheet, column, first_row)).or_default().push((
                    row == first_row.unwrap_or(1),
                    index,
                    matched,
                    result.label,
                ));
            }
        }
        ensure!(results.len() == 0, "Excess scanner output");
        // Verified XLSX table ranges keep their own scope when projected to
        // derived CSV. Outside those ranges, row 1 is the header convention.
        for cells in tables.values() {
            let header = cells
                .iter()
                .any(|&(is_header, _, matched, label)| is_header && (matched || label));
            let (mut nonempty, mut matched) = (0, 0);
            for &(is_header, index, found, _) in cells {
                if !is_header && !self.units[index].value.trim().is_empty() {
                    nonempty += 1;
                    matched += usize::from(found);
                }
            }
            if header || matched > nonempty / 2 {
                for &(_, index, _, _) in cells {
                    let unit = &self.units[index];
                    findings.insert(Finding {
                        location: unit.location.clone(),
                        entity: Entity::PersonalColumn,
                        start: 0,
                        end: unit.value.len(),
                        value_sha256: hash(unit.value.as_bytes()),
                    });
                }
            }
        }
        Ok(EstateScanResult {
            revision: self.revision.clone(),
            findings: findings.into_iter().collect(),
            peak_rss_bytes,
        })
    }

    /// The parser worker already runs under the offline process-group supervisor.
    pub fn run_in_worker(&self, out: impl Write) -> Result<()> {
        let reply = self
            .python_reply()
            .unwrap_or(WorkerResult::RuntimeUnavailable);
        worker::write_frame(out, &reply)
    }

    fn python_reply(&self) -> Result<WorkerResult> {
        ensure!(cfg!(all(
            target_os = "macos",
            target_arch = "aarch64",
            debug_assertions
        )));
        self.validate()?;
        ensure!(
            self.revision
                == revision(
                    &self.runtime,
                    self.revision.item_id,
                    self.revision.source_revision.clone(),
                    self.revision.locale
                )?,
            "Scanner revision changed"
        );
        let script = self.runtime.join("scan.py");
        let rules = self.runtime.join("recognizers.yml");
        ensure!(
            std::fs::read(&script)? == SCANNER && std::fs::read(rules)? == RULES,
            "Scanner resources changed"
        );
        let mut child = Command::new(self.runtime.join("python/bin/python3.12"))
            .args(["-I", "-B"])
            .arg(script)
            .env_clear()
            .env("OPENBLAS_NUM_THREADS", "1")
            .env("OMP_NUM_THREADS", "1")
            .env("VECLIB_MAXIMUM_THREADS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Scanner runtime unavailable")?;
        let exchange = (|| -> Result<_> {
            let values: Vec<_> = self.units.iter().map(|unit| unit.value.as_str()).collect();
            worker::write_frame(
                child.stdin.take().context("Scanner stdin")?,
                &serde_json::json!({"locale": self.revision.locale, "units": values}),
            )?;
            let stdout = BufReader::new(child.stdout.take().context("Scanner stdout")?);
            worker::read_single_frame(stdout)
        })();
        if exchange.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        match (status.code(), exchange) {
            (Some(0), Ok(results)) => Ok(WorkerResult::Complete(EstateWorkerOutput {
                revision: self.revision.clone(),
                results,
            })),
            (Some(73), _) => Ok(WorkerResult::MemoryLimit),
            (Some(74), _) => Ok(WorkerResult::RuntimeUnavailable),
            _ => Ok(WorkerResult::InvalidOutput),
        }
    }
}

fn cell_location(location: &str) -> Option<(&str, u32, &str)> {
    if let Some(suffix) = location.strip_prefix("csv/row/") {
        let (row, column) = suffix.split_once("/cell/")?;
        return Some(("csv", row.parse().ok()?, column));
    }
    let (sheet, reference) = location.rsplit_once("/cell/")?;
    let split = reference.find(|c: char| c.is_ascii_digit())?;
    let (column, row) = reference.split_at(split);
    if column.is_empty() || !column.bytes().all(|c| c.is_ascii_uppercase()) {
        return None;
    }
    Some((sheet, row.parse().ok()?, column))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unit(location: &str, value: &str) -> Unit {
        Unit {
            location: location.to_owned(),
            value: value.to_owned(),
        }
    }

    fn fixture_job(units: Vec<Unit>) -> EstateScanJob {
        EstateScanJob::new(
            PathBuf::new(),
            ScanRevision {
                item_id: 1,
                source_revision: "source".into(),
                projection_version: 1,
                analyzer_version: "analyzer".into(),
                model_version: "model".into(),
                rules_version: "rules".into(),
                locale: Locale::Gb,
            },
            units,
        )
        .unwrap()
    }

    fn output(job: &EstateScanJob, label: &[usize], matching: &[usize]) -> EstateWorkerOutput {
        EstateWorkerOutput {
            revision: job.revision.clone(),
            results: serde_json::Value::Array(job.units.iter().enumerate().map(|(i, unit)| json!({
                "unit_sha256": hash(unit.value.as_bytes()), "label": label.contains(&i),
                "findings": if matching.contains(&i) { json!([{"entity":"email","start":0,"end":1}]) } else { json!([]) }
            })).collect()),
        }
    }

    #[test]
    fn estate_scan_batches_large_inputs_without_losing_units() {
        let job = fixture_job(
            (0..100_001)
                .map(|i| unit(&i.to_string(), &"x".repeat(90)))
                .collect(),
        );
        job.validate().unwrap();
        let mut count = 0;
        for batch in job.batches() {
            assert!(batch.units.len() <= BATCH_UNITS);
            assert!(batch.units.iter().map(|u| u.value.len()).sum::<usize>() <= BATCH_BYTES);
            assert_eq!(batch.units[0].location, count.to_string());
            count += batch.units.len();
        }
        assert_eq!(count, job.units.len());
    }

    #[test]
    fn estate_scan_checks_normalization_offsets_and_partial_output() {
        let job = fixture_job(vec![unit("mail/body", "e\u{301}🌿\r\nship")]);
        assert_eq!(job.units[0].value, "é🌿\nship");
        let mut reply = output(&job, &[], &[0]);
        reply.results[0]["findings"][0]["end"] = json!(2);
        let result = job.checked_result(reply, 0).unwrap();
        let finding = &result.findings[0];
        assert_eq!((finding.start, finding.end), (0, 6));
        assert_eq!(finding.value_sha256, hash("é🌿".as_bytes()));
        let mut reply = output(&job, &[], &[0]);
        reply.results[0]["findings"][0]["end"] = json!(10);
        assert!(job.checked_result(reply, 0).is_err());
        let mut reply = output(&job, &[], &[]);
        reply.results = json!([]);
        assert!(job.checked_result(reply, 0).is_err());
        let mut reply = output(&job, &[], &[]);
        reply.results[0]["unit_sha256"] = json!("invalid");
        assert!(job.checked_result(reply, 0).is_err());
    }

    #[test]
    fn estate_scan_flags_entire_columns_by_header_or_strict_nonempty_majority() {
        let job = fixture_job(vec![
            unit("csv/row/1/cell/1", "Name"),
            unit("csv/row/2/cell/1", "J"),
            unit("csv/row/3/cell/1", ""),
            unit("csv/row/1/cell/2", "Value"),
            unit("csv/row/2/cell/2", "match"),
            unit("csv/row/3/cell/2", "clean"),
            unit("csv/row/4/cell/2", "  "),
            unit("xl/worksheets/sheet1.xml/cell/A1", "Value"),
            unit("xl/worksheets/sheet1.xml/cell/A2", "match"),
            unit("xl/worksheets/sheet1.xml/cell/A3", "match"),
            unit("xl/worksheets/sheet1.xml/cell/A4", "clean"),
            unit("xl/worksheets/sheet2.xml/cell/A2", "different sheet"),
            unit("xl/worksheets/sheet2.xml/cell/B1", "recognized header"),
            unit("xl/worksheets/sheet2.xml/cell/B2", "clean"),
        ]);
        let result = job
            .checked_result(output(&job, &[0], &[4, 8, 9, 12]), 0)
            .unwrap();
        let flagged: BTreeSet<_> = result
            .findings
            .iter()
            .filter(|finding| finding.entity == Entity::PersonalColumn)
            .map(|finding| finding.location.as_str())
            .collect();
        let want: BTreeSet<_> = [0, 1, 2, 7, 8, 9, 10, 12, 13]
            .into_iter()
            .map(|index| job.units[index].location.as_str())
            .collect();
        assert_eq!(flagged, want);
    }

    fn shifted_table_workbook(header_row_count: u8) -> Vec<u8> {
        use std::io::Cursor;
        use zip::{write::SimpleFileOptions, ZipWriter};
        let table = format!(
            r#"<table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="1" name="FixtureTable" displayName="FixtureTable" ref="A5:B8" headerRowCount="{header_row_count}"><tableColumns count="2"><tableColumn id="1" name="Email"/><tableColumn id="2" name="Code"/></tableColumns></table>"#
        );
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (path, xml) in [
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="wb" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Fixture" sheetId="1" r:id="sheet"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="sheet" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData>
                <row r="1" hidden="1"><c r="A1" t="str"><v>hidden@example.com</v></c></row>
                <row r="4" hidden="1"><c r="A4" t="str"><v>caption</v></c></row>
                <row r="5"><c r="A5" t="str"><v>Email</v></c><c r="B5" t="str"><v>Code</v></c></row>
                <row r="6"><c r="A6" t="str"><v>x</v></c><c r="B6" t="str"><v>+44 121 234 5678</v></c></row>
                <row r="7"><c r="A7" t="str"><v>y</v></c><c r="B7" t="str"><v>+31 6 12345678</v></c></row>
                <row r="8"><c r="B8" t="str"><v>z</v></c></row>
                <row r="10"><c r="B10" t="str"><v>Zone</v></c></row>
                <row r="11"><c r="B11" t="str"><v>a</v></c></row>
                <row r="12"><c r="B12" t="str"><v>b</v></c></row>
                <row r="13"><c r="B13" t="str"><v>c</v></c></row>
                <row r="14"><c r="B14" t="str"><v>d</v></c></row>
            </sheetData><tableParts count="2"><tablePart r:id="table"/><tablePart r:id="other"/></tableParts></worksheet>"#,
            ),
            (
                "xl/worksheets/_rels/sheet1.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="table" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table1.xml"/><Relationship Id="other" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table2.xml"/></Relationships>"#,
            ),
            ("xl/tables/table1.xml", table.as_str()),
            (
                "xl/tables/table2.xml",
                r#"<table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="2" name="OtherTable" displayName="OtherTable" ref="B10:B14"><tableColumns count="1"><tableColumn id="1" name="Zone"/></tableColumns></table>"#,
            ),
        ] {
            zip.start_file(path, SimpleFileOptions::default()).unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn estate_scan_flags_shifted_xlsx_header_and_keeps_table_majorities_separate() {
        use crate::estate_inventory::{document_projection, Status};
        let workbook = shifted_table_workbook(1);
        let projection = document_projection("xlsx", &workbook, None);
        assert_eq!(projection.status, Status::Extracted);
        assert_eq!(projection.table_columns.len(), 3);
        let revision = fixture_job(Vec::new()).revision;
        let job = EstateScanJob::from_projection(PathBuf::new(), revision, projection).unwrap();
        let email = job
            .units
            .iter()
            .position(|unit| unit.value == "Email")
            .unwrap();
        let phones = job
            .units
            .iter()
            .enumerate()
            .filter_map(|(index, unit)| unit.value.starts_with('+').then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(phones.len(), 2);
        let result = job
            .checked_result(output(&job, &[email], &phones), 0)
            .unwrap();
        assert_eq!(
            result
                .findings
                .iter()
                .filter(|finding| finding.entity == Entity::PersonalColumn)
                .map(|finding| finding.location.as_str())
                .collect::<Vec<_>>(),
            [
                "xl/worksheets/sheet1.xml/cell/A5",
                "xl/worksheets/sheet1.xml/cell/A6",
                "xl/worksheets/sheet1.xml/cell/A7",
                "xl/worksheets/sheet1.xml/cell/B5",
                "xl/worksheets/sheet1.xml/cell/B6",
                "xl/worksheets/sheet1.xml/cell/B7",
                "xl/worksheets/sheet1.xml/cell/B8",
            ]
        );
        let unproven = document_projection("xlsx", &shifted_table_workbook(0), None);
        assert_ne!(unproven.status, Status::Extracted);
        assert!(unproven.units.is_empty());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires a hash-locked packed scanner and built parser worker"]
    fn estate_scan_real_worker_canaries() {
        let runtime = PathBuf::from(std::env::var_os("VZ_ESTATE_RUNTIME").unwrap());
        let worker = PathBuf::from(std::env::var_os("VZ_ESTATE_WORKER").unwrap());
        let workbook = shifted_table_workbook(1);
        for (format, bytes) in [
            (
                "csv",
                b"Phone\n+44 121 234 5678\n+31 6 12345678\n".as_slice(),
            ),
            ("xlsx", workbook.as_slice()),
        ] {
            let mut extraction = crate::estate_inventory::document_projection(format, bytes, None);
            assert_eq!(
                extraction.status,
                crate::estate_inventory::Status::Extracted
            );
            let units = &mut extraction.units;
            let source_locations: Vec<_> = units
                .iter()
                .filter(|unit| unit.value.starts_with('+'))
                .map(|unit| unit.location.clone())
                .collect();
            assert_eq!(source_locations.len(), 2);
            let delivered = units
                .iter()
                .filter(|unit| unit.value.starts_with('+'))
                .enumerate()
                .map(|(index, source)| {
                    unit(&format!("readback/{index}"), &format!("'{}", source.value))
                })
                .collect::<Vec<_>>();
            units.extend(delivered);
            units.extend([
                unit("mail/header/from/1", "Fixture <fixture@example.com>"),
                unit("ocr/page/2", "Second page: raster-fixture@example.net"),
                unit("fixture/nir-invalid", "NIR: 184021912345600"),
                unit("fixture/bsn-invalid", "BSN: 123456783"),
            ]);
            let job = EstateScanJob::from_projection(
                runtime.clone(),
                revision(&runtime, 1, "canary".into(), Locale::Fr).unwrap(),
                extraction,
            )
            .unwrap();
            let result = worker::run_estate_scan(&worker, job, || Ok(())).unwrap();
            assert!(result.peak_rss_bytes > 0);
            if format == "xlsx" {
                for cell in ["A5", "A6", "A7"] {
                    let location = format!("xl/worksheets/sheet1.xml/cell/{cell}");
                    assert!(result.findings.iter().any(|hit| {
                        hit.location == location && hit.entity == Entity::PersonalColumn
                    }));
                }
            }
            for (index, location) in source_locations.iter().enumerate() {
                let phone = |location: &str, start| {
                    result.findings.iter().find(|hit| {
                        hit.entity == Entity::Phone
                            && hit.location == location
                            && hit.start == start
                    })
                };
                let before = phone(location, 0).expect("phone before CSV prefix");
                let after = phone(&format!("readback/{index}"), 1).expect("phone after CSV prefix");
                assert_eq!(before.value_sha256, after.value_sha256);
            }
            assert!(result
                .findings
                .iter()
                .any(|hit| hit.location == "ocr/page/2" && hit.entity == Entity::Email));
            assert!(result
                .findings
                .iter()
                .any(|hit| hit.location == "mail/header/from/1" && hit.entity == Entity::Email));
            assert!(!result
                .findings
                .iter()
                .any(|hit| hit.value_sha256 == hash(b"hidden@example.com")));
            assert_eq!(
                result
                    .findings
                    .iter()
                    .filter(|hit| hit.entity == Entity::LabelledCandidate)
                    .count(),
                2
            );
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires a hash-locked packed scanner and a frozen private held-out manifest"]
    fn estate_scan_heldout_comparison() {
        use std::{io::BufWriter, time::Instant};

        #[derive(Deserialize)]
        struct Example {
            text: String,
            short: bool,
            entity: Option<Entity>,
            start: usize,
            end: usize,
        }
        let manifest = std::env::var("VZ_ESTATE_HELDOUT").unwrap();
        let runtime = PathBuf::from(std::env::var_os("VZ_ESTATE_RUNTIME").unwrap());
        let report = std::env::var("VZ_ESTATE_METRICS").unwrap();
        let worker = PathBuf::from(std::env::var_os("VZ_ESTATE_WORKER").unwrap());
        let corpus: BTreeMap<Locale, Vec<Example>> =
            serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
        let mut report = BufWriter::new(std::fs::File::create(report).unwrap());
        for (locale, examples) in corpus {
            for (batch, examples) in examples.chunks(63).enumerate() {
                let started = Instant::now();
                let units = examples
                    .iter()
                    .enumerate()
                    .map(|(index, example)| unit(&format!("fixture/{index}"), &example.text))
                    .collect();
                let result = worker::run_estate_scan(
                    &worker,
                    EstateScanJob::new(
                        runtime.clone(),
                        revision(&runtime, 1, "heldout".into(), locale).unwrap(),
                        units,
                    )
                    .unwrap(),
                    || Ok(()),
                )
                .unwrap();
                let elapsed_ms = started.elapsed().as_millis();
                let mut expected = Vec::new();
                let mut hits = Vec::new();
                for (index, example) in examples.iter().enumerate() {
                    let location = format!("fixture/{index}");
                    let mut found = false;
                    for finding in result
                        .findings
                        .iter()
                        .filter(|hit| hit.location == location)
                    {
                        let tp = !found
                            && example.entity == Some(finding.entity)
                            && finding.start <= example.start
                            && finding.end >= example.end;
                        found |= tp;
                        hits.push(json!({"entity":finding.entity,"tp":tp,"short":example.short}));
                    }
                    if let Some(entity) = example.entity {
                        expected.push(json!({"entity":entity,"found":found,"short":example.short}));
                    }
                }
                writeln!(
                    report,
                    "{}",
                    json!({"locale":locale,"batch":batch,"expected":expected,
                    "hits":hits,"peak_rss_bytes":result.peak_rss_bytes,"elapsed_ms":elapsed_ms})
                )
                .unwrap();
                report.flush().unwrap();
            }
        }
    }
}

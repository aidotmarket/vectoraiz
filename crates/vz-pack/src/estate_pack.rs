//! Estate review commitments and the closed, decoded raw ZIP profile.
use crate::{
    estate_csv,
    review::{Sha256, StagedArtifact},
    sanitize::{EstateCsvTransform, EstateSurface},
};
use anyhow::{ensure, Context, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    path::Path,
};
use uuid::Uuid;
use vz_core::{estate_inventory::Unit, estate_scan};
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

pub const ZIP_NAME: &str = "estate.zip";
const CARD_NAME: &str = "data-card.json";
const INDEX_NAME: &str = "member-index.json";
pub(crate) const MAX_ITEMS: usize = 10_000;
pub(crate) const MAX_SAMPLE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_DERIVED_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstateSelection {
    pub item_ids: BTreeSet<i64>,
    #[serde(default)]
    pub destination_scope: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardEdits {
    pub description: String,
    pub source_description: String,
    pub date_from: Option<NaiveDate>,
    pub date_until: Option<NaiveDate>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum SampleChoice {
    #[default]
    None,
    Standalone {
        item_id: i64,
        /// One-based table position in a selected XLSX item.
        table: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum SampleCommitment {
    None,
    Standalone { name: SampleName, size: u64, sha256: Sha256 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SampleName {
    #[serde(rename = "sample.txt")]
    Text,
    #[serde(rename = "sample.csv")]
    Csv,
}
impl SampleName {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Text => "sample.txt",
            Self::Csv => "sample.csv",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityRole { Administrator, Liquidator, Trustee, Broker }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityStamp {
    pub revision: Sha256,
    pub role: AuthorityRole,
    pub authority_statement: String,
    pub authority_document_sha256: Sha256,
}

impl AuthorityStamp {
    pub(crate) fn fixture() -> Result<Self> {
        let statement = "Fixture mandate for local estate review.";
        Ok(Self {
            role: AuthorityRole::Administrator,
            authority_statement: statement.into(),
            revision: hash(b"estate-c3-fixture-authority-v1")?,
            authority_document_sha256: hash(statement.as_bytes())?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceFormat { Txt, Md, Markdown, Html, Htm, Docx, Pptx, Xlsx, Csv, Eml, Mbox, Pdf, Png, Jpg, Jpeg, Tif, Tiff }

impl SourceFormat {
    pub(crate) fn parse(format: &str) -> Result<Self> {
        Ok(serde_json::from_value(serde_json::Value::String(format.into()))?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory { Person, Email, Phone, NationalId, Iban, Address }

impl FindingCategory {
    pub(crate) fn from_entity(entity: estate_scan::Entity) -> Option<Self> {
        use estate_scan::Entity;
        Some(match entity {
            Entity::Person => FindingCategory::Person,
            Entity::Email => FindingCategory::Email,
            Entity::Phone => FindingCategory::Phone,
            Entity::NationalId | Entity::LabelledCandidate => FindingCategory::NationalId,
            Entity::Iban => FindingCategory::Iban,
            Entity::Address => FindingCategory::Address,
            // C2's whole-column marker is not a C6 public entity category.
            Entity::PersonalColumn => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanOutcome { NoFindings, FindingsReviewed }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataCard {
    pub version: u8,
    pub description: String,
    pub source_description: String,
    pub document_count: u64,
    pub table_count: u64,
    pub derived_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_from: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_until: Option<NaiveDate>,
    pub formats: BTreeSet<SourceFormat>,
    pub scan_outcome: ScanOutcome,
    pub finding_categories: BTreeSet<FindingCategory>,
    pub findings: u64,
    pub redactions: u64,
    pub exclusions: u64,
    pub retentions: u64,
    pub csv_transform_rule: String,
    pub csv_transform_count: u64,
    pub role: AuthorityRole,
    pub authority_statement: String,
    pub authority_document_sha256: Sha256,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberKind { Document, Message, Table }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexEntry {
    pub name: String,
    pub kind: MemberKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_date: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberIndex {
    pub version: u8,
    pub members: Vec<IndexEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstateProfile {
    pub inventory_generation: Uuid,
    pub scan_run: Uuid,
    pub projection_version: u32,
    pub authority_revision: Sha256,
    pub selection_sha256: Sha256,
    pub local_manifest_sha256: Sha256,
    pub zip: StagedArtifact,
    pub card: DataCard,
    pub sample: SampleCommitment,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberLedger {
    pub item_id: i64,
    pub source_path: std::path::PathBuf,
    pub entry: IndexEntry,
    pub size: u64,
    pub sha256: Sha256,
    pub transforms: BTreeMap<String, EstateCsvTransform>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EstateLedger {
    pub pack_id: Uuid,
    pub members: Vec<MemberLedger>,
    pub sample: Option<MemberLedger>,
    pub sample_transform_count: u64,
}

pub(crate) fn hash(bytes: &[u8]) -> Result<Sha256> {
    estate_scan::hash(bytes).try_into().map_err(anyhow::Error::msg)
}

pub(crate) fn check_text(value: &str) -> Result<()> {
    ensure!(
        !value.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n')),
        "Estate text contains unsupported control characters"
    );
    Ok(())
}

pub(crate) fn table_bytes(
    generation: Uuid,
    rows: &[Vec<String>],
) -> Result<(Vec<u8>, BTreeMap<String, EstateCsvTransform>, u64)> {
    let mut transforms = BTreeMap::new();
    let mut count = 0;
    let mut delivered = Vec::with_capacity(rows.len());
    for (row, cells) in rows.iter().enumerate() {
        let mut values = Vec::with_capacity(cells.len());
        for (col, value) in cells.iter().enumerate() {
            check_text(value)?;
            let unit = Unit { location: cell_location(row, col), value: value.clone() };
            let (record, value) = EstateCsvTransform::record(generation, &unit);
            count += u64::from(value != unit.value);
            values.push(value);
            transforms.insert(unit.location, record);
        }
        delivered.push(values);
    }
    Ok((estate_csv::encode(&delivered)?, transforms, count))
}

fn cell_location(row: usize, column: usize) -> String {
    format!("csv/row/{}/cell/{}", row + 1, column + 1)
}

pub(crate) fn decoded_units(bytes: &[u8], kind: MemberKind) -> Result<Vec<Unit>> {
    if kind == MemberKind::Table {
        return Ok(estate_csv::decode(bytes)?
            .into_iter()
            .enumerate()
            .flat_map(|(r, row)| row.into_iter().enumerate().map(move |(c, value)| Unit {
                location: cell_location(r,c), value,
            })).collect());
    }
    let value = std::str::from_utf8(bytes)?;
    check_text(value)?;
    Ok(vec![Unit { location: "text".into(), value: value.to_owned() }])
}

pub(crate) fn artifact(path: &Path, name: &str, check: &dyn Fn() -> Result<()>) -> Result<StagedArtifact> {
    let (size, sha256) = crate::hash_reader(File::open(path)?, check)?;
    ensure!(size > 0, "Empty estate artifact");
    Ok(StagedArtifact { artifact: name.into(), size, sha256: sha256.try_into().map_err(anyhow::Error::msg)? })
}

pub(crate) fn write_zip(
    target: File,
    work: &Path,
    card: &DataCard,
    index: &MemberIndex,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let mut writer = ZipWriter::new(target);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, value) in [(CARD_NAME, serde_json::to_value(card)?), (INDEX_NAME, serde_json::to_value(index)?)] {
        writer.start_file(name, options)?;
        writer.write_all(&serde_json::to_vec(&value)?)?;
    }
    for member in &index.members {
        check()?;
        writer.start_file(&member.name, options)?;
        let mut source = File::open(work.join(&member.name))?;
        let mut buf = [0; 65536];
        loop {
            check()?;
            let got = source.read(&mut buf)?;
            if got == 0 { break; }
            writer.write_all(&buf[..got])?;
        }
    }
    writer.finish()?.sync_all()?;
    Ok(())
}

pub(crate) fn verify_zip(
    path: &Path,
    card: &DataCard,
    ledger: &EstateLedger,
    generation: Uuid,
    check: &dyn Fn() -> Result<()>,
    mut inspect: impl FnMut(&MemberLedger, Vec<Unit>, EstateSurface) -> Result<()>,
) -> Result<()> {
    let index = MemberIndex { version: 1, members: ledger.members.iter().map(|member| member.entry.clone()).collect() };
    let messages: BTreeSet<_> = index.members.iter().filter(|entry| entry.kind == MemberKind::Message).map(|entry| entry.name.as_str()).collect();
    let mut expected = BTreeMap::new();
    for (i, member) in ledger.members.iter().enumerate() {
        let entry = &member.entry;
        ensure!(
            entry.name == member_name(i, entry.kind)
                && entry.parent_message.as_deref().is_none_or(|name| name != entry.name && messages.contains(name))
                && expected.insert(entry.name.as_str(), member).is_none(),
            "Invalid neutral member or parent link"
        );
    }
    let mut archive = ZipArchive::new(File::open(path)?)?;
    ensure!(archive.len() == expected.len() + 2 && archive.offset() == 0, "Unexpected estate ZIP membership");
    let mut json = BTreeMap::from([(CARD_NAME, serde_json::to_value(card)?), (INDEX_NAME, serde_json::to_value(index)?)]);
    for i in 0..archive.len() {
        check()?;
        let entry = archive.by_index(i)?;
        ensure!(entry.is_file() && !entry.is_symlink() && entry.enclosed_name().is_some(), "Unsafe estate ZIP member");
        let name = std::str::from_utf8(entry.name_raw())?;
        if let Some(value) = json.remove(name) {
            let limit = serde_json::to_vec(&value)?.len() as u64;
            ensure!(entry.size() == limit, "Estate ZIP JSON length mismatch");
            let mut bytes = Vec::new();
            entry.take(limit + 1).read_to_end(&mut bytes)?;
            ensure!(serde_json::to_vec(&value)? == bytes, "Estate ZIP JSON mismatch");
        } else {
            let member = expected.remove(name).context("Unexpected or duplicate ZIP member")?;
            ensure!(entry.size() == member.size && member.size <= MAX_DERIVED_BYTES, "Estate ZIP member size mismatch");
            let mut bytes = Vec::new();
            entry.take(member.size + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 == member.size && hash(&bytes)? == member.sha256, "Estate ZIP member digest mismatch");
            inspect_member(member, &bytes, generation, EstateSurface::DerivedPackage, &mut inspect)?;
        }
    }
    ensure!(json.is_empty() && expected.is_empty(), "Missing estate ZIP member");
    Ok(())
}

pub(crate) fn inspect_member(
    member: &MemberLedger,
    bytes: &[u8],
    generation: Uuid,
    surface: EstateSurface,
    inspect: &mut impl FnMut(&MemberLedger, Vec<Unit>, EstateSurface) -> Result<()>,
) -> Result<()> {
    let units = decoded_units(bytes, member.entry.kind)?;
    if member.entry.kind == MemberKind::Table {
        ensure!(units.len() == member.transforms.len(), "CSV transform ledger mismatch");
        for unit in &units {
            member.transforms.get(&unit.location).context("Missing CSV transform")?
                .verify(generation, &unit.location, &unit.value)?;
        }
    }
    inspect(member, units, surface)
}

pub(crate) fn member_name(position: usize, kind: MemberKind) -> String {
    if kind == MemberKind::Table {
        format!("member-{:06}.csv", position + 1)
    } else {
        format!("member-{:06}.txt", position + 1)
    }
}

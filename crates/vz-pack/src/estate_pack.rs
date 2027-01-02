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
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
use uuid::Uuid;
use vz_core::{estate_inventory::Unit, estate_scan};
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

pub const ZIP_NAME: &str = "estate.zip";
const CARD_NAME: &str = "data-card.json";
const INDEX_NAME: &str = "member-index.json";

#[derive(Debug)]
pub(crate) struct EstateItemReviewError(pub i64);

impl std::fmt::Display for EstateItemReviewError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Could not verify selected inventory item {}. Review its scan and release decisions.",
            self.0
        )
    }
}

impl std::error::Error for EstateItemReviewError {}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstateSelection {
    pub item_ids: BTreeSet<i64>,
    #[serde(default)]
    pub destination_scope: Option<String>,
    #[serde(default)]
    pub identity_terms: Vec<String>,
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
    Standalone {
        name: SampleName,
        size: u64,
        sha256: Sha256,
    },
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
pub enum AuthorityRole {
    Administrator,
    Liquidator,
    Trustee,
    Broker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityStamp {
    pub revision: Sha256,
    pub role: AuthorityRole,
    pub authority_statement: String,
    pub authority_document_sha256: Sha256,
}

#[cfg(test)]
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
pub enum SourceFormat {
    Txt,
    Md,
    Markdown,
    Html,
    Htm,
    Docx,
    Pptx,
    Xlsx,
    Csv,
    Eml,
    Mbox,
    Pdf,
    Png,
    Jpg,
    Jpeg,
    Tif,
    Tiff,
}

impl SourceFormat {
    pub(crate) fn parse(format: &str) -> Result<Self> {
        Ok(serde_json::from_value(serde_json::Value::String(
            format.into(),
        ))?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    Person,
    Email,
    Phone,
    NationalId,
    Iban,
    Address,
}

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
pub enum ScanOutcome {
    NoFindings,
    FindingsReviewed,
}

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
pub enum MemberKind {
    Document,
    Message,
    Table,
}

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
pub struct ZipCommitment {
    pub name: String,
    pub size: u64,
    pub sha256: Sha256,
}

impl From<StagedArtifact> for ZipCommitment {
    fn from(file: StagedArtifact) -> Self {
        Self {
            name: file.artifact,
            size: file.size,
            sha256: file.sha256,
        }
    }
}

impl ZipCommitment {
    pub(crate) fn staged(&self) -> StagedArtifact {
        StagedArtifact {
            artifact: self.name.clone(),
            size: self.size,
            sha256: self.sha256.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstateProfile {
    pub inventory_generation: Uuid,
    pub scan_run: Uuid,
    pub projection_version: u32,
    pub authority_revision: Sha256,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_validity: Option<crate::estate_authority::EstateAuthorityValidity>,
    pub selection_sha256: Sha256,
    pub local_manifest_sha256: Sha256,
    pub zip: ZipCommitment,
    pub card: DataCard,
    pub sample: SampleCommitment,
}

impl EstateProfile {
    pub(crate) fn check_artifacts(&self, frozen: &[StagedArtifact]) -> Result<()> {
        let zip = self.zip.staged();
        let same = match &self.sample {
            SampleCommitment::None => frozen == [zip],
            SampleCommitment::Standalone { name, size, sha256 } => {
                frozen
                    == [
                        zip,
                        StagedArtifact {
                            artifact: name.as_str().into(),
                            size: *size,
                            sha256: sha256.clone(),
                        },
                    ]
            }
        };
        ensure!(
            self.zip.name == ZIP_NAME && same,
            "Frozen payload differs from the decoded review commitment"
        );
        Ok(())
    }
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
    pub text_lengths: Vec<usize>,
    // Preserve the digest of ledgers written before table ranges were recorded.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub column_headers: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub table_columns: BTreeMap<String, u32>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EstateLedger {
    pub pack_id: Uuid,
    pub members: Vec<MemberLedger>,
    pub sample: Option<MemberLedger>,
    pub sample_transform_count: u64,
    pub identity_terms: Vec<String>,
}

impl EstateLedger {
    pub(crate) fn index(&self) -> MemberIndex {
        MemberIndex {
            version: 1,
            members: self
                .members
                .iter()
                .map(|member| member.entry.clone())
                .collect(),
        }
    }
}

pub(crate) fn hash(bytes: &[u8]) -> Result<Sha256> {
    estate_scan::hash(bytes)
        .try_into()
        .map_err(anyhow::Error::msg)
}

pub(crate) fn check_text(value: &str) -> Result<()> {
    ensure!(
        !value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n')),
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
            ensure!(!value.contains('\0'), "Estate CSV contains NUL");
            let unit = Unit {
                location: cell_location(row, col),
                value: value.clone(),
            };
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

fn decoded_units(bytes: &[u8], member: &MemberLedger) -> Result<Vec<Unit>> {
    if member.entry.kind == MemberKind::Table {
        ensure!(
            member.text_lengths.is_empty(),
            "CSV member has text offsets"
        );
        return Ok(estate_csv::decode(bytes)?
            .into_iter()
            .enumerate()
            .flat_map(|(r, row)| {
                row.into_iter().enumerate().map(move |(c, value)| Unit {
                    location: cell_location(r, c),
                    value,
                })
            })
            .collect());
    }
    let value = std::str::from_utf8(bytes)?;
    check_text(value)?;
    ensure!(
        !member.text_lengths.is_empty() && member.transforms.is_empty(),
        "Text member has no exact projection layout"
    );
    let mut offset = 0usize;
    let mut units = Vec::new();
    for (index, &len) in member.text_lengths.iter().enumerate() {
        if index != 0 {
            ensure!(
                bytes.get(offset) == Some(&b'\n'),
                "Missing TXT unit delimiter"
            );
            offset += 1;
        }
        let end = offset
            .checked_add(len)
            .context("TXT unit length overflow")?;
        units.push(Unit {
            location: text_location(index),
            value: value
                .get(offset..end)
                .context("Invalid TXT unit span")?
                .to_owned(),
        });
        offset = end;
    }
    ensure!(offset == bytes.len(), "Unexpected TXT readback bytes");
    Ok(units)
}

pub(crate) fn artifact(
    reader: impl Read,
    name: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<StagedArtifact> {
    let (size, sha256) = crate::hash_reader(reader, check)?;
    ensure!(size > 0, "Empty estate artifact");
    Ok(StagedArtifact {
        artifact: name.into(),
        size,
        sha256: sha256.try_into().map_err(anyhow::Error::msg)?,
    })
}

pub(crate) fn stage_zip(
    snapshot: &mut File,
    path: &Path,
    check: &dyn Fn() -> Result<()>,
) -> Result<StagedArtifact> {
    snapshot.rewind()?;
    let commitment = artifact(&mut *snapshot, ZIP_NAME, check)?;
    snapshot.rewind()?;
    vz_core::private_fs::require_space(
        path.parent().context("Missing estate output parent")?,
        commitment.size,
    )?;
    let mut output = crate::review_store::private_file(path)?;
    let mut buffer = [0; 65536];
    loop {
        check()?;
        let count = snapshot.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
    }
    output.sync_all()?;
    Ok(commitment)
}

pub(crate) fn write_zip(
    target: File,
    work: &Path,
    card: &DataCard,
    index: &MemberIndex,
    check: &dyn Fn() -> Result<()>,
) -> Result<File> {
    let mut writer = ZipWriter::new(target);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, value) in [
        (CARD_NAME, serde_json::to_value(card)?),
        (INDEX_NAME, serde_json::to_value(index)?),
    ] {
        let bytes = serde_json::to_vec(&value)?;
        writer.start_file(
            name,
            options.large_file(bytes.len() as u64 >= u32::MAX as u64),
        )?;
        writer.write_all(&bytes)?;
    }
    for member in &index.members {
        check()?;
        let mut source = File::open(work.join(&member.name))?;
        let size = source.metadata()?.len();
        writer.start_file(&member.name, options.large_file(size >= u32::MAX as u64))?;
        let mut buf = [0; 65536];
        loop {
            check()?;
            let got = source.read(&mut buf)?;
            if got == 0 {
                break;
            }
            writer.write_all(&buf[..got])?;
        }
    }
    let file = writer.finish()?;
    file.sync_all()?;
    Ok(file)
}

pub(crate) fn verify_zip(
    snapshot: &File,
    card: &DataCard,
    ledger: &EstateLedger,
    generation: Uuid,
    check: &dyn Fn() -> Result<()>,
    mut inspect: impl FnMut(&MemberLedger, Vec<Unit>, EstateSurface) -> Result<()>,
) -> Result<()> {
    let table_count = ledger
        .members
        .iter()
        .filter(|member| member.entry.kind == MemberKind::Table)
        .count() as u64;
    ensure!(
        card.version == 1
            && card.csv_transform_rule == estate_csv::RULE
            && card.table_count == table_count
            && card.document_count == ledger.members.len() as u64 - table_count
            && card.derived_bytes == ledger.members.iter().map(|member| member.size).sum::<u64>(),
        "Estate data card differs from the reviewed member ledger"
    );
    let index = ledger.index();
    let mut messages = BTreeSet::new();
    let mut expected = BTreeMap::new();
    for (i, member) in ledger.members.iter().enumerate() {
        let entry = &member.entry;
        ensure!(
            entry.name == member_name(i, entry.kind)
                && entry
                    .parent_message
                    .as_deref()
                    .is_none_or(|name| name != entry.name && messages.contains(name))
                && expected.insert(entry.name.as_str(), member).is_none(),
            "Invalid neutral member or parent link"
        );
        if entry.kind == MemberKind::Message {
            messages.insert(entry.name.as_str());
        }
    }
    let mut layout = snapshot.try_clone()?;
    let mut archive = ZipArchive::new(snapshot.try_clone()?)?;
    let count = expected.len() + 2;
    ensure!(
        archive.len() == count
            && archive.offset() == 0
            && archive.comment().is_empty()
            && archive
                .zip64_comment()
                .is_none_or(|comment| comment.is_empty()),
        "Unexpected estate ZIP membership"
    );
    let directory_end =
        verify_directory_end(&mut layout, archive.central_directory_start(), count)?;
    let mut next_local = 0;
    let mut next_central = archive.central_directory_start();
    let mut json = BTreeMap::from([
        (CARD_NAME, serde_json::to_value(card)?),
        (INDEX_NAME, serde_json::to_value(index)?),
    ]);
    for i in 0..archive.len() {
        check()?;
        let entry = archive.by_index(i)?;
        ensure!(
            entry.is_file() && !entry.is_symlink() && entry.enclosed_name().is_some(),
            "Unsafe estate ZIP member"
        );
        let name = std::str::from_utf8(entry.name_raw())?;
        ensure!(
            entry.header_start() == next_local && entry.central_header_start() == next_central,
            "ZIP contains a hidden, duplicate or reordered entry"
        );
        let data_start = entry.data_start();
        let compressed_size = entry.compressed_size();
        let size = entry.size();
        let name = name.to_owned();
        if let Some(value) = json.remove(name.as_str()) {
            let limit = serde_json::to_vec(&value)?.len() as u64;
            ensure!(entry.size() == limit, "Estate ZIP JSON length mismatch");
            let mut bytes = Vec::new();
            entry.take(limit + 1).read_to_end(&mut bytes)?;
            ensure!(
                serde_json::to_vec(&value)? == bytes,
                "Estate ZIP JSON mismatch"
            );
        } else {
            let member = expected
                .remove(name.as_str())
                .context("Unexpected or duplicate ZIP member")?;
            (|| -> Result<()> {
                ensure!(
                    entry.size() == member.size,
                    "Estate ZIP member size mismatch"
                );
                let mut bytes = Vec::new();
                entry.take(member.size + 1).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 == member.size && hash(&bytes)? == member.sha256,
                    "Estate ZIP member digest mismatch"
                );
                inspect_member(
                    member,
                    &bytes,
                    generation,
                    EstateSurface::DerivedPackage,
                    &mut inspect,
                )
            })()
            .with_context(|| EstateItemReviewError(member.item_id))?;
        }
        // Read the physical header after consuming the decoded entry. The
        // cloned handles share a cursor, and by_index seeks to the next entry.
        // ZIP's decoded index coalesces duplicate central names. Check the
        // physical header layout and the name in both copies as well.
        layout.seek(SeekFrom::Start(next_local))?;
        let mut header = [0; 30];
        layout.read_exact(&mut header)?;
        let name_len = usize::from(u16::from_le_bytes([header[26], header[27]]));
        let extra = usize::from(u16::from_le_bytes([header[28], header[29]]));
        let large = size >= u32::MAX as u64 || compressed_size >= u32::MAX as u64;
        let offset64 = next_local >= u32::MAX as u64;
        let expected_extra = if large || offset64 {
            4 + 16 * usize::from(large) + 8 * usize::from(offset64)
        } else {
            0
        };
        ensure!(
            header[..4] == *b"PK\x03\x04"
                && name_len == name.len()
                && extra == expected_extra
                && data_start == next_local + 30 + name_len as u64 + extra as u64,
            "Unexpected local ZIP header"
        );
        let mut local_name = vec![0; name_len];
        layout.read_exact(&mut local_name)?;
        ensure!(
            local_name == name.as_bytes(),
            "Local ZIP member name mismatch"
        );
        if extra != 0 {
            let mut field = vec![0; extra];
            layout.read_exact(&mut field)?;
            ensure!(
                field[..2] == [1, 0] && field[2..4] == ((extra - 4) as u16).to_le_bytes(),
                "Unexpected ZIP64 extra data"
            );
        }
        next_local = data_start
            .checked_add(compressed_size)
            .context("ZIP size overflow")?;
        next_central += 46 + name_len as u64 + extra as u64;
    }
    ensure!(
        json.is_empty()
            && expected.is_empty()
            && next_local == archive.central_directory_start()
            && next_central == directory_end,
        "Missing member or unexpected ZIP bytes"
    );
    Ok(())
}

fn verify_directory_end(file: &mut File, directory: u64, count: usize) -> Result<u64> {
    // Match the exact single-disk footer emitted by ZipWriter, including
    // the locator and extended counts when the directory requires ZIP64.
    let end = file.seek(SeekFrom::End(-22))?;
    let mut bytes = [0; 22];
    file.read_exact(&mut bytes)?;
    let short = |at| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
    let long = |at| u64::from(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()));
    let count32 = count.min(u16::MAX as usize) as u16;
    ensure!(
        bytes[..4] == *b"PK\x05\x06"
            && short(4) == 0
            && short(6) == 0
            && short(8) == count32
            && short(10) == count32
            && long(16) == directory.min(u32::MAX as u64)
            && short(20) == 0,
        "Invalid estate ZIP directory or duplicate entry"
    );
    if count <= u16::MAX as usize
        && directory <= u32::MAX as u64
        && directory.checked_add(long(12)) == Some(end)
    {
        return Ok(end);
    }
    let extended = end.checked_sub(76).context("Missing ZIP64 directory")?;
    file.seek(SeekFrom::Start(extended))?;
    let mut footer = [0; 76];
    file.read_exact(&mut footer)?;
    let word = |at| u64::from_le_bytes(footer[at..at + 8].try_into().unwrap());
    ensure!(
        footer[..4] == *b"PK\x06\x06"
            && word(4) == 44
            && word(16) == 0
            && word(24) == count as u64
            && word(32) == count as u64
            && word(48) == directory
            && directory.checked_add(word(40)) == Some(extended)
            && long(12) == word(40).min(u32::MAX as u64)
            && footer[56..64] == *b"PK\x06\x07\0\0\0\0"
            && word(64) == extended
            && footer[72..] == [1, 0, 0, 0],
        "Invalid estate ZIP64 directory"
    );
    Ok(extended)
}

pub(crate) fn inspect_member(
    member: &MemberLedger,
    bytes: &[u8],
    generation: Uuid,
    surface: EstateSurface,
    inspect: &mut impl FnMut(&MemberLedger, Vec<Unit>, EstateSurface) -> Result<()>,
) -> Result<()> {
    if surface == EstateSurface::Sample {
        check_text(std::str::from_utf8(bytes)?)?;
    }
    let units = decoded_units(bytes, member)?;
    if member.entry.kind == MemberKind::Table {
        ensure!(
            units.len() == member.transforms.len(),
            "CSV transform ledger mismatch"
        );
        for unit in &units {
            member
                .transforms
                .get(&unit.location)
                .context("Missing CSV transform")?
                .verify(generation, &unit.location, &unit.value)?;
        }
    }
    inspect(member, units, surface)
}

pub(crate) fn text_location(position: usize) -> String {
    format!("text/{}", position + 1)
}

pub(crate) fn member_name(position: usize, kind: MemberKind) -> String {
    if kind == MemberKind::Table {
        format!("member-{:06}.csv", position + 1)
    } else {
        format!("member-{:06}.txt", position + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use vz_core::estate_inventory::Unit;

    fn card(size: u64, count: u64) -> DataCard {
        let stamp = AuthorityStamp::fixture().unwrap();
        DataCard {
            version: 1,
            description: "Données vérifiées".into(),
            source_description: "Table fixture".into(),
            document_count: 0,
            table_count: 1,
            derived_bytes: size,
            date_from: None,
            date_until: None,
            formats: BTreeSet::from([SourceFormat::Csv]),
            scan_outcome: ScanOutcome::NoFindings,
            finding_categories: BTreeSet::new(),
            findings: 0,
            redactions: 0,
            exclusions: 0,
            retentions: 0,
            csv_transform_rule: estate_csv::RULE.into(),
            csv_transform_count: count,
            role: stamp.role,
            authority_statement: stamp.authority_statement,
            authority_document_sha256: stamp.authority_document_sha256,
        }
    }

    #[test]
    fn estate_zip64_directory_accepts_large_counts_and_rejects_trailing_bytes() {
        let file = tempfile::tempfile().unwrap();
        let mut writer = ZipWriter::new(file);
        let count = usize::from(u16::MAX) + 1;
        for i in 0..count {
            writer
                .start_file(
                    i.to_string(),
                    SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
                )
                .unwrap();
        }
        let mut file = writer.finish().unwrap();
        let zip = ZipArchive::new(file.try_clone().unwrap()).unwrap();
        let directory = zip.central_directory_start();
        assert_eq!(zip.len(), count);
        verify_directory_end(&mut file, directory, count).unwrap();
        assert!(verify_directory_end(&mut file, directory, count + 1).is_err());
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"trailing").unwrap();
        assert!(verify_directory_end(&mut file, directory, count).is_err());
    }

    #[test]
    fn estate_zip_card_index_and_decoded_cells_roundtrip() {
        let work = tempfile::tempdir().unwrap();
        let generation = Uuid::new_v4();
        let records = [
            vec!["=header".into(), "0001".into(), "é".into()],
            vec![" +44".into(), "\ttext".into(), "\rtext".into()],
            vec![
                "'literal".into(),
                "a,\"b\"\r\nc".into(),
                "\u{1f}@value".into(),
            ],
        ];
        let (bytes, transforms, count) = table_bytes(generation, &records).unwrap();
        assert_eq!(count, 5);
        let entry = IndexEntry {
            name: member_name(0, MemberKind::Table),
            kind: MemberKind::Table,
            content_date: None,
            parent_message: None,
        };
        let index = MemberIndex {
            version: 1,
            members: vec![entry.clone()],
        };
        let ledger = EstateLedger {
            pack_id: Uuid::new_v4(),
            members: vec![MemberLedger {
                item_id: 1,
                source_path: work.path().join("private.csv"),
                entry: entry.clone(),
                size: bytes.len() as u64,
                sha256: hash(&bytes).unwrap(),
                transforms,
                text_lengths: Vec::new(),
                column_headers: BTreeSet::new(),
                table_columns: BTreeMap::new(),
            }],
            sample: None,
            sample_transform_count: 0,
            identity_terms: Vec::new(),
        };
        fs::write(work.path().join(&entry.name), &bytes).unwrap();
        let card = card(bytes.len() as u64, count);
        let zip = work.path().join(ZIP_NAME);
        write_zip(
            File::create(&zip).unwrap(),
            work.path(),
            &card,
            &index,
            &|| Ok(()),
        )
        .unwrap();
        let verify = |path: &Path| {
            verify_zip(
                &File::open(path)?,
                &card,
                &ledger,
                generation,
                &|| Ok(()),
                |member, units, _| {
                    let values = units
                        .iter()
                        .map(|Unit { location, value }| {
                            assert!(!estate_csv::needs_estate_csv_prefix(value));
                            member.transforms[location]
                                .verify(generation, location, value)
                                .unwrap()
                                .0
                                .to_owned()
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        values,
                        records.iter().flatten().cloned().collect::<Vec<_>>()
                    );
                    Ok(())
                },
            )
        };
        verify(&zip).unwrap();
        let decoded = serde_json::to_value(&card).unwrap();
        assert_eq!(decoded["csv_transform_rule"], "formula-apostrophe-v1");
        assert_eq!(decoded["csv_transform_count"], 5);
        assert!(decoded.get("valid_until").is_none());
        assert!(!serde_json::to_string(&index)
            .unwrap()
            .contains("private.csv"));

        let original = fs::read(&zip).unwrap();
        let end = original.len() - 22;
        let central = u32::from_le_bytes(original[end + 16..end + 20].try_into().unwrap()) as usize;
        let record_size = 46 + CARD_NAME.len();
        let mut duplicate = original.clone();
        duplicate.splice(
            end..end,
            original[central..central + record_size].iter().copied(),
        );
        let end = end + record_size;
        duplicate[end + 8..end + 12].copy_from_slice(&[4, 0, 4, 0]);
        duplicate[end + 12..end + 16].copy_from_slice(&((end - central) as u32).to_le_bytes());
        fs::write(&zip, duplicate).unwrap();
        assert!(
            verify(&zip).is_err(),
            "duplicate central entries must be rejected"
        );

        for unexpected in [
            "nested/member-000001.csv",
            "../member-000001.csv",
            "original.xlsx",
        ] {
            let mut writer = ZipWriter::new(File::create(&zip).unwrap());
            for (name, value) in [
                (CARD_NAME, serde_json::to_vec(&card).unwrap()),
                (INDEX_NAME, serde_json::to_vec(&index).unwrap()),
                (unexpected, bytes.clone()),
            ] {
                writer
                    .start_file(name, SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(&value).unwrap();
            }
            writer.finish().unwrap();
            assert!(verify(&zip).is_err(), "{unexpected} must be rejected");
        }
        let mut appended = original;
        appended.extend_from_slice(b"trailing bytes");
        fs::write(&zip, appended).unwrap();
        assert!(verify(&zip).is_err());
    }
    #[test]
    fn estate_zip_changed_after_decoded_review_is_refused_with_or_without_sample() {
        let work = tempfile::tempdir().unwrap();
        let generation = Uuid::new_v4();
        let records = [vec!["year".into()], vec!["2024".into()]];
        let (bytes, _, count) = table_bytes(generation, &records).unwrap();
        let derived = IndexEntry {
            name: member_name(0, MemberKind::Table),
            kind: MemberKind::Table,
            content_date: None,
            parent_message: None,
        };
        fs::write(work.path().join(&derived.name), &bytes).unwrap();
        let card = card(bytes.len() as u64, count);
        let sample_member = |entry| MemberLedger {
            item_id: 1,
            source_path: work.path().join("input.csv"),
            entry,
            size: bytes.len() as u64,
            sha256: hash(&bytes).unwrap(),
            transforms: table_bytes(generation, &records).unwrap().1,
            text_lengths: Vec::new(),
            column_headers: BTreeSet::new(),
            table_columns: BTreeMap::new(),
        };
        let ledger = EstateLedger {
            pack_id: Uuid::new_v4(),
            members: vec![sample_member(derived)],
            sample: None,
            sample_transform_count: 0,
            identity_terms: Vec::new(),
        };
        let sample = sample_member(IndexEntry {
            name: SampleName::Csv.as_str().into(),
            ..ledger.members[0].entry.clone()
        });
        let check = || Ok(());
        for include_sample in [false, true] {
            let output = tempfile::tempdir_in(work.path()).unwrap();
            let zip_path = output.path().join(ZIP_NAME);
            let mut snapshot = write_zip(
                tempfile::tempfile_in(work.path()).unwrap(),
                work.path(),
                &card,
                &ledger.index(),
                &check,
            )
            .unwrap();
            let reviewed = stage_zip(&mut snapshot, &zip_path, &check).unwrap();
            let mut decoded = false;
            verify_zip(
                &snapshot,
                &card,
                &ledger,
                generation,
                &check,
                |_, units, _| {
                    assert_eq!(units[1].value, "2024");
                    decoded = true;
                    Ok(())
                },
            )
            .unwrap();
            assert!(decoded);
            let mut frozen = vec![reviewed.clone()];
            let sample_commitment = if include_sample {
                let sample_path = output.path().join(SampleName::Csv.as_str());
                fs::write(&sample_path, &bytes).unwrap();
                // The ZIP pathname is replaced while standalone readback runs.
                inspect_member(
                    &sample,
                    &fs::read(&sample_path).unwrap(),
                    generation,
                    EstateSurface::Sample,
                    &mut |_, units, _| {
                        assert_eq!(units[1].value, "2024");
                        fs::write(&zip_path, b"unreviewed replacement")?;
                        Ok(())
                    },
                )
                .unwrap();
                frozen.push(
                    artifact(
                        File::open(sample_path).unwrap(),
                        SampleName::Csv.as_str(),
                        &check,
                    )
                    .unwrap(),
                );
                SampleCommitment::Standalone {
                    name: SampleName::Csv,
                    size: sample.size,
                    sha256: sample.sha256.clone(),
                }
            } else {
                fs::write(&zip_path, b"unreviewed replacement").unwrap();
                SampleCommitment::None
            };
            let profile = EstateProfile {
                authority_validity: None,
                inventory_generation: generation,
                scan_run: Uuid::new_v4(),
                projection_version: vz_core::estate_inventory::VERSION,
                authority_revision: hash(b"fixture").unwrap(),
                selection_sha256: hash(b"fixture").unwrap(),
                local_manifest_sha256: hash(b"fixture").unwrap(),
                zip: reviewed.into(),
                card: card.clone(),
                sample: sample_commitment,
            };
            profile.check_artifacts(&frozen).unwrap();
            frozen[0] = artifact(File::open(&zip_path).unwrap(), ZIP_NAME, &check).unwrap();
            assert!(profile.check_artifacts(&frozen).is_err());
        }
    }

    #[test]
    fn estate_message_and_attachment_read_back_as_linked_utf8_text() {
        let work = tempfile::tempdir().unwrap();
        let generation = Uuid::new_v4();
        let parts = [
            vec!["Subject: Fiche", "Résumé du dossier"],
            vec!["Données jointes"],
        ];
        let mut members = Vec::new();
        for (i, units) in parts.iter().enumerate() {
            let kind = if i == 0 {
                MemberKind::Message
            } else {
                MemberKind::Document
            };
            let name = member_name(i, kind);
            let body = units.join("\n");
            fs::write(work.path().join(&name), &body).unwrap();
            members.push(MemberLedger {
                item_id: i as i64 + 1,
                source_path: work.path().join("private.eml"),
                entry: IndexEntry {
                    name,
                    kind,
                    content_date: None,
                    parent_message: (i == 1).then(|| member_name(0, MemberKind::Message)),
                },
                size: body.len() as u64,
                sha256: hash(body.as_bytes()).unwrap(),
                transforms: BTreeMap::new(),
                text_lengths: units.iter().map(|value| value.len()).collect(),
                column_headers: BTreeSet::new(),
                table_columns: BTreeMap::new(),
            });
        }
        let mut card = card(members.iter().map(|m| m.size).sum(), 0);
        card.document_count = 2;
        card.table_count = 0;
        card.formats = BTreeSet::from([SourceFormat::Eml, SourceFormat::Txt]);
        let mut ledger = EstateLedger {
            pack_id: Uuid::new_v4(),
            members,
            sample: None,
            sample_transform_count: 0,
            identity_terms: Vec::new(),
        };
        let zip = work.path().join(ZIP_NAME);
        write_zip(
            File::create(&zip).unwrap(),
            work.path(),
            &card,
            &ledger.index(),
            &|| Ok(()),
        )
        .unwrap();
        verify_zip(
            &File::open(&zip).unwrap(),
            &card,
            &ledger,
            generation,
            &|| Ok(()),
            |member, units, _| {
                assert_eq!(
                    units.into_iter().map(|u| u.value).collect::<Vec<_>>(),
                    parts[member.item_id as usize - 1]
                );
                Ok(())
            },
        )
        .unwrap();
        ledger.members[1].entry.parent_message = Some("missing.txt".into());
        assert!(verify_zip(
            &File::open(&zip).unwrap(),
            &card,
            &ledger,
            generation,
            &|| Ok(()),
            |_, _, _| Ok(())
        )
        .is_err());
    }
}

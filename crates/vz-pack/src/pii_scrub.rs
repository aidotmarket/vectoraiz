//! Copy-only, offline export. Seller terms, preview samples and keys stay in memory.
pub mod catalog;
pub mod cleaned_outputs;
mod detect;
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
mod formats;
pub mod handoff;
mod job;
mod library;
mod names;
pub use library::{file_preview, library_files};
mod scope;
mod spill;
#[cfg(test)]
mod tests;

use anyhow::{ensure, Result};
use detect::{Detector, Kind};
pub use scope::{access_error, list_sources, resolve_source, SourceList};
use scope::{open_preview_source, Scope, Source};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
pub use vz_core::estate_scan::Locale;
use vz_core::pipeline::sha256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    RelationalTokens,
    CategoryTags,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Replace,
    Drop,
    Keep,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PiiScrubPolicy {
    pub mode: Mode,
    pub column_actions: BTreeMap<String, Action>,
    pub blocklist_terms: Vec<String>,
    pub allowlist_terms: Vec<String>,
    pub strip_office_metadata: bool,
    pub neutralize_filenames: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub locale: Option<Locale>,
}

impl Default for PiiScrubPolicy {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            column_actions: BTreeMap::new(),
            blocklist_terms: vec![],
            allowlist_terms: vec![],
            strip_office_metadata: true,
            neutralize_filenames: false,
            locale: None,
        }
    }
}

type Counts = BTreeMap<String, u64>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectedColumn {
    pub column_key: String,
    pub file_kind: String,
    pub name: String,
    pub entity_counts: Counts,
    pub action: Action,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SampleDiff {
    pub column_key: Option<String>,
    pub file_label: String,
    pub location: String,
    pub entity_kind: String,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DatasetSummary {
    pub file_kind: String,
    pub column_keys: Vec<String>,
    pub entity_counts: Counts,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PiiScrubPreview {
    pub preview_id: String,
    pub resolved_source_roots: Vec<String>,
    pub resolved_output_dir: String,
    pub files_scanned: u64,
    pub files_skipped: u64,
    #[serde(default)]
    pub datasets: Vec<DatasetSummary>,
    pub detected_columns: Vec<DetectedColumn>,
    pub entity_counts: Counts,
    pub sample_diffs: Vec<SampleDiff>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScrubProgress {
    pub job_id: String,
    pub phase: &'static str,
    pub files_done: u64,
    pub files_total: u64,
    pub replacements_done: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScrubProvenanceReceipt {
    pub status: String,
    pub scrub_receipt_sha256: String,
    pub source_manifest_sha256: String,
    pub output_manifest_sha256: String,
    pub policy_mode: String,
    pub office_metadata_stripped: bool,
    pub files_processed: u64,
    pub files_skipped: u64,
    pub columns_dropped_count: u64,
    #[serde(default)]
    pub kept_columns_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist_terms_count: Option<u64>,
    #[serde(default)]
    pub verification_scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_warning: Option<String>,
    pub tokens_replaced_by_kind: Counts,
    pub zero_leak_readback_passed: bool,
    pub remaining_leaks_count: u64,
    pub engine_version: String,
    pub completed_at: String,
    pub error: Option<String>,
}

fn canonical_hash(value: &impl Serialize) -> Result<String> {
    let mut json = serde_json::to_value(value)?;
    json.sort_all_objects();
    Ok(sha256(&serde_json::to_vec(&json)?))
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
    Ok(())
}

fn fingerprint(file: &std::fs::File) -> Result<(u64, i64, i64, i64, i64)> {
    let meta = file.metadata()?;
    Ok((
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

fn discover_entities(
    detector: &mut Detector,
    sources: &mut [Source],
    policy: &PiiScrubPolicy,
    cancel: &AtomicBool,
) -> Result<BTreeMap<usize, anyhow::Error>> {
    let mut skipped = BTreeMap::new();
    for (index, source) in sources.iter().enumerate() {
        check(cancel)?;
        detector.begin_discovery();
        let mut pass = Pass::new(detector, policy, source, cancel, 0);
        let result = pass.process_source(source, std::io::sink());
        detector.finish_source(result.is_ok());
        if let Err(error) = result {
            skipped.insert(index, error);
        }
    }
    if !policy.neutralize_filenames {
        detector.begin_discovery();
        for source in sources.iter() {
            check(cancel)?;
            names::discover(detector, &source.label)?;
        }
        detector.finish_source(true);
    }
    check(cancel)?;
    detector.prepare_matcher()?;
    if !policy.neutralize_filenames {
        names::resolve(detector, sources, cancel)?;
    }
    check(cancel)?;
    detector.check_spill()?;
    Ok(skipped)
}

struct Pass<'a> {
    detector: &'a mut Detector,
    policy: &'a PiiScrubPolicy,
    cancel: &'a AtomicBool,
    label: &'a str,
    source_path: &'a Path,
    kind: &'a str,
    preview: PiiScrubPreview,
    dropped: u64,
    kept: BTreeMap<usize, catalog::ColumnCoord>,
    hints: BTreeMap<usize, Kind>,
    verify: bool,
    leaks: u64,
    leak_column: Option<usize>,
    samples: usize,
}

impl<'a> Pass<'a> {
    fn new(
        detector: &'a mut Detector,
        policy: &'a PiiScrubPolicy,
        source: &'a Source,
        cancel: &'a AtomicBool,
        samples: usize,
    ) -> Self {
        Self {
            detector,
            policy,
            cancel,
            label: &source.label,
            source_path: &source.path,
            kind: &source.kind,
            preview: Default::default(),
            dropped: 0,
            kept: BTreeMap::new(),
            hints: BTreeMap::new(),
            verify: false,
            leaks: 0,
            leak_column: None,
            samples,
        }
    }

    fn process_source(
        &mut self,
        source: &Source,
        mut output: impl std::io::Write + Send,
    ) -> Result<()> {
        if matches!(self.kind, "csv" | "parquet") {
            use sha2::Digest;
            let mut reader = scope::HashReader {
                file: source.open()?,
                cancel: self.cancel,
                hash: sha2::Sha256::new(),
            };
            if self.kind == "parquet" {
                return self.parquet_with_verify(source, reader, output, || {});
            }
            let separator = formats::delimiter(&mut reader.file)?;
            self.csv(&mut reader, separator, &mut output)?;
            source.verify(&format!("{:x}", reader.hash.finalize()))?;
        } else {
            let bytes = self.process(source.read(self.cancel)?)?;
            output.write_all(&bytes)?;
        }
        Ok(())
    }

    fn parquet_with_verify(
        &mut self,
        source: &Source,
        mut reader: scope::HashReader<'_>,
        mut output: impl std::io::Write + Send,
        mut on_hash_chunk: impl FnMut(),
    ) -> Result<()> {
        use sha2::Digest;
        let before = fingerprint(&reader.file)?;
        let result = self.parquet_stream(&mut reader.file, &mut output);
        ensure!(fingerprint(&reader.file)? == before, "Source changed");
        // Verify even on parse failure so a concurrent rewrite takes precedence.
        reader.file.rewind()?;
        let mut buf = [0u8; 64 * 1024];
        while reader.read(&mut buf)? != 0 {
            on_hash_chunk();
        }
        ensure!(fingerprint(&reader.file)? == before, "Source changed");
        source.verify(&format!("{:x}", reader.hash.finalize()))?;
        result
    }

    fn check_spill(&self) -> Result<()> {
        check(self.cancel)?;
        self.detector.check_spill()
    }

    fn text(
        &mut self,
        value: &str,
        location: &str,
        hint: Option<Kind>,
        column: Option<usize>,
    ) -> String {
        let preview = &mut self.preview;
        self.detector.replace_cancellable(
            value,
            hint,
            self.verify,
            self.cancel,
            |kind, before, after| {
                if self.verify {
                    self.leaks += 1;
                    self.leak_column = self.leak_column.or(column);
                    return;
                }
                *preview.entity_counts.entry(kind.into()).or_default() += 1;
                if let Some(i) = column {
                    *preview.detected_columns[i]
                        .entity_counts
                        .entry(kind.into())
                        .or_default() += 1;
                }
                if preview.sample_diffs.len() < self.samples {
                    preview.sample_diffs.push(SampleDiff {
                        column_key: column.map(|i| preview.detected_columns[i].column_key.clone()),
                        file_label: self.label.into(),
                        location: location.into(),
                        entity_kind: kind.into(),
                        before: before.chars().take(256).collect(),
                        after: after.into(),
                    });
                }
            },
        )
    }

    fn hint(&self, index: usize) -> Option<Kind> {
        let index = index.checked_sub(self.dropped as usize)?;
        self.hints.get(&index).copied()
    }

    fn column_key(&self, identity: &str) -> String {
        // The output label can change after discovery, including for collisions.
        let mut bytes = self.source_path.as_os_str().as_encoded_bytes().to_vec();
        bytes.push(0);
        bytes.extend_from_slice(identity.as_bytes());
        sha256(&bytes)
    }

    fn column_action(&self, name: &str, key: &str) -> Action {
        self.policy
            .column_actions
            .get(key)
            .or_else(|| self.policy.column_actions.get(name))
            .copied()
            .unwrap_or_default()
    }

    fn column(&mut self, name: &str, index: usize, identity: &str) -> Action {
        if self.verify {
            return if self.kept.contains_key(&index) {
                Action::Keep
            } else {
                Action::Replace
            };
        }
        let key = self.column_key(identity);
        let action = self.column_action(name, &key);
        self.preview.detected_columns.push(DetectedColumn {
            column_key: key,
            file_kind: self.kind.into(),
            name: name.into(),
            entity_counts: Counts::new(),
            action,
        });
        match action {
            Action::Drop => self.dropped += 1,
            Action::Keep => {
                let output_index = index - self.dropped as usize;
                self.kept.insert(
                    output_index,
                    catalog::ColumnCoord::new(index, output_index, self.kind, identity),
                );
                self.preview.warnings.push(format!(
                    "{} column {} is kept unchanged and excluded from readback.",
                    self.label,
                    index + 1
                ));
            }
            Action::Replace => {
                if let Some(hint) = detect::column_hint(name) {
                    self.hints.insert(index - self.dropped as usize, hint);
                }
            }
        }
        action
    }

    fn merge(self, preview: &mut PiiScrubPreview) {
        preview
            .detected_columns
            .extend(self.preview.detected_columns);
        preview.sample_diffs.extend(self.preview.sample_diffs);
        preview.warnings.extend(self.preview.warnings);
        for (kind, count) in self.preview.entity_counts {
            *preview.entity_counts.entry(kind).or_default() += count;
        }
    }
}

fn skipped(kind: &str, error: Option<&anyhow::Error>) -> String {
    if let Some(error) = error {
        if let Some(message) = formats::warning(error) {
            return message.into();
        }
        if error.downcast_ref::<std::io::Error>().is_some() {
            return access_error(error);
        }
    }
    if matches!(kind, "docx" | "pptx" | "xlsx") {
        format!("Office {kind} skipped because safe rebuild or inspection failed.")
    } else {
        "Skipped unsupported, oversized, changed or unreadable file.".into()
    }
}

pub struct Prepared {
    scope: Scope,
    policy: PiiScrubPolicy,
    manifest: String,
    required_bytes: u64,
    pub preview: PiiScrubPreview,
}

pub fn validate_selection(roots: &[PathBuf], output: &Path, private: &[PathBuf]) -> Result<()> {
    let scope = Scope::new(roots, output, private)?;
    for (i, root) in scope.roots.iter().enumerate() {
        ensure!(
            !scope.roots[..i]
                .iter()
                .any(|other| other.starts_with(root) || root.starts_with(other)),
            "invalid_source_selection"
        );
    }
    scope.validate_output()
}

pub fn preview(
    roots: &[PathBuf],
    output: &Path,
    policy: PiiScrubPolicy,
    private: &[PathBuf],
) -> Result<Prepared> {
    preview_cancellable(roots, output, policy, private, &AtomicBool::new(false))
}

pub fn preview_cancellable(
    roots: &[PathBuf],
    output: &Path,
    policy: PiiScrubPolicy,
    private: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Prepared> {
    preview_filtered(roots, output, policy, private, cancel, vec![])
}

pub fn preview_filtered(
    roots: &[PathBuf],
    output: &Path,
    policy: PiiScrubPolicy,
    private: &[PathBuf],
    cancel: &AtomicBool,
    excluded_files: Vec<PathBuf>,
) -> Result<Prepared> {
    check(cancel)?;
    let mut scope = Scope::new(roots, output, private)?;
    scope.excluded_files = excluded_files.into_iter().collect();
    scope.discover(&policy, cancel)?;
    let mut preview = PiiScrubPreview {
        preview_id: uuid::Uuid::new_v4().to_string(),
        resolved_source_roots: scope
            .roots
            .iter()
            .map(|r| scope::path_string(r))
            .collect::<Result<_>>()?,
        resolved_output_dir: scope::path_string(&scope.output)?,
        files_skipped: scope.skipped,
        warnings: scope.warnings.clone(),
        ..Default::default()
    };
    let mut detector = Detector::new(&policy).map_err(|_| anyhow::anyhow!("invalid_policy"))?;
    let failures = discover_entities(&mut detector, &mut scope.sources, &policy, cancel)?;
    let mut required_bytes = 0u64;
    for (index, source) in scope.sources.iter().enumerate() {
        check(cancel)?;
        if let Some(error) = failures.get(&index) {
            preview.files_skipped += 1;
            preview.warnings.push(skipped(&source.kind, Some(error)));
            continue;
        }
        let mut pass = Pass::new(
            &mut detector,
            &policy,
            source,
            cancel,
            500 - preview.sample_diffs.len(),
        );
        let mut output = job::Output::new(std::io::sink());
        let result = pass.process_source(source, &mut output);
        pass.check_spill()?;
        if let Err(error) = result {
            preview.files_skipped += 1;
            preview.warnings.push(skipped(&source.kind, Some(&error)));
            continue;
        }
        required_bytes = required_bytes
            .checked_add(output.size)
            .ok_or_else(|| anyhow::anyhow!("insufficient_disk_space"))?;
        preview.datasets.push(DatasetSummary {
            file_kind: source.kind.clone(),
            column_keys: pass
                .preview
                .detected_columns
                .iter()
                .map(|column| column.column_key.clone())
                .collect(),
            entity_counts: pass.preview.entity_counts.clone(),
        });
        pass.merge(&mut preview);
        preview.files_scanned += 1;
    }
    check(cancel)?;
    let manifest = scope.manifest()?;
    Ok(Prepared {
        scope,
        policy,
        manifest,
        required_bytes,
        preview,
    })
}

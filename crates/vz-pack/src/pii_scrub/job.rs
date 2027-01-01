use super::*;
use std::{
    fs,
    io::{Read, Write},
};
use vz_core::estate_inventory::open_inventory_source;

struct Staged {
    index: usize,
    file: tempfile::NamedTempFile,
    kept: BTreeSet<usize>,
    hash: String,
}

struct Job<'a> {
    plan: Prepared,
    cancel: &'a AtomicBool,
    progress: ScrubProgress,
    emit: &'a mut dyn FnMut(&ScrubProgress),
    receipt: ScrubProvenanceReceipt,
    published: Vec<PathBuf>,
    created: bool,
}

impl Prepared {
    pub fn update_policy(&mut self, policy: PiiScrubPolicy) -> Result<(), String> {
        if self.policy.neutralize_filenames != policy.neutralize_filenames {
            return Err("Refresh the preview after changing filename settings".into());
        }
        self.policy = policy;
        Ok(())
    }

    pub fn run(
        self,
        job_id: String,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(&ScrubProgress),
    ) -> ScrubProvenanceReceipt {
        let receipt = ScrubProvenanceReceipt {
            status: "failed".into(),
            scrub_receipt_sha256: String::new(),
            source_manifest_sha256: self.manifest.clone(),
            output_manifest_sha256: sha256(b"{}"),
            policy_mode: match self.policy.mode {
                Mode::RelationalTokens => "relational_tokens",
                Mode::CategoryTags => "category_tags",
            }
            .into(),
            office_metadata_stripped: false,
            files_processed: 0,
            files_skipped: 0,
            columns_dropped_count: 0,
            tokens_replaced_by_kind: Counts::new(),
            zero_leak_readback_passed: false,
            remaining_leaks_count: 0,
            engine_version: env!("CARGO_PKG_VERSION").into(),
            completed_at: String::new(),
            error: None,
        };
        let progress = ScrubProgress {
            job_id,
            phase: "copying",
            files_done: 0,
            files_total: self.scope.sources.len() as u64,
            replacements_done: 0,
        };
        let mut job = Job {
            plan: self,
            cancel,
            emit,
            progress,
            receipt,
            published: vec![],
            created: false,
        };
        (job.emit)(&job.progress);
        let status = if job.execute().is_ok() {
            "done"
        } else {
            for path in &job.published {
                let _ = fs::remove_file(path);
            }
            if job.created {
                let _ = fs::remove_dir(&job.plan.scope.output);
            }
            job.receipt.files_processed = 0;
            job.receipt.office_metadata_stripped = false;
            job.receipt.zero_leak_readback_passed = false;
            if cancel.load(Ordering::Acquire) {
                "cancelled"
            } else {
                job.receipt.error = Some(
                    "Export failed. Check source changes, output access and readback results."
                        .into(),
                );
                "failed"
            }
        };
        job.receipt.status = status.into();
        job.receipt.completed_at = chrono::Utc::now().to_rfc3339();
        let mut json = serde_json::to_value(&job.receipt).expect("serializable receipt");
        json.as_object_mut().unwrap().remove("scrub_receipt_sha256");
        job.receipt.scrub_receipt_sha256 = canonical_hash(&json).expect("serializable receipt");
        job.progress.phase = status;
        (job.emit)(&job.progress);
        job.receipt
    }
}

impl Job<'_> {
    fn execute(&mut self) -> Result<()> {
        let scope = &mut self.plan.scope;
        let policy = &self.plan.policy;
        scope.discover(policy, self.cancel)?;
        ensure!(
            scope.manifest()? == self.plan.manifest,
            "Sources changed after preview"
        );
        self.receipt.files_skipped = scope.skipped;
        if !scope.output.exists() {
            fs::create_dir(&scope.output)?;
            self.created = true;
        }
        scope.validate_output()?;
        let mut detector = Detector::new(policy)?;
        let mut staged = Vec::new();
        self.progress.phase = "scrubbing";
        for (index, source) in scope.sources.iter().enumerate() {
            check(self.cancel)?;
            let mut pass = Pass::new(&mut detector, policy, source, self.cancel, 0);
            let result = if formats::supported(&source.kind) {
                source.read().and_then(|data| pass.process(data))
            } else {
                Err(anyhow::anyhow!("Unsupported format"))
            };
            if let Ok(data) = result {
                open_inventory_source(&scope.output, true, None)?;
                let mut file = tempfile::NamedTempFile::new_in(&scope.output)?;
                file.write_all(&data)?;
                file.flush()?;
                self.receipt.columns_dropped_count += pass.dropped;
                for (kind, count) in pass.preview.entity_counts {
                    *self
                        .receipt
                        .tokens_replaced_by_kind
                        .entry(kind)
                        .or_default() += count;
                    self.progress.replacements_done += count;
                }
                staged.push(Staged {
                    index,
                    file,
                    kept: pass.kept,
                    hash: sha256(&data),
                });
            } else {
                self.receipt.files_skipped += 1;
            }
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        check(self.cancel)?;
        ensure!(!staged.is_empty(), "No safe outputs");
        self.progress.phase = "verifying";
        self.progress.files_done = 0;
        self.progress.files_total = staged.len() as u64;
        (self.emit)(&self.progress);
        let mut pairs = BTreeMap::new();
        for item in &staged {
            check(self.cancel)?;
            let source = &scope.sources[item.index];
            let mut data = Vec::new();
            item.file.reopen()?.read_to_end(&mut data)?;
            let hash = sha256(&data);
            ensure!(hash == item.hash, "Staged output changed");
            let mut pass = Pass::new(&mut detector, policy, source, self.cancel, 0);
            pass.verify = true;
            pass.kept.clone_from(&item.kept);
            pass.process(data)?;
            self.receipt.remaining_leaks_count += pass.preview.entity_counts.values().sum::<u64>();
            pairs.insert(&source.label, hash);
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        ensure!(
            self.receipt.remaining_leaks_count == 0,
            "Readback detected remaining PII"
        );
        let output_hash = canonical_hash(&pairs)?;
        for item in staged {
            check(self.cancel)?;
            open_inventory_source(&scope.output, true, None)?;
            let target = scope.output.join(&scope.sources[item.index].label);
            item.file.persist_noclobber(&target)?;
            self.published.push(target);
        }
        self.receipt.output_manifest_sha256 = output_hash;
        self.receipt.files_processed = self.published.len() as u64;
        self.receipt.zero_leak_readback_passed = true;
        self.receipt.office_metadata_stripped = true;
        Ok(())
    }
}

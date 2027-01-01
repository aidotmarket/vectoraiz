use super::*;
use rustix::fs::{self as at, AtFlags, Mode as Permissions, OFlags};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    os::unix::fs::MetadataExt,
};
use vz_core::estate_inventory::open_inventory_source;

fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

struct Directory {
    path: PathBuf,
    file: File,
    id: (u64, u64),
    created_parent: Option<File>,
    committed: bool,
    files: Vec<Staged>,
}

struct Staged {
    index: usize,
    file: File,
    temp: String,
    published: Option<String>,
    kept: BTreeSet<usize>,
    hints: BTreeMap<usize, Kind>,
    hash: String,
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        let parent = open_inventory_source(path.parent().unwrap(), true, None)?;
        let name = path.file_name().unwrap();
        let created = !path.try_exists()?;
        if created {
            at::mkdirat(&parent, name, Permissions::from_raw_mode(0o700))?;
        }
        let file = File::from(at::openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Permissions::empty(),
        )?);
        let dir = Self {
            path: path.into(),
            id: identity(&file)?,
            file,
            created_parent: created.then_some(parent),
            committed: false,
            files: vec![],
        };
        dir.check()?;
        for entry in at::Dir::read_from(&dir.file)? {
            ensure!(
                matches!(entry?.file_name().to_bytes(), b"." | b".." | b".DS_Store"),
                "output_not_empty"
            );
        }
        Ok(dir)
    }

    fn check(&self) -> Result<()> {
        ensure!(
            identity(&self.file)? == self.id
                && identity(&open_inventory_source(&self.path, true, None)?)? == self.id,
            "Output directory changed"
        );
        Ok(())
    }

    fn stage(
        &mut self,
        index: usize,
        data: &[u8],
        kept: BTreeSet<usize>,
        hints: BTreeMap<usize, Kind>,
    ) -> Result<()> {
        self.check()?;
        let temp = format!(".scrub-{}", uuid::Uuid::new_v4());
        let file = at::openat(
            &self.file,
            &temp,
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::RDWR | OFlags::CLOEXEC,
            Permissions::from_raw_mode(0o600),
        )?;
        self.files.push(Staged {
            index,
            file: file.into(),
            temp,
            published: None,
            kept,
            hints,
            hash: sha256(data),
        });
        let file = &mut self.files.last_mut().unwrap().file;
        file.write_all(data)?;
        file.flush()?;
        Ok(())
    }

    fn publish(&mut self, index: usize, target: &str) -> Result<()> {
        self.check()?;
        let item = &mut self.files[index];
        ensure!(
            owns(&self.file, &item.temp, &item.file),
            "Staged file changed"
        );
        at::linkat(&self.file, &item.temp, &self.file, target, AtFlags::empty())?;
        item.published = Some(target.to_owned());
        ensure!(
            owns(&self.file, target, &item.file) && owns(&self.file, &item.temp, &item.file),
            "Published file changed"
        );
        at::unlinkat(&self.file, &item.temp, AtFlags::empty())?;
        Ok(())
    }
}

fn owns(dir: &File, name: impl rustix::path::Arg, file: &File) -> bool {
    let Ok(stat) = at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
        return false;
    };
    identity(file).is_ok_and(|id| id == (stat.st_dev as u64, stat.st_ino as u64))
}

impl Drop for Directory {
    fn drop(&mut self) {
        if self.committed || identity(&self.file).ok() != Some(self.id) {
            return;
        }
        for item in &self.files {
            for name in std::iter::once(&item.temp).chain(item.published.iter()) {
                if owns(&self.file, name, &item.file) {
                    let _ = at::unlinkat(&self.file, name, AtFlags::empty());
                }
            }
        }
        if let Some(parent) = &self.created_parent {
            let name = self.path.file_name().unwrap();
            if owns(parent, name, &self.file) {
                let _ = at::unlinkat(parent, name, AtFlags::REMOVEDIR);
            }
        }
    }
}

struct Job<'a> {
    plan: Prepared,
    cancel: &'a AtomicBool,
    progress: ScrubProgress,
    emit: &'a mut dyn FnMut(&ScrubProgress),
    receipt: ScrubProvenanceReceipt,
}

impl Prepared {
    pub fn update_policy(&mut self, policy: PiiScrubPolicy) -> Result<(), String> {
        if self.policy.neutralize_filenames != policy.neutralize_filenames {
            return Err("Refresh the preview after changing filename settings".into());
        }
        self.policy = policy;
        Ok(())
    }

    fn initial_receipt(&self) -> ScrubProvenanceReceipt {
        ScrubProvenanceReceipt {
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
        }
    }

    pub fn panic_receipt(&self) -> ScrubProvenanceReceipt {
        let mut receipt = self.initial_receipt();
        receipt.error = Some("Export worker failed".into());
        receipt.finish("failed");
        receipt
    }

    pub fn run(
        self,
        job_id: String,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(&ScrubProgress),
    ) -> ScrubProvenanceReceipt {
        let receipt = self.initial_receipt();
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
        };
        (job.emit)(&job.progress);
        let status = if let Err(error) = job.execute() {
            job.receipt.files_processed = 0;
            job.receipt.office_metadata_stripped = false;
            job.receipt.zero_leak_readback_passed = false;
            if cancel.load(Ordering::Acquire) {
                "cancelled"
            } else {
                let reason = access_error(&error);
                job.receipt.error = Some(if reason == "access_unavailable" {
                    "Export failed. Check source changes, output access and readback results."
                        .into()
                } else {
                    reason
                });
                "failed"
            }
        } else {
            "done"
        };
        job.receipt.finish(status);
        job.progress.phase = status;
        (job.emit)(&job.progress);
        job.receipt
    }
}

impl ScrubProvenanceReceipt {
    fn finish(&mut self, status: &str) {
        self.status = status.into();
        self.completed_at = chrono::Utc::now().to_rfc3339();
        let mut json = serde_json::to_value(&self).expect("serializable receipt");
        json.as_object_mut().unwrap().remove("scrub_receipt_sha256");
        self.scrub_receipt_sha256 = canonical_hash(&json).expect("serializable receipt");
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
        let mut dir = Directory::open(&scope.output)?;
        let mut detector = Detector::new(policy)?;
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
                dir.stage(index, &data, pass.kept, pass.hints)?;
                self.receipt.office_metadata_stripped |=
                    matches!(source.kind.as_str(), "docx" | "pptx" | "xlsx");
                self.receipt.columns_dropped_count += pass.dropped;
                for (kind, count) in pass.preview.entity_counts {
                    *self
                        .receipt
                        .tokens_replaced_by_kind
                        .entry(kind)
                        .or_default() += count;
                    self.progress.replacements_done += count;
                }
            } else {
                self.receipt.files_skipped += 1;
            }
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        check(self.cancel)?;
        ensure!(!dir.files.is_empty(), "No safe outputs");
        self.progress.phase = "verifying";
        self.progress.files_done = 0;
        self.progress.files_total = dir.files.len() as u64;
        (self.emit)(&self.progress);
        let mut pairs = BTreeMap::new();
        detector.prepare_readback()?;
        dir.check()?;
        for item in &mut dir.files {
            check(self.cancel)?;
            let source = &scope.sources[item.index];
            let mut data = Vec::new();
            item.file.rewind()?;
            item.file.read_to_end(&mut data)?;
            let hash = sha256(&data);
            ensure!(hash == item.hash, "Staged output changed");
            let mut pass = Pass::new(&mut detector, policy, source, self.cancel, 0);
            pass.verify = true;
            pass.kept.clone_from(&item.kept);
            pass.hints.clone_from(&item.hints);
            pass.process(data)?;
            self.receipt.remaining_leaks_count += pass.leaks;
            pairs.insert(&source.label, hash);
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        ensure!(
            self.receipt.remaining_leaks_count == 0,
            "Readback detected remaining PII"
        );
        let output_hash = canonical_hash(&pairs)?;
        self.progress.phase = "publishing";
        self.progress.files_done = 0;
        (self.emit)(&self.progress);
        for index in 0..dir.files.len() {
            check(self.cancel)?;
            dir.publish(index, &scope.sources[dir.files[index].index].label)?;
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        check(self.cancel)?;
        dir.check()?;
        for item in &mut dir.files {
            ensure!(
                owns(&dir.file, item.published.as_ref().unwrap(), &item.file),
                "Published file changed"
            );
            item.file.rewind()?;
            let (_, hash) = crate::hash_reader(&mut item.file, &|| check(self.cancel))?;
            ensure!(hash == item.hash, "Published file changed");
        }
        dir.check()?;
        self.receipt.output_manifest_sha256 = output_hash;
        self.receipt.files_processed = dir.files.len() as u64;
        self.receipt.zero_leak_readback_passed = true;
        dir.committed = true;
        Ok(())
    }
}

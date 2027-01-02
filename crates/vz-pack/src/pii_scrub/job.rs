use super::*;
use rustix::fs::{self as at, AtFlags, Mode as Permissions, OFlags};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    os::unix::fs::MetadataExt,
};
use vz_core::estate_inventory::open_inventory_source;

fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

pub(super) struct Output<W> {
    writer: W,
    write_error: Option<io::Error>,
    hash: Sha256,
    pub size: u64,
}

impl<W> Output<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            write_error: None,
            hash: Sha256::new(),
            size: 0,
        }
    }

    // Thrift turns I/O errors into transport errors without a source.
    fn record_error(&mut self, error: &io::Error) {
        if error.kind() == io::ErrorKind::Interrupted {
            return;
        }
        self.write_error
            .get_or_insert_with(|| match error.raw_os_error() {
                Some(code) => io::Error::from_raw_os_error(code),
                None => io::Error::new(error.kind(), error.to_string()),
            });
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self
            .writer
            .write(bytes)
            .inspect_err(|err| self.record_error(err))?;
        self.hash.update(&bytes[..n]);
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer
            .flush()
            .inspect_err(|err| self.record_error(err))
    }
}

pub(super) struct Directory {
    path: PathBuf,
    file: File,
    id: (u64, u64),
    created_parent: Option<File>,
    committed: bool,
    subdirs: BTreeMap<PathBuf, File>,
    files: Vec<Staged>,
}

struct Staged {
    index: usize,
    id: (u64, u64),
    temp: String,
    published: Option<String>,
    kept: BTreeMap<usize, catalog::ColumnCoord>,
    hints: BTreeMap<usize, Kind>,
    hash: String,
}

impl Staged {
    fn reopen(&self, dir: &File, name: &str, check: &dyn Fn() -> Result<()>) -> Result<File> {
        let mut file = File::from(at::openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Permissions::empty(),
        )?);
        ensure!(identity(&file)? == self.id, "Staged file changed");
        let (_, hash) = crate::hash_reader(&mut file, check)?;
        ensure!(
            hash == self.hash && owns(dir, name, self.id),
            "Staged file changed"
        );
        file.rewind()?;
        Ok(file)
    }
}

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self> {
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
            subdirs: BTreeMap::new(),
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

    pub(super) fn stage<'a>(
        &mut self,
        index: usize,
        pass: Pass<'a>,
        record: &mut catalog::FileRecord,
        write: impl FnOnce(&mut Pass<'a>, &mut Output<File>) -> Result<()>,
    ) -> Result<Option<Pass<'a>>> {
        self.stage_with_output(index, pass, record, std::convert::identity, write)
    }

    pub(super) fn stage_with_output<'a, W: Write>(
        &mut self,
        index: usize,
        mut pass: Pass<'a>,
        record: &mut catalog::FileRecord,
        wrap: impl FnOnce(File) -> W,
        write: impl FnOnce(&mut Pass<'a>, &mut Output<W>) -> Result<()>,
    ) -> Result<Option<Pass<'a>>> {
        self.check()?;
        let temp = format!(".scrub-{}", uuid::Uuid::new_v4());
        let file = File::from(at::openat(
            &self.file,
            &temp,
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::WRONLY | OFlags::CLOEXEC,
            Permissions::from_raw_mode(0o600),
        )?);
        self.files.push(Staged {
            index,
            id: identity(&file)?,
            temp,
            published: None,
            kept: BTreeMap::new(),
            hints: BTreeMap::new(),
            hash: String::new(),
        });
        let item = self.files.last_mut().unwrap();
        let mut output = Output::new(wrap(file));
        let result = write(&mut pass, &mut output).and_then(|_| output.flush().map_err(Into::into));
        pass.check_spill()?;
        item.hash = format!("{:x}", output.hash.finalize());
        drop(output.writer);
        if let Err(error) = result {
            if let Some(io_err) = output.write_error {
                return Err(io_err.into());
            }
            if scope::find_io_error(&error).is_some()
                || access_error(&error) == "insufficient_disk_space"
            {
                return Err(error);
            }
            item.reopen(&self.file, &item.temp, &|| Ok(()))?;
            at::unlinkat(&self.file, &item.temp, AtFlags::empty())?;
            self.files.pop();
            record.reason = Some(formats::reason(&error));
            return Ok(None);
        }
        item.kept = std::mem::take(&mut pass.kept);
        item.hints = std::mem::take(&mut pass.hints);
        Ok(Some(pass))
    }

    fn directory(&self, path: &Path) -> &File {
        if path.as_os_str().is_empty() {
            &self.file
        } else {
            &self.subdirs[path]
        }
    }

    fn create_parents(&mut self, relative: &Path) -> Result<()> {
        let mut path = PathBuf::new();
        for component in relative.components() {
            let std::path::Component::Normal(name) = component else {
                anyhow::bail!("invalid_output");
            };
            let parent = self.directory(&path);
            path.push(name);
            if let Some(dir) = self.subdirs.get(&path) {
                ensure!(
                    owns(parent, name, identity(dir)?),
                    "Output directory changed"
                );
                continue;
            }
            at::mkdirat(parent, name, Permissions::from_raw_mode(0o700))?;
            let dir = File::from(at::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Permissions::empty(),
            )?);
            self.subdirs.insert(path.clone(), dir);
        }
        Ok(())
    }

    fn publish(&mut self, index: usize, target: &str, cancel: &AtomicBool) -> Result<()> {
        self.check()?;
        let path = Path::new(target);
        let parent = path.parent().unwrap();
        let name = path.file_name().unwrap();
        self.create_parents(parent)?;
        let dir = self.directory(parent);
        let item = &self.files[index];
        let _file = item.reopen(&self.file, &item.temp, &|| check(cancel))?;
        at::linkat(&self.file, &item.temp, dir, name, AtFlags::empty())?;
        let linked = owns(dir, name, item.id) && owns(&self.file, &item.temp, item.id);
        let item = &mut self.files[index];
        item.published = Some(target.to_owned());
        ensure!(linked, "Published file changed");
        at::unlinkat(&self.file, &item.temp, AtFlags::empty())?;
        Ok(())
    }
}

fn owns(dir: &File, name: impl rustix::path::Arg, id: (u64, u64)) -> bool {
    let Ok(stat) = at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
        return false;
    };
    id == (stat.st_dev as u64, stat.st_ino)
}

impl Drop for Directory {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for item in &self.files {
            for name in std::iter::once(&item.temp).chain(item.published.iter()) {
                let path = Path::new(name);
                let dir = self.directory(path.parent().unwrap());
                let leaf = path.file_name().unwrap().to_str().unwrap();
                if item.reopen(dir, leaf, &|| Ok(())).is_ok() {
                    let _ = at::unlinkat(dir, leaf, AtFlags::empty());
                }
            }
        }
        for (path, dir) in self.subdirs.iter().rev() {
            let parent = self.directory(path.parent().unwrap());
            let name = path.file_name().unwrap();
            if identity(dir).is_ok_and(|id| owns(parent, name, id)) {
                let _ = at::unlinkat(parent, name, AtFlags::REMOVEDIR);
            }
        }
        if let Some(parent) = &self.created_parent {
            let name = self.path.file_name().unwrap();
            if owns(parent, name, self.id) {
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
    files: Vec<catalog::FileRecord>,
}

impl Prepared {
    pub fn check_policy(&self, policy: &PiiScrubPolicy) -> Result<(), String> {
        if &self.policy != policy {
            return Err("policy_changed_refresh_preview".into());
        }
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
            kept_columns_count: 0,
            allowlist_terms_count: Some(self.policy.allowlist_terms.len() as u64),
            verification_scope: "unchecked".into(),
            catalog_warning: None,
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
        self.run_inner(job_id, cancel, emit, None)
    }

    pub fn run_catalogued(
        self,
        home: &Path,
        job_id: String,
        agent: Option<&str>,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(&ScrubProgress),
    ) -> ScrubProvenanceReceipt {
        let actor = agent.map_or_else(|| "user".to_owned(), |name| format!("ai:{name}"));
        let running = catalog::Catalog::open(home).and_then(|db| db.start(&self, &job_id, &actor));
        match running {
            Ok(run) => self.run_inner(job_id, cancel, emit, Some(run)),
            Err(_) => {
                let mut receipt = self.initial_receipt();
                receipt.error = Some("Catalog unavailable. Export could not start.".into());
                receipt.finish("failed");
                receipt
            }
        }
    }

    fn run_inner(
        self,
        job_id: String,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(&ScrubProgress),
        running: Option<catalog::Running>,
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
            files: vec![],
        };
        (job.emit)(&job.progress);
        let mut code = None;
        let status =
            if let Err(error) = job.execute() {
                job.receipt.files_processed = 0;
                job.receipt.office_metadata_stripped = false;
                job.receipt.zero_leak_readback_passed = false;
                if cancel.load(Ordering::Acquire) {
                    code = Some("cancelled");
                    "cancelled"
                } else {
                    let reason = access_error(&error);
                    code = Some(match error.to_string().as_str() {
                        "Readback detected remaining PII" => "readback_failed",
                        "Sources changed after preview" | "Source changed" => "source_changed",
                        "No safe outputs" => "no_safe_outputs",
                        _ => scope::access_code(&reason),
                    });
                    job.receipt.error.get_or_insert_with(|| if reason == "access_unavailable" {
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
        job.receipt.verification_scope = catalog::verification(
            job.receipt.zero_leak_readback_passed,
            job.receipt.kept_columns_count,
        )
        .into();
        job.receipt.finish(status);
        if let Some(run) = running {
            job.files.append(&mut job.plan.scope.rejected);
            if run.finish(&job.receipt, &job.files, code).is_err() {
                job.receipt.catalog_warning =
                    Some("Could not save export history. Published files remain on disk.".into());
            }
        }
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
        let discovery = scope.discover(policy, self.cancel);
        self.files = scope
            .sources
            .iter()
            .map(|s| catalog::FileRecord {
                path: s.path.clone(),
                hash: Some(s.hash.clone()),
                size: Some(s.size),
                mtime: Some(s.mtime),
                ..Default::default()
            })
            .collect();
        discovery?;
        ensure!(
            scope.manifest()? == self.plan.manifest,
            "Sources changed after preview"
        );
        self.receipt.files_skipped = scope.skipped;
        let volume = if scope.output.exists() {
            &scope.output
        } else {
            scope.output.parent().unwrap()
        };
        vz_core::private_fs::require_space(volume, self.plan.required_bytes)?;
        let mut detector = Detector::new(policy)?;
        let mut failures =
            discover_entities(&mut detector, &mut scope.sources, policy, self.cancel)?;
        let mut dir = Directory::open(&scope.output)?;
        self.progress.phase = "scrubbing";
        for (index, source) in scope.sources.iter().enumerate() {
            check(self.cancel)?;
            let staged = if let Some(error) = failures.remove(&index) {
                if error.downcast_ref::<std::io::Error>().is_some() {
                    return Err(error);
                }
                self.files[index].reason = Some(formats::reason(&error));
                None
            } else {
                let pass = Pass::new(&mut detector, policy, source, self.cancel, 0);
                dir.stage(index, pass, &mut self.files[index], |pass, output| {
                    pass.process_source(source, output)
                })?
            };
            if let Some(pass) = staged {
                let record = &mut self.files[index];
                record.stripped = matches!(source.kind.as_str(), "docx" | "pptx" | "xlsx");
                self.receipt.office_metadata_stripped |= record.stripped;
                record.dropped = pass.dropped;
                record.kept = dir.files.last().unwrap().kept.values().cloned().collect();
                record.counts = pass.preview.entity_counts;
                self.receipt.kept_columns_count += record.kept.len() as u64;
                self.receipt.columns_dropped_count += pass.dropped;
                for (kind, count) in &record.counts {
                    *self
                        .receipt
                        .tokens_replaced_by_kind
                        .entry(kind.clone())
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
        dir.check()?;
        for item in &dir.files {
            check(self.cancel)?;
            let source = &scope.sources[item.index];
            let mut file = item.reopen(&dir.file, &item.temp, &|| check(self.cancel))?;
            let mut pass = Pass::new(&mut detector, policy, source, self.cancel, 0);
            // Readback uses the resolved output coordinates from the staged pass.
            pass.kept.clone_from(&item.kept);
            pass.hints.clone_from(&item.hints);
            pass.verify_file(&mut file, item.index, &mut self.receipt)?;
            pairs.insert(&source.label, &item.hash);
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        let output_hash = canonical_hash(&pairs)?;
        self.progress.phase = "publishing";
        self.progress.files_done = 0;
        (self.emit)(&self.progress);
        for index in 0..dir.files.len() {
            check(self.cancel)?;
            dir.publish(
                index,
                &scope.sources[dir.files[index].index].label,
                self.cancel,
            )?;
            self.progress.files_done += 1;
            (self.emit)(&self.progress);
        }
        check(self.cancel)?;
        dir.check()?;
        for item in &dir.files {
            let target = item.published.as_ref().unwrap();
            let path = Path::new(target);
            let parent = dir.directory(path.parent().unwrap());
            let name = path.file_name().unwrap().to_str().unwrap();
            let published = item.reopen(parent, name, &|| check(self.cancel))?;
            let meta = published.metadata()?;
            self.files[item.index].output = Some((
                dir.path.join(path),
                item.hash.clone(),
                meta.len(),
                catalog::mtime(&meta),
            ));
            ensure!(
                identity(&open_inventory_source(&dir.path.join(path), false, None)?)? == item.id,
                "Published file changed"
            );
            if !policy.neutralize_filenames && names::leaks(&mut detector, target) {
                self.receipt.remaining_leaks_count += 1;
                self.receipt.error = Some(format!(
                    "readback_failed: dataset-{:06}, filename",
                    item.index + 1
                ));
                anyhow::bail!("Readback detected remaining PII");
            }
        }
        check(self.cancel)?;
        detector.check_spill()?;
        dir.check()?;
        self.receipt.output_manifest_sha256 = output_hash;
        self.receipt.files_processed = dir.files.len() as u64;
        self.receipt.zero_leak_readback_passed = true;
        dir.committed = true;
        Ok(())
    }
}

impl Pass<'_> {
    pub(super) fn verify_file(
        &mut self,
        mut file: &mut File,
        index: usize,
        receipt: &mut ScrubProvenanceReceipt,
    ) -> Result<()> {
        self.verify = true;
        if self.kind == "csv" {
            let separator = formats::delimiter(&mut file)?;
            self.csv(&mut file, separator, std::io::sink())?;
        } else if self.kind == "parquet" {
            self.parquet_stream(file, std::io::sink())?;
        } else {
            let mut data = Vec::new();
            file.read_to_end(&mut data)?;
            self.process(data)?;
        }
        self.check_spill()?;
        receipt.remaining_leaks_count += self.leaks;
        if self.leaks > 0 {
            let column = self
                .leak_column
                .map_or_else(|| "body".into(), |i| (i + 1).to_string());
            receipt.error = Some(format!(
                "readback_failed: dataset-{:06}, column {column}",
                index + 1
            ));
            anyhow::bail!("Readback detected remaining PII");
        }
        Ok(())
    }
}
